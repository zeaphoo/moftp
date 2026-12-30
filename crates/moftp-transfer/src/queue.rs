//! Per-site serial command queues (WBS T7.3; SPEC §6.2, §6.3).
//!
//! Each `ConnectionUrl::key()` owns an ordered list of captured commands and a
//! single worker. Workers submit their current item to the shared
//! [`JobManager`], so queued commands appear in `jobs`, can be killed with
//! `kill all`, and are gated by the shared `net:connection-limit` semaphore.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use moftp_core::rate::RateLimiter;
use moftp_core::settings::SharedSettings;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::jobs::{JobExec, JobExecWithProgress, JobManager};

const ABORT_TIMEOUT: Duration = Duration::from_secs(3);

/// Snapshot of one pending queue item (indices are 1-based, as in lftp).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueItemInfo {
    pub index: usize,
    pub label: String,
}

struct QueueItem {
    label: String,
    exec: JobExecWithProgress,
}

struct SiteQueue {
    key: String,
    items: Mutex<Vec<QueueItem>>,
    started: AtomicBool,
    wake: Notify,
}

impl SiteQueue {
    fn new(key: String, started: bool) -> Self {
        Self {
            key,
            items: Mutex::new(Vec::new()),
            started: AtomicBool::new(started),
            wake: Notify::new(),
        }
    }

    fn wake(&self) {
        self.wake.notify_waiters();
    }
}

struct QueueInner {
    settings: SharedSettings,
    jobs: JobManager,
    sites: Mutex<HashMap<String, Arc<SiteQueue>>>,
    workers: Mutex<HashMap<String, JoinHandle<()>>>,
    running: Mutex<HashMap<String, (usize, String)>>,
    shutdown: AtomicBool,
    cancel: CancellationToken,
    /// Optional notification when all started queues become idle (`cmd:at-queue-finish`).
    on_queue_finish: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// Cloneable per-site FIFO queue manager.
#[derive(Clone)]
pub struct QueueManager {
    inner: Arc<QueueInner>,
}

impl QueueManager {
    /// Create a queue manager sharing `jobs` (and therefore its connection
    /// limit, rate limiter and cancellation root).
    pub fn new(settings: SharedSettings, jobs: JobManager) -> Self {
        Self {
            inner: Arc::new(QueueInner {
                settings,
                jobs,
                sites: Mutex::new(HashMap::new()),
                workers: Mutex::new(HashMap::new()),
                running: Mutex::new(HashMap::new()),
                shutdown: AtomicBool::new(false),
                cancel: CancellationToken::new(),
                on_queue_finish: Mutex::new(None),
            }),
        }
    }

    /// Construct with an independent internal [`JobManager`].
    pub fn standalone(settings: SharedSettings, rate_limiter: RateLimiter) -> Self {
        let jobs = JobManager::new(Arc::clone(&settings), rate_limiter);
        Self::new(settings, jobs)
    }

    pub fn settings(&self) -> SharedSettings {
        Arc::clone(&self.inner.settings)
    }

    pub fn jobs(&self) -> JobManager {
        self.inner.jobs.clone()
    }

    /// Append a command to `site_key`'s queue, or insert it before 1-based
    /// `insert_before`. The label and execution body are captured at submit
    /// time and are unaffected by later `cd` / `lcd` changes.
    pub fn enqueue(
        &self,
        site_key: impl Into<String>,
        label: impl Into<String>,
        exec: JobExec,
        insert_before: Option<usize>,
    ) -> usize {
        let progress_exec: JobExecWithProgress = Arc::new(move |token, _| exec(token));
        self.enqueue_with_progress(site_key, label, progress_exec, insert_before)
    }

    pub fn enqueue_with_progress(
        &self,
        site_key: impl Into<String>,
        label: impl Into<String>,
        exec: JobExecWithProgress,
        insert_before: Option<usize>,
    ) -> usize {
        let site = self.ensure_site(&site_key.into(), true);
        let mut items = site.items.lock().unwrap_or_else(|e| e.into_inner());
        let pos = match insert_before {
            // lftp `-n num` is 1-based; 0 is treated as "front".
            Some(n) => n.saturating_sub(1).min(items.len()),
            None => items.len(),
        };
        items.insert(
            pos,
            QueueItem {
                label: label.into(),
                exec,
            },
        );
        let index = pos + 1;
        drop(items);
        site.wake();
        index
    }

