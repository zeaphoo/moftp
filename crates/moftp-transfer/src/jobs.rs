//! Background jobs, cancellation and global concurrency limits (WBS T7.1,
//! T7.2, T7.5; SPEC §6.1, §6.3, §4.2).
//!
//! Every job submitted through [`JobManager`] passes through a single state
//! machine (`Queued` -> `Running` -> `Done` / `Failed` / `Stopped`, plus an
//! optional `Suspended` transition for SIGTSTP hooks) and is gated by a shared
//! `net:connection-limit` semaphore ([`ConnectionLimit`]).

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use moftp_core::error::{Error, Result};
use moftp_core::rate::RateLimiter;
use moftp_core::settings::SharedSettings;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::ops::common::{settings_read, sleep_or_cancel, TransferStats};

/// Maximum time `kill` / `shutdown` waits for a cancelled job before aborting.
const ABORT_TIMEOUT: Duration = Duration::from_secs(3);

/// Execution body of a background job. The token is cancelled by `kill`,
/// `cancel_all` or `shutdown` with `ExitPolicy::Kill`.
pub type JobExec = Arc<
    dyn Fn(CancellationToken) -> Pin<Box<dyn Future<Output = Result<i32>> + Send>> + Send + Sync,
>;

/// Execution body that can also report live byte progress into the job's
/// [`TransferStats`].
pub type JobExecWithProgress = Arc<
    dyn Fn(CancellationToken, ProgressHandle) -> Pin<Box<dyn Future<Output = Result<i32>> + Send>>
        + Send
        + Sync,
>;

/// Cloneable handle used by job bodies to publish real-time transfer progress.
/// Jobs that never call it report zero bytes.
#[derive(Clone, Debug, Default)]
pub struct ProgressHandle {
    inner: Arc<Mutex<(u64, Option<u64>)>>,
}

impl ProgressHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the current byte count and optional expected total.
    pub fn set(&self, bytes: u64, total: Option<u64>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = (bytes, total);
    }

    /// Add `delta` bytes to the current count.
    pub fn add(&self, delta: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = guard.0.saturating_add(delta);
    }

    pub fn set_total(&self, total: Option<u64>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.1 = total;
    }

    pub fn bytes(&self) -> u64 {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).0
    }

    pub fn total(&self) -> Option<u64> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).1
    }

    pub fn snapshot(&self) -> TransferStats {
        let (bytes, total) = *self.inner.lock().unwrap_or_else(|e| e.into_inner());
        TransferStats {
            bytes,
            total,
            elapsed: Duration::ZERO,
        }
    }
}

/// Job lifecycle states (SPEC §6.1). `Suspended` is the additional state
/// entered by [`JobManager::mark_suspended`] (^Z / `suspend` hook).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JobState {
    Queued,
    Running,
    Done,
    Failed,
    Stopped,
    Suspended,
}

impl JobState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Failed | Self::Stopped | Self::Suspended
        )
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }

    /// Exit code used when a job is terminated by cancellation.
    pub fn cancelled_exit_code(self) -> i32 {
        match self {
            Self::Stopped => 130,
            _ => 0,
        }
    }
}

impl fmt::Display for JobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Queued => "Queued",
            Self::Running => "Running",
            Self::Done => "Done",
            Self::Failed => "Failed",
            Self::Stopped => "Stopped",
            Self::Suspended => "Suspended",
        };
        f.write_str(name)
    }
}

/// Snapshot of a job suitable for `jobs` output.
#[derive(Clone, Debug)]
pub struct JobInfo {
    pub id: usize,
    pub label: String,
    pub state: JobState,
    pub stats: TransferStats,
    pub exit_code: Option<i32>,
}

