//! Command registry, runtime context and output handles (WBS T8.2).
//!
//! A command bundle (e.g. `FsCommands`, `XferCommands`, `JobsCommands` in later
//! batches) can implement [`Command`] and expose its members via
//! [`Command::subcommands`], so that a single
//! `registry.register(Arc::new(FsCommands))` registers the whole family.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use async_trait::async_trait;
use moftp_core::error::{Error, Result};
use moftp_core::progress::{with_output_lock, SilentProgress};
use moftp_core::rate::RateLimiter;
use moftp_core::settings::{Settings, SharedSettings};
use moftp_core::types::Entry;
use moftp_transfer::jobs::{ExitPolicy, JobManager};
use moftp_transfer::queue::QueueManager;
use moftp_transfer::scheduler::Scheduler;
use moftp_transfer::session::SessionManager;
use moftp_transfer::CancellationToken;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::complete::CompletionCache;
use crate::progress::DynamicProgress;

pub mod builtin;
pub mod fs;
pub mod jobs;
pub mod xfer;

/// Alias table: alias name -> replacement word sequence.
pub type AliasMap = HashMap<String, Vec<String>>;

/// Maximum recursive alias expansion depth before reporting `alias loop`.
pub const MAX_ALIAS_DEPTH: usize = 16;

/// Shared byte buffer returned by [`OutputHandle::buffered`].
pub type ByteBuffer = Arc<Mutex<Vec<u8>>>;

/// Maximum bytes of pipeline output kept in memory before spilling to a
/// temporary file, so large outputs cannot exhaust memory (A3).
const PIPE_MEMORY_LIMIT: usize = 1024 * 1024;

static PIPE_FILE_SEQ: AtomicUsize = AtomicUsize::new(0);

/// A spilled pipeline buffer, removed when dropped.
struct SpillFile {
    path: PathBuf,
    file: std::fs::File,
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Pipeline stage output: memory up to [`PIPE_MEMORY_LIMIT`], then a temp file.
enum PipeData {
    Memory(Vec<u8>),
    File(SpillFile),
}

impl Default for PipeData {
    fn default() -> Self {
        Self::Memory(Vec::new())
    }
}

impl PipeData {
    fn write_bytes(&mut self, data: &[u8]) -> io::Result<()> {
        match self {
            PipeData::Memory(vec) => {
                if vec.len().saturating_add(data.len()) <= PIPE_MEMORY_LIMIT {
                    vec.extend_from_slice(data);
                    return Ok(());
                }
                let path = std::env::temp_dir().join(format!(
                    ".moftp-pipe-{}-{}.tmp",
                    std::process::id(),
                    PIPE_FILE_SEQ.fetch_add(1, Ordering::Relaxed)
                ));
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)?;
                file.write_all(vec)?;
                file.write_all(data)?;
                vec.clear();
                *self = PipeData::File(SpillFile { path, file });
                Ok(())
            }
            PipeData::File(spill) => spill.file.write_all(data),
        }
    }

    fn take(&mut self) -> Self {
        std::mem::replace(self, PipeData::Memory(Vec::new()))
    }

    fn read_all(self) -> io::Result<Vec<u8>> {
        match self {
            PipeData::Memory(vec) => Ok(vec),
            PipeData::File(mut spill) => {
                spill.file.flush()?;
                let mut out = Vec::new();
                std::fs::File::open(&spill.path)?.read_to_end(&mut out)?;
                Ok(out)
            }
        }
    }
}

/// Bytes captured from the left-hand side of a pipeline and offered as stdin
/// to the next stage (built-in commands via [`Runtime::pipe_stdin`], external
/// commands via `/bin/sh -c`). Spills to a temporary file for large outputs.
#[derive(Clone, Default)]
pub struct PipeStdin {
    inner: Arc<Mutex<PipeData>>,
}

impl fmt::Debug for PipeStdin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipeStdin").finish_non_exhaustive()
    }
}

impl PipeStdin {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append captured stdout bytes to the pipe buffer.
    pub fn write_bytes(&self, data: &[u8]) -> io::Result<()> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_bytes(data)
    }

    /// Consume and return all buffered bytes (used by built-in commands).
    pub fn read_all(&self) -> io::Result<Vec<u8>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .read_all()
    }

    /// Stream buffered bytes into an external command's stdin. A consumer that
    /// exits early (e.g. `head`) causes `BrokenPipe`, which is not an error.
    pub async fn feed_to<W: AsyncWrite + Unpin>(&self, mut writer: W) -> io::Result<()> {
        let data = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        match data {
            PipeData::Memory(bytes) => {
                if let Err(e) = writer.write_all(&bytes).await {
                    if e.kind() != io::ErrorKind::BrokenPipe {
                        return Err(e);
                    }
                }
            }
            PipeData::File(spill) => {
                let mut file = tokio::fs::File::open(&spill.path).await?;
                if let Err(e) = tokio::io::copy(&mut file, &mut writer).await {
                    if e.kind() != io::ErrorKind::BrokenPipe {
                        return Err(e);
                    }
                }
                drop(spill);
            }
        }
        let _ = writer.shutdown().await;
        Ok(())
    }
}

