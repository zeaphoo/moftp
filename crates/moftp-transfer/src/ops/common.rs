//! Shared transfer kernel: cancellation, rate limiting, progress, temp files,
//! integrity checks and retry backoff (T4.1 / T4.4).

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use moftp_core::error::{Error, Result};
use moftp_core::fs::BoxReader;
use moftp_core::path::basename;
use moftp_core::rate::RateLimiter;
use moftp_core::settings::{Settings, SharedSettings};
use moftp_core::{DynFs, ProgressSink};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_util::sync::CancellationToken;

use crate::session::Session;

const BUF_SIZE: usize = 64 * 1024;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Read shared settings, recovering from a poisoned lock.
pub fn settings_read(settings: &SharedSettings) -> std::sync::RwLockReadGuard<'_, Settings> {
    settings.read().unwrap_or_else(|e| e.into_inner())
}

/// Bytes transferred and wall-clock duration of a completed operation.
#[derive(Debug, Clone, Copy, Default)]
pub struct TransferStats {
    pub bytes: u64,
    pub total: Option<u64>,
    pub elapsed: Duration,
}

/// ASCII conversion mode for `-a` (SPEC §5.4 / §5.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AsciiMode {
    #[default]
    Binary,
    /// Remote CRLF -> local LF (`get -a`).
    Download,
    /// Local LF -> remote CRLF (`put -a`).
    Upload,
}

#[derive(Default)]
struct AsciiState {
    pending_cr: bool,
}

impl AsciiState {
    fn transform(&mut self, input: &[u8], mode: AsciiMode, out: &mut Vec<u8>) {
        if mode == AsciiMode::Binary {
            out.extend_from_slice(input);
            return;
        }
        out.reserve(input.len());
        for &b in input {
            if self.pending_cr {
                self.pending_cr = false;
                if b != b'\n' {
                    out.push(b'\r');
                }
            }
            if b == b'\r' {
                self.pending_cr = true;
            } else if mode == AsciiMode::Upload && b == b'\n' {
                out.extend_from_slice(b"\r\n");
            } else {
                out.push(b);
            }
        }
    }

    fn finish(&mut self, mode: AsciiMode, out: &mut Vec<u8>) {
        if self.pending_cr && mode != AsciiMode::Binary {
            out.push(b'\r');
            self.pending_cr = false;
        }
    }
}

/// Optional hook invoked after every chunk written by [`transfer_file_with_hook`].
#[async_trait]
pub trait TransferHook: Send + Sync {
    async fn on_bytes(&self, _delta: u64, _total_bytes: u64) -> Result<()> {
        Ok(())
    }
}

pub struct NoopHook;

#[async_trait]
impl TransferHook for NoopHook {}

/// Link a per-operation cancellation token to a parent token without spawning
/// a background task; aborting the link is a no-op.
pub struct CancelLink {
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for CancelLink {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Cancel `child` when `parent` is cancelled. The returned guard must be kept
/// alive for the duration of the operation.
pub fn link_cancel(parent: CancellationToken, child: CancellationToken) -> CancelLink {
    if parent.is_cancelled() {
        child.cancel();
        return CancelLink { task: None };
    }
    let task = tokio::spawn(async move {
        parent.cancelled().await;
        child.cancel();
    });
    CancelLink { task: Some(task) }
}

/// Sleep for `d`, returning `false` if cancelled before the delay elapsed.
pub async fn sleep_or_cancel(d: Duration, cancel: &CancellationToken) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    if d.is_zero() {
        return true;
    }
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(d) => true,
    }
}

/// Wrap a reader so that backends running their own copy loop (`write_from`)
/// abort promptly when the token is cancelled.
pub struct CancelReader<R> {
    inner: R,
    cancel: CancellationToken,
}

impl<R> CancelReader<R> {
    pub fn new(inner: R, cancel: CancellationToken) -> Self {
        Self { inner, cancel }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for CancelReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.cancel.is_cancelled() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "transfer cancelled",
            )));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