    /// Delete items matching `selector`: `""` deletes the last item, `"all"` /
    /// `"*"` deletes everything, a positive integer is a 1-based index, and
    /// any other string is a glob matched against the captured label.
    /// Returns the number of removed items.
    pub fn delete(&self, site_key: &str, selector: &str) -> usize {
        let Some(site) = self.site(site_key) else {
            return 0;
        };
        let mut items = site.items.lock().unwrap_or_else(|e| e.into_inner());
        let indices = self.match_selector(&items, selector);
        let before = items.len();
        for idx in indices.into_iter().rev() {
            items.remove(idx);
        }
        before - items.len()
    }

    /// Move items matching `selector` before 1-based `dest`, or to the end if
    /// `dest` is `None`. The relative order of moved items is preserved.
    pub fn move_item(&self, site_key: &str, selector: &str, dest: Option<usize>) -> usize {
        let Some(site) = self.site(site_key) else {
            return 0;
        };
        let mut items = site.items.lock().unwrap_or_else(|e| e.into_inner());
        let indices = self.match_selector(&items, selector);
        if indices.is_empty() {
            return 0;
        }
        let mut moved = Vec::with_capacity(indices.len());
        for idx in indices.iter().rev() {
            moved.push(items.remove(*idx));
        }
        moved.reverse();
        let target = dest.unwrap_or(items.len() + 1).saturating_sub(1);
        let skipped = indices.iter().filter(|&&i| i < target).count();
        let insert_at = target.saturating_sub(skipped).min(items.len());
        let count = moved.len();
        items.splice(insert_at..insert_at, moved);
        count
    }

    /// Stop taking new items for `site_key`; an already running item continues.
    pub fn stop(&self, site_key: &str) {
        let site = self.ensure_site(site_key, false);
        site.started.store(false, Ordering::SeqCst);
        site.wake();
    }

    /// Resume taking items for `site_key`.
    pub fn start(&self, site_key: &str) {
        let site = self.ensure_site(site_key, true);
        site.started.store(true, Ordering::SeqCst);
        site.wake();
    }

    /// Stop all site queues (workers stay alive and can be restarted).
    pub fn stop_all(&self) {
        let sites = self.inner.sites.lock().unwrap_or_else(|e| e.into_inner());
        for site in sites.values() {
            site.started.store(false, Ordering::SeqCst);
            site.wake();
        }
    }

    /// Start all site queues, including ones explicitly stopped (`queue stop`)
    /// or created by `queue` status. Used on non-kill exit (B4.2).
    pub fn start_all(&self) {
        let sites = self.inner.sites.lock().unwrap_or_else(|e| e.into_inner());
        for site in sites.values() {
            site.started.store(true, Ordering::SeqCst);
            site.wake();
        }
    }

    /// Install (or clear) a callback fired once whenever all started queues
    /// drain. Invoked synchronously from the worker; callers needing async
    /// work should spawn a task.
    pub fn set_on_queue_finish(&self, cb: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self
            .inner
            .on_queue_finish
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = cb;
    }

    /// Cancel workers and all queued work immediately (used by `exit kill`).
    pub fn cancel_all(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        self.inner.cancel.cancel();
        let sites = self.inner.sites.lock().unwrap_or_else(|e| e.into_inner());
        for site in sites.values() {
            site.wake();
        }
    }

    /// Format queue status (SPEC §4.2). Creates an empty stopped queue if
    /// `site_key` has no queue yet.
    pub fn status(&self, site_key: &str) -> String {
        let site = self.ensure_site(site_key, false);
        let items = site.items.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = format!("queue for {}: {} items", site.key, items.len());
        for (i, item) in items.iter().enumerate() {
            out.push_str(&format!("\n[{}] {}", i + 1, item.label));
        }
        out
    }

    /// Snapshot of pending items (1-based indices).
    pub fn items(&self, site_key: &str) -> Vec<QueueItemInfo> {
        let Some(site) = self.site(site_key) else {
            return Vec::new();
        };
        let items = site.items.lock().unwrap_or_else(|e| e.into_inner());
        items
            .iter()
            .enumerate()
            .map(|(i, item)| QueueItemInfo {
                index: i + 1,
                label: item.label.clone(),
            })
            .collect()
    }

    /// True when a started queue still has pending items or an item running.
    /// Stopped queues are ignored so `wait` cannot block on intentionally
    /// paused work.
    pub fn has_pending(&self) -> bool {
        has_pending_inner(&self.inner)
    }