/// Adapter that lets a [`PipeStdin`] act as an [`OutputHandle`] writer.
pub(crate) struct PipeStdinWriter {
    pub(crate) pipe: PipeStdin,
}

impl Write for PipeStdinWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pipe.write_bytes(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Shared cloneable output writer (stdout or stderr).
#[derive(Clone)]
pub struct OutputHandle {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    buffered: bool,
}

impl OutputHandle {
    pub fn stdout() -> Self {
        Self {
            writer: Arc::new(Mutex::new(Box::new(io::stdout()))),
            buffered: false,
        }
    }

    pub fn stderr() -> Self {
        Self {
            writer: Arc::new(Mutex::new(Box::new(io::stderr()))),
            buffered: false,
        }
    }

    /// Create an output handle backed by an arbitrary writer (e.g. a file for
    /// `>` / `>>` redirection or a [`PipeStdinWriter`] for `|`).
    pub fn from_writer(writer: Box<dyn Write + Send>) -> Self {
        Self {
            writer: Arc::new(Mutex::new(writer)),
            buffered: false,
        }
    }

    /// Create an in-memory output handle for tests.
    pub fn buffered() -> (Self, ByteBuffer) {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let handle = Self {
            writer: Arc::new(Mutex::new(Box::new(BufferedWriter {
                buf: Arc::clone(&buf),
            }))),
            buffered: true,
        };
        (handle, buf)
    }

    pub fn is_buffered(&self) -> bool {
        self.buffered
    }

    pub fn write_str(&self, s: &str) -> io::Result<()> {
        self.write_bytes(s.as_bytes())
    }

    pub fn write_bytes(&self, data: &[u8]) -> io::Result<()> {
        with_output_lock(|| {
            let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            w.write_all(data)?;
            w.flush()
        })
    }

    pub fn write_line(&self, s: &str) -> io::Result<()> {
        self.write_str(&format!("{s}\n"))
    }
}

struct BufferedWriter {
    buf: Arc<Mutex<Vec<u8>>>,
}

impl Write for BufferedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl fmt::Debug for OutputHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutputHandle")
            .field("buffered", &self.buffered)
            .finish()
    }
}

/// Output channels shared by commands.
#[derive(Clone, Debug)]
pub struct Output {
    pub stdout: OutputHandle,
    pub stderr: OutputHandle,
}

impl Output {
    pub fn stdio() -> Self {
        Self {
            stdout: OutputHandle::stdout(),
            stderr: OutputHandle::stderr(),
        }
    }

    pub fn buffered() -> (Self, ByteBuffer, ByteBuffer) {
        let (stdout, out) = OutputHandle::buffered();
        let (stderr, err) = OutputHandle::buffered();
        (Self { stdout, stderr }, out, err)
    }
}

/// Exit status and optional textual output of one command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandResult {
    pub code: i32,
    pub output: Option<String>,
}

impl CommandResult {
    pub fn ok() -> Self {
        Self {
            code: 0,
            output: None,
        }
    }

    pub fn code(code: i32) -> Self {
        Self { code, output: None }
    }

    pub fn with_output(code: i32, output: impl Into<String>) -> Self {
        Self {
            code,
            output: Some(output.into()),
        }
    }

    pub fn from_error(e: &Error) -> Self {
        Self::code(e.code())
    }

    pub fn is_ok(&self) -> bool {
        self.code == 0
    }

    /// Write `output` (if any) to `stdout`; errors are printed to `stderr`.
    pub fn emit(&self, output: &Output, error: Option<&str>) {
        if let Some(text) = &self.output {
            if !text.is_empty() {
                let _ = if text.ends_with('\n') {
                    output.stdout.write_str(text)
                } else {
                    output.stdout.write_line(text)
                };
            }
        }
        if let Some(err) = error {
            let _ = output.stderr.write_line(err);
        }
    }
}

/// Execution options passed through the [`Executor`] handle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExecOpts {
    /// Skip alias lookup for the leading word (`command` builtin).
    pub skip_alias: bool,
}

/// Callback into the shell interpreter, breaking the borrow/reference cycle
/// between a [`Command`] and the shell that dispatches it.
#[async_trait]
pub trait Exec: Send + Sync {
    async fn run_argv(&self, rt: Runtime, argv: Vec<String>, opts: ExecOpts) -> CommandResult;
    async fn run_script(&self, rt: Runtime, text: String) -> CommandResult;
}

#[derive(Clone)]
pub struct Executor(Arc<dyn Exec>);

impl Executor {
    pub fn new<E: Exec + 'static>(exec: E) -> Self {
        Self(Arc::new(exec))
    }

    pub async fn run_argv(&self, rt: &Runtime, argv: Vec<String>, opts: ExecOpts) -> CommandResult {
        self.0.run_argv(rt.clone(), argv, opts).await
    }

    pub async fn run_script(&self, rt: &Runtime, text: &str) -> CommandResult {
        self.0.run_script(rt.clone(), text.to_string()).await
    }
}

impl fmt::Debug for Executor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Executor(..)")
    }
}

/// Startup credential/port overrides parsed from `-u` / `-p`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartupOverrides {
    pub port: Option<u16>,
    pub user: Option<String>,
    pub password: Option<String>,
}