impl JobInfo {
    /// Render one line of `jobs` output (SPEC §4.2):
    /// `[1] Running <command>  <bytes>/<total> (<rate>/s, ETA <HH:MM:SS>)`.
    pub fn display(&self) -> String {
        let total = self
            .stats
            .total
            .map_or_else(|| "?".to_string(), |t| t.to_string());
        let elapsed = self.stats.elapsed.max(Duration::from_millis(1));
        let rate = (self.stats.bytes as f64 / elapsed.as_secs_f64()) as u64;
        let eta = match self.stats.total {
            Some(total) if total > self.stats.bytes => {
                let secs = ((total - self.stats.bytes) as f64 / rate.max(1) as f64).ceil() as u64;
                format!(
                    "{:02}:{:02}:{:02}",
                    secs / 3600,
                    (secs % 3600) / 60,
                    secs % 60
                )
            }
            Some(_) => "00:00:00".into(),
            None => "--:--:--".into(),
        };
        format!(
            "[{}] {} {}  {}/{total} ({rate}B/s, ETA {eta})",
            self.id, self.state, self.label, self.stats.bytes
        )
    }
}

impl fmt::Display for JobInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display())
    }
}

/// Lightweight public job view matching PLAN §2 (`Job`); carries the job's
/// cancellation token so callers can cancel a single job directly.
#[derive(Clone, Debug)]
pub struct Job {
    pub id: usize,
    pub label: String,
    pub state: JobState,
    pub stats: TransferStats,
    pub cancel: CancellationToken,
}

/// Process-wide exit behavior for unfinished jobs (`exit [bg|kill]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ExitPolicy {
    /// Default: wait for active jobs to finish (`exit` / `exit wait`).
    #[default]
    Wait,
    /// Leave jobs running without waiting (`exit bg` / nohup-style detach).
    Background,
    /// Cancel all jobs and wait (aborting after 3s) (`exit kill`).
    Kill,
}

impl ExitPolicy {
    /// Parse the optional argument of `exit [bg|kill|wait]`.
    pub fn parse(arg: &str) -> Result<Self> {
        match arg.trim().to_ascii_lowercase().as_str() {
            "" | "wait" | "top" | "parent" => Ok(Self::Wait),
            "bg" | "background" | "nohup" => Ok(Self::Background),
            "kill" => Ok(Self::Kill),
            other => Err(Error::Command(format!("invalid exit policy: {other}"))),
        }
    }
}

/// Convenience helper for CLI `exit` handlers.
pub fn exit_policy(arg: Option<&str>) -> Result<ExitPolicy> {
    ExitPolicy::parse(arg.unwrap_or(""))
}

/// Shared `net:connection-limit` semaphore used by both [`JobManager`] and
/// [`QueueManager`](crate::queue::QueueManager). Changes to the setting via
/// `set net:connection-limit` take effect on subsequent acquisitions.
#[derive(Clone)]
pub struct ConnectionLimit {
    inner: Arc<LimitInner>,
}

struct LimitInner {
    sem: Arc<Semaphore>,
    limit: Mutex<usize>,
}

impl fmt::Debug for ConnectionLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionLimit")
            .field("limit", &self.limit())
            .finish()
    }
}

impl ConnectionLimit {
    pub fn new(limit: usize) -> Self {
        let limit = limit.max(1);
        Self {
            inner: Arc::new(LimitInner {
                sem: Arc::new(Semaphore::new(limit)),
                limit: Mutex::new(limit),
            }),
        }
    }

    pub fn from_settings(settings: &SharedSettings) -> Self {
        let limit = settings_read(settings).int("net:connection-limit").max(0) as usize;
        Self::new(limit)
    }

    /// Synchronize the permit count with `net:connection-limit`.
    pub fn sync(&self, settings: &SharedSettings) {
        let limit = settings_read(settings).int("net:connection-limit").max(0) as usize;
        self.set_limit(limit);
    }

    pub fn limit(&self) -> usize {
        *self.inner.limit.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_limit(&self, desired: usize) {
        let desired = desired.max(1);
        let mut current = self.inner.limit.lock().unwrap_or_else(|e| e.into_inner());
        if desired > *current {
            self.inner.sem.add_permits(desired - *current);
            *current = desired;
        } else if desired < *current {
            let forgotten = self.inner.sem.forget_permits(*current - desired);
            *current -= forgotten;
        }
    }

    /// Acquire one connection slot, waiting until a permit is available.
    pub async fn acquire_owned(&self) -> OwnedSemaphorePermit {
        // The semaphore is never closed; `expect` can only fail on a broken
        // invariant inside this type.
        Arc::clone(&self.inner.sem)
            .acquire_owned()
            .await
            .expect("connection limit semaphore closed")
    }

    pub fn semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(&self.inner.sem)
    }
}