/// Translate a backend/copy error into [`Error::Aborted`] when cancellation
/// was requested, so callers never retry a user cancellation.
pub fn map_cancel_error(err: Error, cancel: &CancellationToken) -> Error {
    match &err {
        Error::Aborted => err,
        Error::Io(e) if e.kind() == io::ErrorKind::Interrupted && cancel.is_cancelled() => {
            Error::Aborted
        }
        _ if cancel.is_cancelled() => Error::Aborted,
        _ => err,
    }
}

/// Copy `reader` to `writer` with shared rate limiting, progress reporting,
/// cancellation checks and an optional byte-progress hook.
#[allow(clippy::too_many_arguments)]
pub async fn transfer_file_with_hook<W: AsyncWrite + Unpin + Send>(
    reader: BoxReader,
    writer: W,
    label: &str,
    total: Option<u64>,
    limiter: &RateLimiter,
    progress: &Arc<dyn ProgressSink>,
    cancel: &CancellationToken,
    hook: &(dyn TransferHook + 'static),
) -> Result<u64> {
    progress.start(label, total);
    let result = copy_loop(
        label,
        reader,
        writer,
        limiter,
        progress,
        cancel,
        hook,
        AsciiMode::Binary,
    )
    .await;
    progress.finish(label, result.is_ok());
    result
}

/// Plain transfer kernel (T4.1).
pub async fn transfer_file<W: AsyncWrite + Unpin + Send>(
    reader: BoxReader,
    writer: W,
    label: &str,
    total: Option<u64>,
    limiter: &RateLimiter,
    progress: &Arc<dyn ProgressSink>,
    cancel: &CancellationToken,
) -> Result<u64> {
    transfer_file_with_hook(
        reader, writer, label, total, limiter, progress, cancel, &NoopHook,
    )
    .await
}

/// Transfer kernel with ASCII mode conversion and a byte-progress hook.
#[allow(clippy::too_many_arguments)]
pub async fn transfer_file_mode<W: AsyncWrite + Unpin + Send>(
    reader: BoxReader,
    writer: W,
    label: &str,
    total: Option<u64>,
    limiter: &RateLimiter,
    progress: &Arc<dyn ProgressSink>,
    cancel: &CancellationToken,
    hook: &(dyn TransferHook + 'static),
    ascii: AsciiMode,
) -> Result<u64> {
    let total = if ascii == AsciiMode::Binary {
        total
    } else {
        None
    };
    progress.start(label, total);
    let result = copy_loop(
        label, reader, writer, limiter, progress, cancel, hook, ascii,
    )
    .await;
    progress.finish(label, result.is_ok());
    result
}

#[allow(clippy::too_many_arguments)]
async fn copy_loop<W: AsyncWrite + Unpin + Send>(
    label: &str,
    mut reader: BoxReader,
    mut writer: W,
    limiter: &RateLimiter,
    progress: &Arc<dyn ProgressSink>,
    cancel: &CancellationToken,
    hook: &(dyn TransferHook + 'static),
    ascii: AsciiMode,
) -> Result<u64> {
    let mut buf = vec![0u8; BUF_SIZE];
    let mut out = Vec::with_capacity(BUF_SIZE + 2);
    let mut state = AsciiState::default();
    let mut bytes = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Err(Error::Aborted);
        }
        let n = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::Aborted),
            res = reader.read(&mut buf) => res.map_err(Error::Io)?,
        };
        if n == 0 {
            break;
        }
        limiter.acquire(n).await;
        if cancel.is_cancelled() {
            return Err(Error::Aborted);
        }
        out.clear();
        state.transform(&buf[..n], ascii, &mut out);
        if !out.is_empty() {
            writer.write_all(&out).await.map_err(Error::Io)?;
            let delta = out.len() as u64;
            bytes += delta;
            progress.update(label, delta);
            hook.on_bytes(delta, bytes).await?;
        }
    }
    out.clear();
    state.finish(ascii, &mut out);
    if !out.is_empty() {
        writer.write_all(&out).await.map_err(Error::Io)?;
        let delta = out.len() as u64;
        bytes += delta;
        progress.update(label, delta);
        hook.on_bytes(delta, bytes).await?;
    }
    if cancel.is_cancelled() {
        return Err(Error::Aborted);
    }
    writer.flush().await.map_err(Error::Io)?;
    Ok(bytes)
}