/// One cached `list()` result with its insertion timestamp.
#[derive(Clone, Debug)]
pub struct CachedListing {
    pub entries: Vec<Entry>,
    pub inserted: Instant,
}

/// In-memory directory listing cache controlled by `cache:enable` /
/// `cache:expire` and the `cache` command.
#[derive(Debug, Default)]
pub struct ListCache {
    map: HashMap<String, CachedListing>,
}

impl ListCache {
    pub fn get(&self, key: &str, expire_secs: i64) -> Option<Vec<Entry>> {
        let entry = self.map.get(key)?;
        if entry.inserted.elapsed().as_secs() as i64 >= expire_secs.max(0) {
            return None;
        }
        Some(entry.entries.clone())
    }

    pub fn insert(&mut self, key: &str, entries: Vec<Entry>) {
        self.map.insert(
            key.to_string(),
            CachedListing {
                entries,
                inserted: Instant::now(),
            },
        );
    }

    pub fn flush(&mut self) {
        self.map.clear();
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Approximate memory footprint of cached paths/names in bytes.
    pub fn byte_size(&self) -> usize {
        self.map
            .iter()
            .map(|(k, v)| {
                k.len()
                    + v.entries
                        .iter()
                        .map(|e| {
                            e.path.len() + e.name.len() + e.raw.as_ref().map_or(0, String::len)
                        })
                        .sum::<usize>()
            })
            .sum()
    }
}

/// Shared runtime state; cloning [`Runtime`] creates a view of the same
/// managers, settings and output channels.
pub struct RuntimeState {
    pub sessions: Arc<SessionManager>,
    pub jobs: Arc<JobManager>,
    pub queue: Arc<QueueManager>,
    pub scheduler: Arc<Scheduler>,
    pub aliases: Arc<RwLock<AliasMap>>,
    pub registry: RwLock<CommandRegistry>,
    pub output: Output,
    pub interactive: AtomicBool,
    pub last_exit_code: AtomicI32,
    pub exit_requested: AtomicBool,
    pub exit_code: AtomicI32,
    pub history: Mutex<Vec<String>>,
    pub executor: RwLock<Option<Executor>>,
    pub startup_overrides: Mutex<StartupOverrides>,
    pub last_job_id: AtomicUsize,
    pub last_open_target: Mutex<Option<String>>,
    pub list_cache: Mutex<ListCache>,
    /// Short-TTL cache used by the asynchronous remote-path completer.
    pub completion_cache: Mutex<CompletionCache>,
    /// Dynamically switchable progress sink shared with `SessionManager`.
    pub progress: RwLock<Arc<DynamicProgress>>,
    /// True while the interactive REPL owns stdin (even if `cmd:interactive`
    /// is toggled off with `set`).
    pub repl_mode: AtomicBool,
    /// Stdin supplied by the enclosing pipeline to built-in commands.
    pub pipe_stdin: Mutex<Option<PipeStdin>>,
    /// Recursion guard for `cmd:at-*` hook execution (shared by child runtimes).
    pub hook_active: Arc<AtomicBool>,
    /// Exit hooks that must fire at most once per process (shared by child runtimes).
    pub fired_hooks: Arc<Mutex<HashSet<String>>>,
}

/// Handle to all shared subsystems available to commands and the interpreter.
#[derive(Clone)]
pub struct Runtime {
    pub inner: Arc<RuntimeState>,
}

impl Runtime {
    pub fn new(
        sessions: Arc<SessionManager>,
        jobs: Arc<JobManager>,
        queue: Arc<QueueManager>,
        scheduler: Arc<Scheduler>,
        output: Output,
        interactive: bool,
    ) -> Self {
        Self {
            inner: Arc::new(RuntimeState {
                sessions,
                jobs,
                queue,
                scheduler,
                aliases: Arc::new(RwLock::new(AliasMap::new())),
                registry: RwLock::new(CommandRegistry::new()),
                output,
                interactive: AtomicBool::new(interactive),
                last_exit_code: AtomicI32::new(0),
                exit_requested: AtomicBool::new(false),
                exit_code: AtomicI32::new(0),
                history: Mutex::new(Vec::new()),
                executor: RwLock::new(None),
                startup_overrides: Mutex::new(StartupOverrides::default()),
                last_job_id: AtomicUsize::new(0),
                last_open_target: Mutex::new(None),
                list_cache: Mutex::new(ListCache::default()),
                completion_cache: Mutex::new(CompletionCache::default()),
                progress: RwLock::new(Arc::new(DynamicProgress::new(false))),
                repl_mode: AtomicBool::new(false),
                pipe_stdin: Mutex::new(None),
                hook_active: Arc::new(AtomicBool::new(false)),
                fired_hooks: Arc::new(Mutex::new(HashSet::new())),
            }),
        }
    }