struct JobControl {
    id: usize,
    label: String,
    state: watch::Sender<JobState>,
    progress: ProgressHandle,
    exit_code: Mutex<Option<i32>>,
    started: Mutex<Option<std::time::Instant>>,
    elapsed: Mutex<Duration>,
    cancel: CancellationToken,
    handle: Mutex<Option<JoinHandle<()>>>,
    suspended: AtomicBool,
}

impl JobControl {
    fn state(&self) -> JobState {
        *self.state.borrow()
    }

    fn set_state(&self, state: JobState) {
        self.state.send_replace(state);
    }

    fn set_exit_code(&self, code: i32) {
        *self.exit_code.lock().unwrap_or_else(|e| e.into_inner()) = Some(code);
    }

    fn mark_started(&self) {
        *self.started.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
    }

    fn record_elapsed(&self) {
        let mut started = self.started.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = started.take() {
            *self.elapsed.lock().unwrap_or_else(|e| e.into_inner()) = at.elapsed();
        }
    }

    fn snapshot(&self) -> JobInfo {
        let state = self.state();
        let mut stats = self.progress.snapshot();
        stats.elapsed = if state.is_terminal() {
            *self.elapsed.lock().unwrap_or_else(|e| e.into_inner())
        } else {
            self.started
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .map(|at| at.elapsed())
                .unwrap_or(Duration::ZERO)
        };
        let exit_code = *self.exit_code.lock().unwrap_or_else(|e| e.into_inner());
        JobInfo {
            id: self.id,
            label: self.label.clone(),
            state,
            stats,
            exit_code,
        }
    }

    fn wait_exit_code(&self) -> i32 {
        let code = *self.exit_code.lock().unwrap_or_else(|e| e.into_inner());
        code.unwrap_or_else(|| self.state().cancelled_exit_code())
    }