/// Generate a unique temporary file name in the target's directory.
pub fn temp_file_name(tag: &str) -> String {
    format!(
        ".moftp-{tag}-{}-{}",
        std::process::id(),
        TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// RAII cleanup guard for a sibling temporary file. Dropping it without a
/// successful [`Self::commit`] removes the file, including on cancellation.
pub struct TempFile {
    path: PathBuf,
    committed: bool,
}

impl TempFile {
    /// Create a fresh `.moftp-tmp-<pid>-<seq>` file next to `target`.
    pub async fn create(target: &Path) -> Result<(Self, tokio::fs::File)> {
        let dir = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let path = dir.join(temp_file_name("tmp"));
        let file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .await
            .map_err(Error::Io)?;
        Ok((
            Self {
                path,
                committed: false,
            },
            file,
        ))
    }

    /// Create a named sibling temp file (used for pget status / chunks).
    pub fn sibling(dir: &Path, name: impl AsRef<str>) -> Self {
        Self {
            path: dir.join(name.as_ref()),
            committed: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Flush, sync, preserve existing target permissions and atomically
    /// replace `target`. On error the temp file is removed.
    pub async fn commit(mut self, mut file: tokio::fs::File, target: &Path) -> Result<()> {
        self.committed = true;
        let flush = file.flush().await.map_err(Error::Io);
        let sync = match flush {
            Ok(()) => file.sync_all().await.map_err(Error::Io),
            Err(e) => Err(e),
        };
        drop(file);
        if let Err(e) = sync {
            let _ = tokio::fs::remove_file(&self.path).await;
            return Err(e);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            if let Ok(meta) = tokio::fs::metadata(target).await {
                let _ = tokio::fs::set_permissions(
                    &self.path,
                    std::fs::Permissions::from_mode(meta.mode() & 0o7777),
                )
                .await;
            }
        }
        if let Err(e) = tokio::fs::rename(&self.path, target).await {
            let _ = tokio::fs::remove_file(&self.path).await;
            return Err(Error::Io(e));
        }
        Ok(())
    }

    /// Remove the temp file now (idempotent).
    pub async fn cleanup(&mut self) {
        if !self.committed {
            let _ = tokio::fs::remove_file(&self.path).await;
            self.committed = true;
        }
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Compute the SHA-256 digest of a local file.
pub async fn sha256_file(path: &Path) -> Result<String> {
    let reader = tokio::fs::File::open(path).await.map_err(Error::Io)?;
    sha256_reader(Box::pin(reader)).await
}

/// Compute the SHA-256 digest of any reader.
pub async fn sha256_reader(mut reader: BoxReader) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; BUF_SIZE];
    loop {
        let n = reader.read(&mut buf).await.map_err(Error::Io)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_digest(&hasher.finalize()))
}

pub fn hex_digest(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// When `xfer:verify` is enabled, compare the SHA-256 of the remote source
/// with the local destination.
pub async fn verify_sha256(fs: &DynFs, remote: &str, local: &Path) -> Result<()> {
    let remote_reader = fs.read_range(remote, 0, None).await?;
    let remote_hash = sha256_reader(remote_reader).await?;
    let local_hash = sha256_file(local).await?;
    if remote_hash != local_hash {
        return Err(Error::Other(format!(
            "SHA256 verification failed for {remote}: remote {remote_hash} != local {local_hash}"
        )));
    }
    Ok(())
}

/// Resolve a local destination for `get`, honoring `-o`, `-O`,
/// `xfer:destination-directory` and the security boundary of `lcwd`.
pub fn resolve_local_target(
    session: &Session,
    remote: &str,
    output: Option<&Path>,
    base: Option<&Path>,
) -> Result<PathBuf> {
    let name = basename(remote);
    let lcwd = session
        .lcwd
        .try_read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let within_lcwd = |target: &Path| -> Result<()> {
        // SPEC §8: relative local paths may not escape `lcd`; explicit absolute
        // paths (`-O` / `-o`) are allowed.
        if let (Some(root), Some(stripped)) = (lcwd.to_str(), target.to_str()) {
            let normalized = moftp_core::path::normalize_remote(&stripped.replace('\\', "/"));
            let root_norm = moftp_core::path::normalize_remote(&root.replace('\\', "/"));
            let prefix = format!("{}/", root_norm.trim_end_matches('/'));
            if normalized != root_norm.trim_end_matches('/') && !normalized.starts_with(&prefix) {
                return Err(Error::Path(format!(
                    "local target escapes current directory: {target:?}"
                )));
            }
        }
        Ok(())
    };
    let resolve_relative = |path: &Path| -> Result<PathBuf> {
        let expanded = expand_local(path);
        if expanded.is_absolute() {
            return Ok(expanded);
        }
        let target = lcwd.join(&expanded);
        within_lcwd(&target)?;
        Ok(target)
    };
    if let Some(out) = output {
        return resolve_relative(out);
    }
    if let Some(dir) = base {
        return Ok(resolve_relative(dir)?.join(&name));
    }
    let target = lcwd.join(&name);
    within_lcwd(&target)?;
    Ok(target)
}

fn expand_local(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    moftp_core::path::expand_tilde(&s)
}

/// Backoff policy derived from `net:max-retries` and
/// `net:reconnect-interval-base/multiplier/max`.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_retries: usize,
    pub base: Duration,
    pub multiplier: f64,
    pub max: Duration,
}

impl RetryPolicy {
    pub fn from_settings(s: &Settings) -> Self {
        let f = |key: &str, default: f64| {
            s.get(key)
                .map(|v| v.as_str().parse::<f64>().unwrap_or(default))
                .unwrap_or(default)
                .max(0.0)
        };
        Self {
            max_retries: s.int("net:max-retries").max(0) as usize,
            base: Duration::from_secs_f64(f("net:reconnect-interval-base", 15.0)),
            multiplier: f("net:reconnect-interval-multiplier", 1.5).max(1.0),
            max: Duration::from_secs_f64(f("net:reconnect-interval-max", 300.0)),
        }
    }

    /// Delay before retry attempt `attempt` (0-based).
    pub fn delay(&self, attempt: usize) -> Duration {
        let secs = self.base.as_secs_f64() * self.multiplier.powi(attempt as i32);
        Duration::from_secs_f64(secs.min(self.max.as_secs_f64())).max(self.base.min(self.max))
    }
}

/// Run `op` up to `max_retries + 1` times, retrying only retryable errors.
/// `op` is responsible for recomputing offsets on each attempt.
pub async fn with_retry<T, F, Fut>(
    policy: &RetryPolicy,
    cancel: &CancellationToken,
    mut op: F,
) -> Result<T>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    for attempt in 0..=policy.max_retries {
        if cancel.is_cancelled() {
            return Err(Error::Aborted);
        }
        match op(attempt).await {
            Ok(v) => return Ok(v),
            Err(e) => {
                if matches!(e, Error::Aborted) || !e.is_retryable() {
                    return Err(e);
                }
                if attempt == policy.max_retries {
                    return Err(e);
                }
                tracing::warn!(
                    "transfer attempt {} failed ({e}); retrying in {:?}",
                    attempt + 1,
                    policy.delay(attempt)
                );
                if !sleep_or_cancel(policy.delay(attempt), cancel).await {
                    return Err(Error::Aborted);
                }
            }
        }
    }
    Err(Error::Aborted)
}

/// Resolve a remote path against the session's current remote directory.
pub async fn resolve_remote(session: &Session, path: &str) -> String {
    let cwd = session.cwd.read().await.clone();
    moftp_core::path::join_remote(&cwd, path)
}

/// Format a compact transfer label for progress reporting.
pub fn transfer_label(name: &str) -> String {
    name.to_string()
}

/// Compute the current size of a local file, returning `0` if it does not exist.
pub async fn local_size(path: &Path) -> Result<u64> {
    match tokio::fs::metadata(path).await {
        Ok(m) => Ok(m.len()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(Error::Io(e)),
    }
}

/// Whether a local file exists (including as a directory).
pub async fn local_exists(path: &Path) -> bool {
    tokio::fs::symlink_metadata(path).await.is_ok()
}

/// A truncated stream is a retryable transport error.
pub fn short_read(what: &str) -> Error {
    Error::Io(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        format!("short {what}: transfer ended before expected size"),
    ))
}

/// Elapsed time helper for [`TransferStats`].
pub fn elapsed_since(start: Instant) -> Duration {
    start.elapsed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use moftp_core::settings::Value;
    use std::io::Cursor;

    #[tokio::test]
    async fn ascii_filter_handles_chunks_split_at_crlf() {
        let input = b"a\r\nb\r".to_vec();
        let mut state = AsciiState::default();
        let mut out = Vec::new();
        state.transform(&input[..3], AsciiMode::Download, &mut out);
        state.transform(&input[3..], AsciiMode::Download, &mut out);
        state.finish(AsciiMode::Download, &mut out);
        assert_eq!(out, b"a\nb\r");

        let mut state = AsciiState::default();
        let mut out = Vec::new();
        state.transform(b"a\nb\r", AsciiMode::Upload, &mut out);
        state.transform(b"\nc\n", AsciiMode::Upload, &mut out);
        state.finish(AsciiMode::Upload, &mut out);
        assert_eq!(out, b"a\r\nb\r\nc\r\n");
    }

    #[tokio::test]
    async fn with_retry_backoff_and_abort() {
        let mut s = Settings::default();
        s.set_str("net:max-retries", "3").unwrap();
        s.set("net:reconnect-interval-base", Value::Float(0.001));
        s.set("net:reconnect-interval-multiplier", Value::Float(2.0));
        s.set("net:reconnect-interval-max", Value::Float(0.004));
        let policy = RetryPolicy::from_settings(&s);
        assert_eq!(policy.delay(0), Duration::from_secs_f64(0.001));
        assert_eq!(policy.delay(2), Duration::from_secs_f64(0.004));

        let cancel = CancellationToken::new();
        let mut attempts = 0;
        let res: Result<u64> = with_retry(&policy, &cancel, |_| {
            attempts += 1;
            let a = attempts;
            async move {
                if a < 3 {
                    Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "drop",
                    )))
                } else {
                    Ok(42)
                }
            }
        })
        .await;
        assert_eq!(res.unwrap(), 42);
        assert_eq!(attempts, 3);

        // Fatal error stops immediately.
        let mut attempts = 0;
        let res: Result<()> = with_retry(&policy, &cancel, |_| {
            attempts += 1;
            async { Err(Error::Auth("bad".into())) }
        })
        .await;
        assert!(matches!(res, Err(Error::Auth(_))));
        assert_eq!(attempts, 1);

        // Cancellation during backoff stops immediately.
        let cancel = CancellationToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            c.cancel();
        });
        let mut attempts = 0;
        let res: Result<()> = with_retry(
            &RetryPolicy {
                max_retries: 100,
                base: Duration::from_secs(10),
                multiplier: 1.0,
                max: Duration::from_secs(10),
            },
            &cancel,
            |_| {
                attempts += 1;
                async {
                    Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "drop",
                    )))
                }
            },
        )
        .await;
        assert!(matches!(res, Err(Error::Aborted)));
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn transfer_file_reports_progress_and_cancellation() {
        let progress: Arc<dyn ProgressSink> = Arc::new(moftp_core::SilentProgress);
        let limiter = RateLimiter::default();
        let cancel = CancellationToken::new();
        let n = transfer_file(
            Box::pin(Cursor::new(vec![7u8; 1024])),
            Vec::new(),
            "test",
            Some(1024),
            &limiter,
            &progress,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(n, 1024);

        cancel.cancel();
        let err = transfer_file(
            Box::pin(Cursor::new(vec![7u8; 1024])),
            Vec::new(),
            "test",
            Some(1024),
            &limiter,
            &progress,
            &cancel,
        )
        .await;
        assert!(matches!(err, Err(Error::Aborted)));
    }
}