    /// Construct a default runtime suitable for tests and script execution.
    pub fn default_script() -> Self {
        let settings: SharedSettings = Arc::new(RwLock::new(Settings::default()));
        let progress = Arc::new(SilentProgress);
        let sessions = Arc::new(SessionManager::new(Arc::clone(&settings), progress));
        let jobs = Arc::new(JobManager::new(
            Arc::clone(&settings),
            RateLimiter::default(),
        ));
        let queue = Arc::new(QueueManager::new(
            Arc::clone(&settings),
            jobs.as_ref().clone(),
        ));
        let scheduler = Arc::new(Scheduler::new(jobs.as_ref().clone()));
        let (output, _, _) = Output::buffered();
        let rt = Self::new(sessions, jobs, queue, scheduler, output, false);
        rt.wire_hooks();
        rt
    }

    /// Create a child runtime for `( ... )` / background execution. Shares
    /// managers, settings, registry, executor and output, but has an independent
    /// `last_exit_code` and `exit` flag and a private copy of the alias table.
    pub fn child(&self) -> Self {
        let aliases = self
            .aliases()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut child = Self::new(
            Arc::clone(&self.inner.sessions),
            Arc::clone(&self.inner.jobs),
            Arc::clone(&self.inner.queue),
            Arc::clone(&self.inner.scheduler),
            self.inner.output.clone(),
            self.interactive(),
        );
        child.set_last_exit_code(self.last_exit_code());
        *child
            .inner
            .aliases
            .write()
            .unwrap_or_else(|e| e.into_inner()) = aliases;
        *child
            .inner
            .registry
            .write()
            .unwrap_or_else(|e| e.into_inner()) = self.registry();
        *child
            .inner
            .executor
            .write()
            .unwrap_or_else(|e| e.into_inner()) = self.executor();
        *child
            .inner
            .startup_overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = self
            .inner
            .startup_overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        *child
            .inner
            .progress
            .write()
            .unwrap_or_else(|e| e.into_inner()) = self.progress();
        child
            .inner
            .repl_mode
            .store(self.repl_mode(), Ordering::Relaxed);
        if let Some(state) = Arc::get_mut(&mut child.inner) {
            state.hook_active = Arc::clone(&self.inner.hook_active);
            state.fired_hooks = Arc::clone(&self.inner.fired_hooks);
        }
        child.set_pipe_stdin(self.pipe_stdin());
        child
    }

    /// Create a child runtime with `stdout` replaced (used by `>` / `>>` and
    /// by the left-hand side of a pipeline). `child()` inherits this handle.
    pub fn with_stdout(&self, stdout: OutputHandle) -> Self {
        let mut child = self.child();
        if let Some(state) = Arc::get_mut(&mut child.inner) {
            state.output.stdout = stdout;
        }
        child
    }