    fn take_handle(&self) -> Option<JoinHandle<()>> {
        self.handle.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

fn finish_cancelled(ctrl: &JobControl) {
    let state = if ctrl.suspended.load(Ordering::Relaxed) {
        JobState::Suspended
    } else {
        JobState::Stopped
    };
    ctrl.set_exit_code(state.cancelled_exit_code());
    ctrl.set_state(state);
}

struct ManagerInner {
    settings: SharedSettings,
    rate_limiter: Mutex<RateLimiter>,
    limit: ConnectionLimit,
    cancel: Mutex<CancellationToken>,
    jobs: Mutex<BTreeMap<usize, Arc<JobControl>>>,
    next_id: AtomicUsize,
    exit_policy: Mutex<ExitPolicy>,
    /// Optional notification when the manager transitions to no active jobs
    /// (used by the CLI to fire `cmd:at-finish`).
    on_jobs_done: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// Cloneable manager for background jobs (WBS T7.1 / T7.2 / T7.5).
#[derive(Clone)]
pub struct JobManager {
    inner: Arc<ManagerInner>,
}

impl JobManager {
    pub fn new(settings: SharedSettings, rate_limiter: RateLimiter) -> Self {
        Self {
            inner: Arc::new(ManagerInner {
                limit: ConnectionLimit::from_settings(&settings),
                settings,
                rate_limiter: Mutex::new(rate_limiter),
                cancel: Mutex::new(CancellationToken::new()),
                jobs: Mutex::new(BTreeMap::new()),
                next_id: AtomicUsize::new(1),
                exit_policy: Mutex::new(ExitPolicy::default()),
                on_jobs_done: Mutex::new(None),
            }),
        }
    }

    /// Replace the shared rate limiter (builder-style alias of `new`).
    pub fn with_rate_limiter(self, rate_limiter: RateLimiter) -> Self {
        *self
            .inner
            .rate_limiter
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = rate_limiter;
        self
    }

    pub fn settings(&self) -> SharedSettings {
        Arc::clone(&self.inner.settings)
    }

    pub fn rate_limiter(&self) -> RateLimiter {
        self.inner
            .rate_limiter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The shared `net:connection-limit` handle; pass it to [`QueueManager`](crate::queue::QueueManager).
    pub fn connection_limit(&self) -> ConnectionLimit {
        self.inner.limit.clone()
    }

    /// Synchronize the connection limit with `net:connection-limit` after a `set`.
    pub fn sync_connection_limit(&self) {
        self.inner.limit.sync(&self.inner.settings);
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.inner
            .cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Replace the root cancellation token after an interactive SIGINT so
    /// subsequent commands can run; already-cancelled jobs keep their child
    /// tokens cancelled.
    pub fn reset_cancel(&self) {
        *self.inner.cancel.lock().unwrap_or_else(|e| e.into_inner()) = CancellationToken::new();
    }

    pub fn exit_policy(&self) -> ExitPolicy {
        *self
            .inner
            .exit_policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_exit_policy(&self, policy: ExitPolicy) {
        *self
            .inner
            .exit_policy
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = policy;
    }

    pub fn suspend_exit_policy(&self, arg: Option<&str>) -> Result<ExitPolicy> {
        let policy = exit_policy(arg)?;
        self.set_exit_policy(policy);
        Ok(policy)
    }

    /// Install (or clear) a callback fired once whenever the last active job
    /// finishes. Callbacks are invoked synchronously; embedders that need to
    /// run async commands should spawn a task from the callback.
    pub fn set_on_jobs_done(&self, cb: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self
            .inner
            .on_jobs_done
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = cb;
    }

    /// Submit an arbitrary command body as a background job; returns its 1-based id.
    pub fn submit(&self, label: impl Into<String>, exec: JobExec) -> usize {
        let progress_exec: JobExecWithProgress = Arc::new(move |token, _| exec(token));
        self.submit_with_progress(label, progress_exec)
    }

    /// Alias of [`Self::submit`] for CLI `&` / `( ... ) &` syntax.
    pub fn spawn_background(&self, label: impl Into<String>, exec: JobExec) -> usize {
        self.submit(label, exec)
    }

    /// Submit a job body that reports live byte progress via [`ProgressHandle`].
    pub fn submit_with_progress(
        &self,
        label: impl Into<String>,
        exec: JobExecWithProgress,
    ) -> usize {
        self.spawn_job(label.into(), exec, None, None, None)
    }

    /// Submit a transfer closure. Its [`CancellationToken`] is linked to the
    /// job's token (and the manager's root token) and the returned
    /// [`TransferStats`] are copied into the job's progress.
    pub fn submit_transfer<F, Fut>(&self, label: impl Into<String>, f: F) -> usize
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = Result<TransferStats>> + Send + 'static,
    {
        let once = Mutex::new(Some(f));
        let exec: JobExecWithProgress = Arc::new(move |token, progress| {
            let maybe = once.lock().unwrap_or_else(|e| e.into_inner()).take();
            Box::pin(async move {
                let fut = maybe
                    .ok_or_else(|| Error::Command("transfer job cannot be restarted".into()))?;
                let stats = fut(token).await?;
                progress.set(stats.bytes, stats.total);
                Ok(0)
            })
        });
        self.spawn_job(label.into(), exec, None, None, None)
    }

    /// Submit a job whose body starts after `delay`; the job stays `Queued`
    /// and holds no connection permit while waiting.
    pub fn submit_delayed(
        &self,
        delay: Duration,
        label: impl Into<String>,
        exec: JobExecWithProgress,
    ) -> usize {
        self.spawn_job(label.into(), exec, Some(delay), None, None)
    }

    /// Submit a job that executes `exec` every `interval`, pausing in `Queued`
    /// between runs. Cancelling the job stops the loop.
    pub fn submit_repeat(
        &self,
        delay: Duration,
        interval: Duration,
        label: impl Into<String>,
        exec: JobExecWithProgress,
    ) -> usize {
        self.submit_repeat_with_count(delay, interval, None, label, exec)
    }

    /// Like [`Self::submit_repeat`], with an optional execution count limit
    /// (`repeat -c <count>`). Once `count` executions complete the job enters
    /// `Done` (or `Failed` if the last execution failed) naturally.
    pub fn submit_repeat_with_count(
        &self,
        delay: Duration,
        interval: Duration,
        count: Option<usize>,
        label: impl Into<String>,
        exec: JobExecWithProgress,
    ) -> usize {
        self.spawn_job(
            label.into(),
            exec,
            (delay > Duration::ZERO).then_some(delay),
            Some(interval.max(Duration::from_millis(1))),
            count.filter(|&n| n > 0),
        )
    }

    /// Public helper for live progress updates on a previously submitted job.
    pub fn progress_handle(&self, id: usize) -> Option<ProgressHandle> {
        self.get(&id).map(|c| c.progress.clone())
    }

    /// A snapshot view of one job including its cancellation token (PLAN §2).
    pub fn job(&self, id: usize) -> Option<Job> {
        let ctrl = self.get(&id)?;
        let info = ctrl.snapshot();
        Some(Job {
            id: info.id,
            label: info.label,
            state: info.state,
            stats: info.stats,
            cancel: ctrl.cancel.clone(),
        })
    }

    pub fn jobs(&self) -> Vec<JobInfo> {
        let map = self.inner.jobs.lock().unwrap_or_else(|e| e.into_inner());
        map.values().map(|c| c.snapshot()).collect()
    }

    pub fn active_count(&self) -> usize {
        self.jobs().iter().filter(|j| j.state.is_active()).count()
    }

    /// Wait for one job (`Some(id)`) or for all active jobs (`None`), returning
    /// the last job's exit code. `Stopped` and `Suspended` jobs are excluded
    /// from the `None` wait so a killed/suspended job cannot block `wait`.
    pub async fn wait(&self, id: Option<usize>) -> Result<i32> {
        let controls: Vec<Arc<JobControl>> = {
            let map = self.inner.jobs.lock().unwrap_or_else(|e| e.into_inner());
            match id {
                Some(id) => {
                    vec![Arc::clone(map.get(&id).ok_or_else(|| {
                        Error::Path(format!("no job with id {id}"))
                    })?)]
                }
                None => {
                    let active: Vec<Arc<JobControl>> = map
                        .values()
                        .filter(|c| c.state().is_active())
                        .cloned()
                        .collect();
                    if active.is_empty() {
                        // No active jobs: report the last submitted job's code.
                        map.values().next_back().cloned().into_iter().collect()
                    } else {
                        active
                    }
                }
            }
        };
        let mut last = 0;
        for ctrl in controls {
            let mut rx = ctrl.state.subscribe();
            while !ctrl.state().is_terminal() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
            last = ctrl.wait_exit_code();
        }
        Ok(last)
    }

    /// Cancel jobs selected by `"all"` or a comma/whitespace separated id list.
    /// Cancellation is signalled first, then each task is waited for at most
    /// 3s before being force-aborted. Returns the number of jobs cancelled.
    pub async fn kill(&self, which: &str) -> usize {
        let ids = self.parse_selector(which);
        let mut handles = Vec::new();
        let mut count = 0;
        {
            let map = self.inner.jobs.lock().unwrap_or_else(|e| e.into_inner());
            for id in ids {
                if let Some(ctrl) = map.get(&id) {
                    if ctrl.state().is_active() {
                        ctrl.suspended.store(false, Ordering::Relaxed);
                        ctrl.set_exit_code(130);
                        ctrl.set_state(JobState::Stopped);
                        ctrl.cancel.cancel();
                        if let Some(h) = ctrl.take_handle() {
                            handles.push(h);
                        }
                        count += 1;
                    }
                }
            }
        }
        await_handles(handles).await;
        count
    }

    /// Mark a job as `Suspended` (^Z / `suspend` hook) and cancel its token so
    /// in-flight transfers terminate and clean up their temporary files.
    pub fn mark_suspended(&self, id: usize) -> bool {
        let ctrl = match self.get(&id) {
            Some(c) if c.state().is_active() => c,
            _ => return false,
        };
        ctrl.suspended.store(true, Ordering::Relaxed);
        ctrl.set_exit_code(JobState::Suspended.cancelled_exit_code());
        ctrl.set_state(JobState::Suspended);
        ctrl.cancel.cancel();
        true
    }

    /// Cancel every job and propagate cancellation to the root token.
    pub fn cancel_all(&self) {
        self.cancel_token().cancel();
        let map = self.inner.jobs.lock().unwrap_or_else(|e| e.into_inner());
        for ctrl in map.values() {
            if ctrl.state().is_active() {
                ctrl.suspended.store(false, Ordering::Relaxed);
                ctrl.set_exit_code(130);
                ctrl.set_state(JobState::Stopped);
            }
            ctrl.cancel.cancel();
        }
    }

    /// Apply the configured [`ExitPolicy`] on process exit.
    pub async fn shutdown(&self) {
        let policy = self.exit_policy();
        self.shutdown_with(policy).await;
    }

    pub async fn shutdown_with(&self, policy: ExitPolicy) {
        match policy {
            ExitPolicy::Wait => {
                let _ = self.wait(None).await;
            }
            ExitPolicy::Background => {}
            ExitPolicy::Kill => {
                self.cancel_all();
                let handles = self.take_all_handles();
                await_handles(handles).await;
            }
        }
    }

    // -----------------------------------------------------------------------
    // Internals
    // -----------------------------------------------------------------------

    fn get(&self, id: &usize) -> Option<Arc<JobControl>> {
        self.inner
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    fn parse_selector(&self, which: &str) -> Vec<usize> {
        let which = which.trim();
        if which.eq_ignore_ascii_case("all") || which == "*" {
            return self
                .inner
                .jobs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .keys()
                .copied()
                .collect();
        }
        which
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter_map(|part| part.parse::<usize>().ok())
            .collect()
    }

    fn take_all_handles(&self) -> Vec<JoinHandle<()>> {
        let map = self.inner.jobs.lock().unwrap_or_else(|e| e.into_inner());
        map.values().filter_map(|c| c.take_handle()).collect()
    }

    fn spawn_job(
        &self,
        label: String,
        exec: JobExecWithProgress,
        delay: Option<Duration>,
        repeat: Option<Duration>,
        repeat_count: Option<usize>,
    ) -> usize {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let ctrl = Arc::new(JobControl {
            id,
            label,
            state: watch::channel(JobState::Queued).0,
            progress: ProgressHandle::new(),
            exit_code: Mutex::new(None),
            started: Mutex::new(None),
            elapsed: Mutex::new(Duration::ZERO),
            cancel: self.cancel_token().child_token(),
            handle: Mutex::new(None),
            suspended: AtomicBool::new(false),
        });
        self.inner
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, Arc::clone(&ctrl));

        let mgr = self.clone();
        let task_ctrl = Arc::clone(&ctrl);
        let handle = tokio::spawn(async move {
            mgr.run_job(task_ctrl, exec, delay, repeat, repeat_count)
                .await;
        });
        *ctrl.handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        id
    }

    async fn run_job(
        &self,
        ctrl: Arc<JobControl>,
        exec: JobExecWithProgress,
        delay: Option<Duration>,
        repeat: Option<Duration>,
        repeat_count: Option<usize>,
    ) {
        self.run_job_inner(ctrl, exec, delay, repeat, repeat_count)
            .await;
        if self.active_count() == 0 {
            let cb = self
                .inner
                .on_jobs_done
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(cb) = cb {
                cb();
            }
        }
    }

    async fn run_job_inner(
        &self,
        ctrl: Arc<JobControl>,
        exec: JobExecWithProgress,
        delay: Option<Duration>,
        repeat: Option<Duration>,
        repeat_count: Option<usize>,
    ) {
        let token = ctrl.cancel.clone();
        let mut runs = 0usize;
        if let Some(delay) = delay {
            if !sleep_or_cancel(delay, &token).await {
                finish_cancelled(&ctrl);
                return;
            }
        }
        loop {
            // Waiting for a connection slot keeps the job in `Queued`.
            let permit = tokio::select! {
                biased;
                _ = token.cancelled() => None,
                permit = self.inner.limit.acquire_owned() => Some(permit),
            };
            let Some(permit) = permit else {
                finish_cancelled(&ctrl);
                return;
            };
            if ctrl.suspended.load(Ordering::Relaxed) {
                finish_cancelled(&ctrl);
                return;
            }
            ctrl.set_state(JobState::Running);
            ctrl.mark_started();
            let outcome = exec(token.clone(), ctrl.progress.clone()).await;
            drop(permit);
            ctrl.record_elapsed();
            if token.is_cancelled() {
                finish_cancelled(&ctrl);
                return;
            }
            let code = match &outcome {
                Ok(code) => *code,
                Err(e) => e.code(),
            };
            ctrl.set_exit_code(code);
            runs += 1;
            if repeat_count.is_some_and(|limit| runs >= limit) {
                let state = if code == 0 {
                    JobState::Done
                } else {
                    JobState::Failed
                };
                ctrl.set_state(state);
                return;
            }
            if let Some(interval) = repeat {
                ctrl.set_state(JobState::Queued);
                if !sleep_or_cancel(interval, &token).await {
                    finish_cancelled(&ctrl);
                    return;
                }
                continue;
            }
            let state = if code == 0 {
                JobState::Done
            } else {
                JobState::Failed
            };
            ctrl.set_state(state);
            return;
        }
    }
}

async fn await_handles(mut handles: Vec<JoinHandle<()>>) {
    if handles.is_empty() {
        return;
    }
    let wait = async {
        for h in &mut handles {
            let _ = h.await;
        }
    };
    if tokio::time::timeout(ABORT_TIMEOUT, wait).await.is_err() {
        for h in &handles {
            h.abort();
        }
        for h in &mut handles {
            let _ = h.await;
        }
    }
}

/// Encode a `JobExec` closure concisely (helper for CLI / embedders).
pub fn job_exec<F, Fut>(f: F) -> JobExec
where
    F: Fn(CancellationToken) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<i32>> + Send + 'static,
{
    Arc::new(move |token| Box::pin(f(token)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use moftp_core::settings::Settings;

    fn settings() -> SharedSettings {
        Arc::new(std::sync::RwLock::new(Settings::default()))
    }

    #[test]
    fn job_info_display_format() {
        let info = JobInfo {
            id: 1,
            label: "get big.bin".into(),
            state: JobState::Running,
            stats: TransferStats {
                bytes: 512,
                total: Some(1024),
                elapsed: Duration::from_secs(2),
            },
            exit_code: None,
        };
        let line = info.to_string();
        assert!(line.starts_with("[1] Running get big.bin  512/1024 ("));
        assert!(line.contains("256B/s, ETA 00:00:02"));
    }

    #[test]
    fn exit_policy_parsing() {
        assert_eq!(exit_policy(None).unwrap(), ExitPolicy::Wait);
        assert_eq!(exit_policy(Some("bg")).unwrap(), ExitPolicy::Background);
        assert_eq!(exit_policy(Some("KILL")).unwrap(), ExitPolicy::Kill);
        assert_eq!(exit_policy(Some("top")).unwrap(), ExitPolicy::Wait);
        assert!(exit_policy(Some("bogus")).is_err());
    }

    #[tokio::test]
    async fn connection_limit_hot_adjustment() {
        let s = settings();
        let limit = ConnectionLimit::from_settings(&s);
        assert_eq!(limit.limit(), 6);
        let p1 = limit.acquire_owned().await;
        let p2 = limit.acquire_owned().await;
        drop((p1, p2));
        limit.set_limit(2);
        assert_eq!(limit.limit(), 2);
        let a = limit.acquire_owned().await;
        let b = limit.acquire_owned().await;
        assert!(limit.inner.sem.try_acquire().is_err());
        drop(a);
        assert!(limit.inner.sem.try_acquire().is_ok());
        drop(b);
        limit.set_limit(5);
        assert_eq!(limit.limit(), 5);
    }
}