    /// Wait until all started queues are drained, up to `timeout`.
    /// Returns `true` if drained, `false` on timeout or shutdown.
    pub async fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while self.has_pending() {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::select! {
                biased;
                _ = self.inner.cancel.cancelled() => return false,
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
        true
    }

    /// Job id and label of the item currently executing for `site_key`, if any.
    pub fn running(&self, site_key: &str) -> Option<(usize, String)> {
        self.inner
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(site_key)
            .cloned()
    }

    /// Stop all queue workers and then apply the job manager's exit policy.
    pub async fn shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        self.inner.cancel.cancel();
        {
            let sites = self.inner.sites.lock().unwrap_or_else(|e| e.into_inner());
            for site in sites.values() {
                site.wake();
            }
        }
        let mut handles: Vec<_> = self
            .inner
            .workers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, h)| h)
            .collect();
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
        self.inner.jobs.shutdown().await;
    }

    // -----------------------------------------------------------------------
    // Internals
    // -----------------------------------------------------------------------

    fn site(&self, key: &str) -> Option<Arc<SiteQueue>> {
        self.inner
            .sites
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
    }

    fn ensure_site(&self, key: &str, started: bool) -> Arc<SiteQueue> {
        let mut sites = self.inner.sites.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(site) = sites.get(key) {
            return Arc::clone(site);
        }
        let site = Arc::new(SiteQueue::new(key.to_string(), started));
        sites.insert(key.to_string(), Arc::clone(&site));
        drop(sites);

        let mut workers = self.inner.workers.lock().unwrap_or_else(|e| e.into_inner());
        if !workers.contains_key(key) {
            let inner = Arc::clone(&self.inner);
            let site_clone = Arc::clone(&site);
            let handle = tokio::spawn(async move {
                run_worker(inner, site_clone).await;
            });
            workers.insert(key.to_string(), handle);
        }
        site
    }

    fn match_selector(&self, items: &[QueueItem], selector: &str) -> Vec<usize> {
        let selector = selector.trim();
        if selector.is_empty() {
            return if items.is_empty() {
                Vec::new()
            } else {
                vec![items.len() - 1]
            };
        }
        if selector.eq_ignore_ascii_case("all") || selector == "*" {
            return (0..items.len()).collect();
        }
        if let Ok(idx) = selector.parse::<usize>() {
            return if idx >= 1 && idx <= items.len() {
                vec![idx - 1]
            } else {
                Vec::new()
            };
        }
        match globset::Glob::new(selector) {
            Ok(glob) => {
                let matcher = glob.compile_matcher();
                items
                    .iter()
                    .enumerate()
                    .filter_map(|(i, item)| {
                        if matcher.is_match(&item.label) {
                            Some(i)
                        } else {
                            None
                        }
                    })
                    .collect()
            }
            Err(_) => Vec::new(),
        }
    }
}

fn has_pending_inner(inner: &QueueInner) -> bool {
    if !inner
        .running
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty()
    {
        return true;
    }
    let sites = inner.sites.lock().unwrap_or_else(|e| e.into_inner());
    sites.values().any(|site| {
        site.started.load(Ordering::SeqCst)
            && !site
                .items
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
    })
}

async fn run_worker(inner: Arc<QueueInner>, site: Arc<SiteQueue>) {
    let cancel = inner.cancel.child_token();
    loop {
        let notified = site.wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let next = {
            let mut items = site.items.lock().unwrap_or_else(|e| e.into_inner());
            if inner.shutdown.load(Ordering::SeqCst)
                || cancel.is_cancelled()
                || !site.started.load(Ordering::SeqCst)
                || items.is_empty()
            {
                None
            } else {
                Some(items.remove(0))
            }
        };
        let Some(item) = next else {
            if inner.shutdown.load(Ordering::SeqCst) || cancel.is_cancelled() {
                return;
            }
            notified.await;
            continue;
        };

        // Submission goes through JobManager so the item shares the connection
        // limit, rate limiter and `kill` semantics; the worker itself holds no
        // permit, avoiding a self-deadlock when net:connection-limit == 1.
        let id = inner
            .jobs
            .submit_with_progress(item.label.clone(), item.exec);
        inner
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(site.key.clone(), (id, item.label.clone()));
        let _ = inner.jobs.wait(Some(id)).await;
        inner
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&site.key);
        if !has_pending_inner(&inner) {
            let cb = inner
                .on_queue_finish
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(cb) = cb {
                cb();
            }
        }
    }
}