    /// Stdin supplied by a pipeline to built-in commands, if any.
    pub fn pipe_stdin(&self) -> Option<PipeStdin> {
        self.inner
            .pipe_stdin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_pipe_stdin(&self, stdin: Option<PipeStdin>) {
        *self
            .inner
            .pipe_stdin
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = stdin;
    }

    /// Create a child runtime with the given pipeline stdin context.
    pub fn with_pipe_stdin(&self, stdin: Option<PipeStdin>) -> Self {
        let child = self.child();
        child.set_pipe_stdin(stdin);
        child
    }

    pub fn sessions(&self) -> Arc<SessionManager> {
        Arc::clone(&self.inner.sessions)
    }
    pub fn jobs(&self) -> Arc<JobManager> {
        Arc::clone(&self.inner.jobs)
    }
    pub fn queue(&self) -> Arc<QueueManager> {
        Arc::clone(&self.inner.queue)
    }
    pub fn scheduler(&self) -> Arc<Scheduler> {
        Arc::clone(&self.inner.scheduler)
    }
    pub fn settings(&self) -> SharedSettings {
        self.inner.sessions.settings()
    }
    pub fn aliases(&self) -> Arc<RwLock<AliasMap>> {
        Arc::clone(&self.inner.aliases)
    }
    pub fn registry(&self) -> CommandRegistry {
        self.inner
            .registry
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_registry(&self, registry: CommandRegistry) {
        *self
            .inner
            .registry
            .write()
            .unwrap_or_else(|e| e.into_inner()) = registry;
    }
    pub fn output(&self) -> Output {
        self.inner.output.clone()
    }
    pub fn stdout(&self) -> OutputHandle {
        self.inner.output.stdout.clone()
    }
    pub fn stderr(&self) -> OutputHandle {
        self.inner.output.stderr.clone()
    }

    pub fn interactive(&self) -> bool {
        self.inner.interactive.load(Ordering::Relaxed)
    }
    pub fn set_interactive(&self, value: bool) {
        self.inner.interactive.store(value, Ordering::Relaxed);
    }

    pub fn repl_mode(&self) -> bool {
        self.inner.repl_mode.load(Ordering::Relaxed)
    }
    pub fn set_repl_mode(&self, value: bool) {
        self.inner.repl_mode.store(value, Ordering::Relaxed);
    }

    /// Dynamic progress sink attached to the shared `SessionManager`.
    pub fn progress(&self) -> Arc<DynamicProgress> {
        Arc::clone(
            &self
                .inner
                .progress
                .read()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }
    pub fn attach_progress(&self, progress: Arc<DynamicProgress>) {
        *self
            .inner
            .progress
            .write()
            .unwrap_or_else(|e| e.into_inner()) = progress;
        self.sync_progress();
    }

    /// Flush both directory listings and asynchronous completion caches
    /// (invoked by `cache flush`).
    pub fn flush_completion_cache(&self) {
        self.inner
            .completion_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .flush();
    }

    pub fn last_exit_code(&self) -> i32 {
        self.inner.last_exit_code.load(Ordering::Relaxed)
    }
    pub fn set_last_exit_code(&self, code: i32) {
        self.inner.last_exit_code.store(code, Ordering::Relaxed);
    }

    pub fn exit_requested(&self) -> bool {
        self.inner.exit_requested.load(Ordering::Relaxed)
    }
    pub fn exit_code(&self) -> i32 {
        self.inner.exit_code.load(Ordering::Relaxed)
    }
    pub fn request_exit(&self, code: i32) {
        self.inner.exit_code.store(code, Ordering::Relaxed);
        self.inner.exit_requested.store(true, Ordering::Relaxed);
    }

    pub fn set_executor(&self, exec: Executor) {
        *self
            .inner
            .executor
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(exec);
    }
    pub fn executor(&self) -> Option<Executor> {
        self.inner
            .executor
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_startup_overrides(&self, overrides: StartupOverrides) {
        *self
            .inner
            .startup_overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = overrides;
    }
    pub fn startup_overrides(&self) -> StartupOverrides {
        self.inner
            .startup_overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_last_job_id(&self, id: usize) {
        self.inner.last_job_id.store(id, Ordering::Relaxed);
    }
    pub fn last_job_id(&self) -> usize {
        self.inner.last_job_id.load(Ordering::Relaxed)
    }

    pub fn set_last_open_target(&self, target: Option<String>) {
        *self
            .inner
            .last_open_target
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = target;
    }
    pub fn last_open_target(&self) -> Option<String> {
        self.inner
            .last_open_target
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Root cancellation token (Ctrl-C / SIGTERM / `kill all`).
    pub fn cancel_token(&self) -> CancellationToken {
        self.inner.jobs.cancel_token()
    }

    /// Wire `JobManager` / `QueueManager` completion callbacks to the
    /// `cmd:at-finish` and `cmd:at-queue-finish` hooks (B1.1).
    pub fn wire_hooks(&self) {
        let rt = self.clone();
        self.jobs().set_on_jobs_done(Some(Arc::new(move || {
            let rt = rt.clone();
            tokio::spawn(async move {
                rt.fire_event_hook("cmd:at-finish").await;
            });
        })));
        let rt = self.clone();
        self.queue().set_on_queue_finish(Some(Arc::new(move || {
            let rt = rt.clone();
            tokio::spawn(async move {
                rt.fire_event_hook("cmd:at-queue-finish").await;
            });
        })));
    }

    /// Execute a configured `cmd:at-*` hook via the shell interpreter.
    /// Re-entry is suppressed so hooks containing `exit` cannot recurse.
    pub async fn run_hook(&self, key: &str) -> i32 {
        let cmd = self
            .settings()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .string(key);
        if cmd.trim().is_empty() {
            return 0;
        }
        if self.inner.hook_active.swap(true, Ordering::SeqCst) {
            return 0;
        }
        // Run on a fresh child runtime so hooks still execute after `exit`
        // has set the root exit flag; recursion is blocked by `hook_active`.
        let child = self.child();
        let code = child.run_script(&cmd).await.code;
        self.inner.hook_active.store(false, Ordering::SeqCst);
        code
    }

    /// Like [`Self::run_hook`], but fires at most once per process (exit hooks).
    pub async fn run_hook_once(&self, key: &str) -> i32 {
        {
            let mut fired = self
                .inner
                .fired_hooks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !fired.insert(key.to_string()) {
                return 0;
            }
        }
        self.run_hook(key).await
    }

    /// Fire a job/queue completion hook; a non-zero hook exit code becomes the
    /// runtime's last exit code.
    pub async fn fire_event_hook(&self, key: &str) {
        let code = self.run_hook(key).await;
        if code != 0 {
            self.set_last_exit_code(code);
        }
    }

    /// Fire the `cmd:at-*` hooks appropriate for a shell exit of `policy`.
    pub async fn fire_exit_hooks(&self, policy: ExitPolicy) {
        match policy {
            ExitPolicy::Background => {
                self.run_hook_once("cmd:at-background").await;
                self.run_hook_once("cmd:at-exit").await;
                self.run_hook_once("cmd:at-exit-bg").await;
            }
            ExitPolicy::Wait | ExitPolicy::Kill => {
                self.run_hook_once("cmd:at-exit").await;
                self.run_hook_once("cmd:at-exit-fg").await;
            }
        }
    }

    /// Fire `cmd:at-terminate` once when the process actually terminates.
    pub async fn fire_terminate_hook(&self) {
        self.run_hook_once("cmd:at-terminate").await;
    }

    /// Synchronize rate limiter, connection limit, debug level, file
    /// logging, `cmd:interactive` and progress rendering after `set` / `unset`
    /// (T9.5, T11.1, T11.3).
    pub fn sync_managers(&self) {
        self.inner.sessions.sync_rate_limiter();
        self.inner.jobs.sync_connection_limit();
        let settings = self.settings();
        {
            let s = settings.read().unwrap_or_else(|e| e.into_inner());
            let debug = s.int("cmd:debug").clamp(0, 3) as u8;
            crate::config::set_debug_level(debug);
            crate::config::sync_file_logging(&s);
        }
        self.sync_progress();
    }

    /// Apply `cmd:interactive` + `cmd:show-status` to the progress sink.
    pub fn sync_progress(&self) {
        let s = self
            .settings()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let interactive = (self.repl_mode() || self.interactive()) && s.bool("cmd:interactive");
        self.set_interactive(interactive);
        self.progress()
            .set_enabled(interactive && s.bool("cmd:show-status"));
    }

    /// Run one already-expanded command vector through the interpreter.
    pub async fn run_argv(&self, argv: Vec<String>, opts: ExecOpts) -> CommandResult {
        match self.executor() {
            Some(exec) => exec.run_argv(self, argv, opts).await,
            None => {
                let Some((cmd, args)) = argv.split_first() else {
                    return CommandResult::ok();
                };
                match self.registry().lookup(cmd) {
                    Ok(command) => {
                        let mut ctx = CommandCtx::new(self.clone());
                        let result = command.run(&mut ctx, args).await;
                        result.emit(&self.output(), None);
                        result
                    }
                    Err(e) => {
                        let result = CommandResult::from_error(&e);
                        result.emit(&self.output(), Some(&e.to_string()));
                        result
                    }
                }
            }
        }
    }

    /// Parse and run a script string in this runtime.
    pub async fn run_script(&self, text: &str) -> CommandResult {
        match self.executor() {
            Some(exec) => exec.run_script(self, text).await,
            None => CommandResult::code(crate::lang::exec::execute_script(self, text).await),
        }
    }
}

impl fmt::Debug for Runtime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Runtime")
            .field("interactive", &self.interactive())
            .field("last_exit_code", &self.last_exit_code())
            .finish()
    }
}

/// Mutable per-command context passed to [`Command::run`].
pub struct CommandCtx {
    pub runtime: Runtime,
    /// Set by `command` so the executor bypasses alias expansion.
    pub skip_alias: bool,
    /// Current alias expansion depth (guarded by [`MAX_ALIAS_DEPTH`]).
    pub alias_depth: usize,
}

impl CommandCtx {
    pub fn new(runtime: Runtime) -> Self {
        Self {
            runtime,
            skip_alias: false,
            alias_depth: 0,
        }
    }

    pub fn sessions(&self) -> Arc<SessionManager> {
        self.runtime.sessions()
    }
    pub fn jobs(&self) -> Arc<JobManager> {
        self.runtime.jobs()
    }
    pub fn queue(&self) -> Arc<QueueManager> {
        self.runtime.queue()
    }
    pub fn scheduler(&self) -> Arc<Scheduler> {
        self.runtime.scheduler()
    }
    pub fn settings(&self) -> SharedSettings {
        self.runtime.settings()
    }
    pub fn aliases(&self) -> Arc<RwLock<AliasMap>> {
        self.runtime.aliases()
    }
    pub fn registry(&self) -> CommandRegistry {
        self.runtime.registry()
    }
    pub fn stdout(&self) -> OutputHandle {
        self.runtime.stdout()
    }
    pub fn stderr(&self) -> OutputHandle {
        self.runtime.stderr()
    }
    pub fn output(&self) -> Output {
        self.runtime.output()
    }
    pub fn pipe_stdin(&self) -> Option<PipeStdin> {
        self.runtime.pipe_stdin()
    }
    pub fn last_exit_code(&self) -> i32 {
        self.runtime.last_exit_code()
    }
    pub fn set_last_exit_code(&self, code: i32) {
        self.runtime.set_last_exit_code(code);
    }
    pub fn interactive(&self) -> bool {
        self.runtime.interactive()
    }
    pub fn executor(&self) -> Option<Executor> {
        self.runtime.executor()
    }
    pub fn cancel_token(&self) -> CancellationToken {
        self.runtime.cancel_token()
    }
    pub fn request_exit(&self, code: i32) {
        self.runtime.request_exit(code);
    }

    pub fn output_line(&self, line: &str) {
        let _ = self.stdout().write_line(line);
    }

    /// Run a command vector with explicit executor options (used by `command`).
    pub async fn run_argv(&self, argv: Vec<String>, opts: ExecOpts) -> CommandResult {
        self.runtime.run_argv(argv, opts).await
    }

    /// Parse and run a script string (used by `eval` / `source` / `glob`).
    pub async fn run_script(&self, text: &str) -> CommandResult {
        self.runtime.run_script(text).await
    }
}

/// The command interface (PLAN §2).
#[async_trait]
pub trait Command: Send + Sync {
    fn name(&self) -> &'static str;
    fn aliases(&self) -> &'static [&'static str] {
        &[]
    }
    fn help(&self) -> &'static str;
    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult;

    /// Bundled commands registered along with `self` (e.g. `FsCommands`).
    fn subcommands(&self) -> Vec<Arc<dyn Command>> {
        Vec::new()
    }
}

#[derive(Clone, Default)]
struct RegistryInner {
    commands: BTreeMap<String, Arc<dyn Command>>,
    /// Command-level alias (from `Command::aliases`) -> canonical name.
    aliases: BTreeMap<String, String>,
}

/// Registry of all available commands with unique-prefix lookup and auto help.
#[derive(Clone, Default)]
pub struct CommandRegistry {
    inner: Arc<RwLock<RegistryInner>>,
}

impl CommandRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register one command (and its [`Command::subcommands`]).
    pub fn register(&self, cmd: Arc<dyn Command>) -> &Self {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        Self::register_one(&mut inner, cmd, 0);
        self
    }

    fn register_one(inner: &mut RegistryInner, cmd: Arc<dyn Command>, depth: usize) {
        if depth > MAX_ALIAS_DEPTH {
            return;
        }
        let name = cmd.name().to_ascii_lowercase();
        inner.commands.insert(name.clone(), Arc::clone(&cmd));
        for alias in cmd.aliases() {
            inner
                .aliases
                .insert(alias.to_ascii_lowercase(), name.clone());
        }
        for sub in cmd.subcommands() {
            Self::register_one(inner, sub, depth + 1);
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Command>> {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let key = name.to_ascii_lowercase();
        if let Some(cmd) = inner.commands.get(&key) {
            return Some(Arc::clone(cmd));
        }
        inner
            .aliases
            .get(&key)
            .and_then(|canonical| inner.commands.get(canonical))
            .cloned()
    }

    /// Resolve an exact name, command alias, or unique prefix abbreviation.
    pub fn lookup(&self, name: &str) -> Result<Arc<dyn Command>> {
        if let Some(cmd) = self.get(name) {
            return Ok(cmd);
        }
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let needle = name.to_ascii_lowercase();
        if needle.is_empty() {
            return Err(Error::Command("unknown command ''".into()));
        }
        let mut matches: BTreeSet<String> = BTreeSet::new();
        for candidate in inner.commands.keys().chain(inner.aliases.keys()) {
            if candidate.starts_with(&needle) {
                let canonical = inner
                    .aliases
                    .get(candidate)
                    .cloned()
                    .unwrap_or_else(|| candidate.clone());
                matches.insert(canonical);
            }
        }
        match matches.len() {
            0 => Err(Error::Command(format!("unknown command '{name}'"))),
            1 => Ok(Arc::clone(
                inner
                    .commands
                    .get(matches.iter().next().unwrap_or(&String::new()))
                    .ok_or_else(|| Error::Command(format!("unknown command '{name}'")))?,
            )),
            _ => Err(Error::Command(format!(
                "ambiguous command '{name}' (matches: {})",
                matches.into_iter().collect::<Vec<_>>().join(", ")
            ))),
        }
    }

    pub fn names(&self) -> Vec<String> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .commands
            .keys()
            .cloned()
            .collect()
    }

    pub fn command_aliases(&self) -> Vec<(String, String)> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .aliases
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Generate `help` / `help <cmd>` output from the registry (SPEC §4.2).
    pub fn help(&self, name: Option<&str>) -> Result<String> {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        match name {
            None => {
                let mut lines = Vec::new();
                for (cmd_name, cmd) in &inner.commands {
                    let summary = cmd.help().lines().next().unwrap_or("").trim();
                    lines.push(format!("{cmd_name} - {summary}"));
                }
                Ok(lines.join("\n"))
            }
            Some(name) => {
                let key = name.to_ascii_lowercase();
                let canonical = inner
                    .commands
                    .get(&key)
                    .map(|_| key.clone())
                    .or_else(|| inner.aliases.get(&key).cloned());
                if let Some(canonical) = canonical {
                    return Ok(inner
                        .commands
                        .get(&canonical)
                        .map(|c| c.help().trim().to_string())
                        .unwrap_or_default());
                }
                drop(inner);
                let cmd = self.lookup(name)?;
                Ok(cmd.help().trim().to_string())
            }
        }
    }
}

/// Recursively expand the leading word of `argv` via the alias table.
///
/// Returns an error (`alias loop`, exit code 2) when expansion exceeds
/// [`MAX_ALIAS_DEPTH`]. When `skip_alias` is true (the `command` builtin), the
/// leading word is passed through untouched.
pub fn expand_alias(
    rt: &Runtime,
    argv: Vec<String>,
    skip_alias: bool,
    depth: usize,
) -> Result<Vec<String>> {
    if skip_alias || argv.is_empty() {
        return Ok(argv);
    }
    let expanded = rt
        .aliases()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&argv[0])
        .cloned();
    let Some(replacement) = expanded else {
        return Ok(argv);
    };
    if depth >= MAX_ALIAS_DEPTH {
        return Err(Error::Command("alias loop".into()));
    }
    let mut next = replacement;
    next.extend(argv.into_iter().skip(1));
    if next.first().map(String::as_str) == Some("command") {
        return Ok(next);
    }
    expand_alias(rt, next, false, depth + 1)
}

// ---------------------------------------------------------------------------
// T11.1 error classification and user-facing hints
// ---------------------------------------------------------------------------

/// Human-readable error description with classification hint (bilingual),
/// redacting any credentials before display (SPEC §8).
///
/// The original `Error::to_string()` is preserved verbatim so callers can
/// still match on protocol messages; the suffix explains whether the failure
/// is retryable and which setting controls retries.
pub fn describe_error(e: &Error, settings: &Settings) -> String {
    let base = crate::config::redact_secrets(&e.to_string());
    let retries = settings.int("net:max-retries");
    let hint = match e {
        Error::Auth(_) => Some("认证失败 / authentication failed (check user and password)"),
        Error::PermissionDenied(_) => Some("权限不足 / permission denied (fatal)"),
        Error::Unsupported(_) => Some("后端不支持 / unsupported by backend (fatal)"),
        Error::NotConnected(_) => Some("未连接 / not connected (use 'open <url>')"),
        Error::Path(_) => Some("路径错误 / path error (fatal)"),
        Error::Timeout | Error::Connect(_) => Some(if e.is_retryable() && retries > 0 {
            "网络错误 / network error (retryable; net:max-retries exhausted)"
        } else {
            "网络错误 / network error (retryable; try 'set net:max-retries N')"
        }),
        Error::Io(_) | Error::Remote(_) => {
            if e.is_retryable() {
                Some(if retries > 0 {
                    "传输中断 / transient transfer failure (retryable; net:max-retries exhausted)"
                } else {
                    "传输中断 / transient transfer failure (retryable; try 'set net:max-retries N')"
                })
            } else {
                Some("文件/远端错误 / file or remote error (fatal)")
            }
        }
        Error::Aborted => Some("操作已取消 / operation cancelled"),
        Error::Command(_) | Error::Protocol(_) | Error::Other(_) => None,
    };
    match hint {
        Some(h) => format!("{base} ({h})"),
        None => base,
    }
}

/// Report a [`core::Error`] to stderr with its classified hint and exit code.
pub fn report_error(ctx: &CommandCtx, e: &Error) -> CommandResult {
    let shared = ctx.settings();
    let settings = shared.read().unwrap_or_else(|err| err.into_inner());
    let msg = describe_error(e, &settings);
    drop(settings);
    let code = e.exit_code();
    let _ = ctx.stderr().write_line(&msg);
    CommandResult::code(code)
}

// ---------------------------------------------------------------------------
// T11.4 temporary file directories and cleanup
// ---------------------------------------------------------------------------

static TEMP_DIRS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn temp_dirs() -> &'static Mutex<HashSet<PathBuf>> {
    TEMP_DIRS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Remember a directory where a transfer may create `.moftp-*` temporary
/// files so signal/exit cleanup can reach it even for `-o /other/dir/file`.
pub fn register_temp_dir(dir: impl AsRef<Path>) {
    let dir = dir.as_ref();
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(dir)
    };
    temp_dirs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(abs);
}

/// Remove leftover `.moftp-tmp-*`, `.moftp-part-*` and pget status files in
/// all registered (and `extra_dirs`) directories. Returns the number removed.
pub fn cleanup_temp_files(extra_dirs: &[PathBuf]) -> usize {
    let mut dirs = temp_dirs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    dirs.extend(extra_dirs.iter().cloned());
    if let Ok(cwd) = std::env::current_dir() {
        dirs.insert(cwd);
    }
    dirs.insert(std::env::temp_dir());
    let mut removed = 0;
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            // `.lftp-pget-status` is resume state (SPEC §5.6/§7): keep it on
            // exit so `pget -c` can resume an interrupted download.
            let is_temp = name.starts_with(".moftp-tmp-")
                || name.starts_with(".moftp-part-")
                || name.ends_with(".lftp-pget-status.tmp");
            if is_temp
                && entry.file_type().is_ok_and(|t| !t.is_dir())
                && std::fs::remove_file(entry.path()).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_classification_and_redaction() {
        let s = Settings::default();
        let msg = describe_error(&Error::Auth("PASS topsecret".into()), &s);
        assert!(msg.contains("认证失败"));
        assert!(msg.contains("PASS ***"));
        assert!(!msg.contains("topsecret"));
        assert_eq!(Error::Auth("bad".into()).exit_code(), 1);
        assert_eq!(Error::Command("bad".into()).exit_code(), 2);
    }

    #[test]
    fn cleanup_removes_only_moftp_temp_files() {
        let dir = std::env::temp_dir().join(format!("moftp-cleanup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".moftp-tmp-1-1"), b"tmp").unwrap();
        std::fs::write(dir.join("a.lftp-pget-status.tmp"), b"tmp").unwrap();
        std::fs::write(dir.join("a.lftp-pget-status"), b"status").unwrap();
        std::fs::write(dir.join("keep.txt"), b"keep").unwrap();
        let n = cleanup_temp_files(std::slice::from_ref(&dir));
        assert_eq!(n, 2);
        assert!(!dir.join(".moftp-tmp-1-1").exists());
        assert!(!dir.join("a.lftp-pget-status.tmp").exists());
        assert!(
            dir.join("a.lftp-pget-status").exists(),
            "status file is resume state"
        );
        assert!(dir.join("keep.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
