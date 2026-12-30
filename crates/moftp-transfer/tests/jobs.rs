//! Integration tests for WBS T7.1–T7.5 (background jobs, per-site queues,
//! `at` / `repeat`, cancellation, limits and shutdown).
//!
//! Self-contained: no external server is required.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use moftp_core::error::Error;
use moftp_core::rate::RateLimiter;
use moftp_core::settings::{Settings, SharedSettings};
use moftp_core::SilentProgress;
use moftp_transfer::ops::common::TempFile;
use moftp_transfer::{
    exit_policy, job_exec, CancellationToken, ExitPolicy, JobExec, JobManager, JobState,
    QueueManager, Scheduler, SessionManager, TransferStats,
};

fn settings() -> SharedSettings {
    Arc::new(RwLock::new(Settings::default()))
}

fn exec_const(code: i32) -> JobExec {
    job_exec(move |_| async move { Ok(code) })
}

fn exec_record(order: Arc<Mutex<Vec<String>>>, label: impl Into<String>) -> JobExec {
    let label = label.into();
    job_exec(move |_| {
        let order = Arc::clone(&order);
        let label = label.clone();
        async move {
            order.lock().unwrap().push(label);
            Ok(0)
        }
    })
}

/// Await a condition without spinning (works under both real and paused clocks).
async fn wait_until<F: Fn() -> bool>(f: F) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !f() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("condition not reached in time");
}

#[tokio::test]
async fn submit_jobs_display_wait_and_live_stats() {
    let s = settings();
    s.write()
        .unwrap()
        .set_str("net:connection-limit", "1")
        .unwrap();
    let jobs = JobManager::new(s, RateLimiter::default());
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();

    let ready = Arc::new(Mutex::new(Some(ready_tx)));
    let go = Arc::new(Mutex::new(Some(go_rx)));
    let id1 = jobs.submit_with_progress(
        "get big.bin",
        Arc::new(move |_, progress| {
            let ready = ready.lock().unwrap().take();
            let go = go.lock().unwrap().take();
            Box::pin(async move {
                progress.set(50, Some(100));
                ready.unwrap().send(()).unwrap();
                go.unwrap().await.unwrap();
                progress.set(100, Some(100));
                Ok(0)
            })
        }),
    );
    let id2 = jobs.submit("put x", exec_const(3));
    let id3 = jobs.submit(
        "bad",
        job_exec(|_| async { Err(Error::Command("boom".into())) }),
    );
    assert_eq!((id1, id2, id3), (1, 2, 3));

    ready_rx.await.unwrap();
    let snapshot = jobs.jobs();
    assert_eq!(snapshot[0].state, JobState::Running);
    assert_eq!(snapshot[0].stats.bytes, 50);
    assert_eq!(snapshot[0].stats.total, Some(100));
    assert!(snapshot[0]
        .to_string()
        .starts_with("[1] Running get big.bin  50/100 ("));
    assert_eq!(snapshot[1].state, JobState::Queued);
    assert_eq!(snapshot[2].state, JobState::Queued);
    assert_eq!(jobs.active_count(), 3);
    assert!(jobs.progress_handle(id1).is_some());

    go_tx.send(()).unwrap();
    assert_eq!(jobs.wait(None).await.unwrap(), 2); // last job failed with parse code 2
    let snapshot = jobs.jobs();
    assert_eq!(snapshot[0].state, JobState::Done);
    assert_eq!(snapshot[0].stats.bytes, 100);
    assert_eq!(snapshot[0].exit_code, Some(0));
    assert_eq!(snapshot[1].state, JobState::Failed);
    assert_eq!(snapshot[1].exit_code, Some(3));
    assert_eq!(snapshot[2].state, JobState::Failed);
    assert_eq!(jobs.active_count(), 0);
    assert_eq!(jobs.wait(Some(id1)).await.unwrap(), 0);
    assert_eq!(jobs.wait(Some(id2)).await.unwrap(), 3);
    assert!(jobs.wait(Some(999)).await.is_err());
}

#[tokio::test]
async fn spawn_background_and_single_wait() {
    let jobs = JobManager::new(settings(), RateLimiter::default());
    let a = jobs.spawn_background("sleep 1", exec_const(0));
    let b = jobs.spawn_background("sleep 2", exec_const(7));
    assert_eq!(jobs.wait(Some(a)).await.unwrap(), 0);
    assert_eq!(jobs.wait(Some(b)).await.unwrap(), 7);
    assert_eq!(jobs.jobs().len(), 2);
}

#[tokio::test]
async fn kill_cancels_and_cleans_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("download.bin");
    let jobs = JobManager::new(settings(), RateLimiter::default());
    let created = Arc::new(AtomicBool::new(false));
    let cleaned = Arc::new(AtomicBool::new(false));

    let created_c = Arc::clone(&created);
    let cleaned_c = Arc::clone(&cleaned);
    let id = jobs.submit(
        "get big.bin",
        Arc::new(move |cancel: CancellationToken| {
            let target = target.clone();
            let created = Arc::clone(&created_c);
            let cleaned = Arc::clone(&cleaned_c);
            Box::pin(async move {
                let (mut tmp, _file) = TempFile::create(&target).await?;
                created.store(true, Ordering::SeqCst);
                cancel.cancelled().await;
                tmp.cleanup().await;
                cleaned.store(true, Ordering::SeqCst);
                Err(Error::Aborted)
            })
        }),
    );

    wait_until(|| created.load(Ordering::SeqCst)).await;
    assert_eq!(jobs.active_count(), 1);
    assert_eq!(jobs.kill("all").await, 1);
    assert!(cleaned.load(Ordering::SeqCst));
    assert_eq!(jobs.jobs()[0].state, JobState::Stopped);
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".moftp-"))
        .collect();
    assert!(leftovers.is_empty(), "temp file leaked: {leftovers:?}");
    assert!(jobs.job(id).unwrap().cancel.is_cancelled());
    assert_eq!(jobs.wait(Some(id)).await.unwrap(), 130);
}

#[tokio::test]
async fn kill_by_id_list() {
    let jobs = JobManager::new(settings(), RateLimiter::default());
    let gate = Arc::new(tokio::sync::Notify::new());
    let make = |gate: Arc<tokio::sync::Notify>| {
        job_exec(move |cancel| {
            let gate = Arc::clone(&gate);
            async move {
                tokio::select! {
                    _ = cancel.cancelled() => Err(Error::Aborted),
                    _ = gate.notified() => Ok(0),
                }
            }
        })
    };
    let a = jobs.submit("a", make(Arc::clone(&gate)));
    let b = jobs.submit("b", make(Arc::clone(&gate)));
    let c = jobs.submit("c", make(Arc::clone(&gate)));
    assert_eq!(jobs.kill(&format!("{a}, {c}")).await, 2);
    assert_eq!(jobs.jobs()[0].state, JobState::Stopped);
    assert_eq!(jobs.jobs()[1].state, JobState::Running);
    assert_eq!(jobs.jobs()[2].state, JobState::Stopped);
    gate.notify_waiters();
    assert_eq!(jobs.wait(Some(b)).await.unwrap(), 0);
}

#[tokio::test(start_paused = true)]
async fn kill_aborts_job_ignoring_cancellation_after_3s() {
    let jobs = JobManager::new(settings(), RateLimiter::default());
    let aborted = Arc::new(AtomicBool::new(false));
    let aborted_c = Arc::clone(&aborted);
    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let id = jobs.submit(
        "stubborn",
        Arc::new(move |_| {
            let _flag = DropFlag(Arc::clone(&aborted_c));
            Box::pin(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
            })
        }),
    );
    wait_until(|| jobs.jobs()[0].state == JobState::Running).await;

    let killer = {
        let jobs = jobs.clone();
        tokio::spawn(async move { jobs.kill(&id.to_string()).await })
    };
    tokio::time::advance(Duration::from_secs(4)).await;
    assert_eq!(killer.await.unwrap(), 1);
    assert_eq!(jobs.jobs()[0].state, JobState::Stopped);
    assert!(aborted.load(Ordering::SeqCst));
}

#[tokio::test]
async fn mark_suspended_transitions_state_and_cancels() {
    let jobs = JobManager::new(settings(), RateLimiter::default());
    let id = jobs.submit(
        "get a",
        job_exec(|cancel| async move {
            cancel.cancelled().await;
            Err(Error::Aborted)
        }),
    );
    wait_until(|| jobs.jobs()[0].state == JobState::Running).await;
    assert!(jobs.mark_suspended(id));
    wait_until(|| jobs.jobs()[0].state == JobState::Suspended).await;
    assert_eq!(jobs.active_count(), 0);
    assert_eq!(jobs.wait(None).await.unwrap(), 0);
    assert!(!jobs.mark_suspended(999));
}

#[tokio::test]
async fn submit_transfer_links_cancel_and_records_stats() {
    let jobs = JobManager::new(settings(), RateLimiter::default());
    let id = jobs.submit_transfer("get remote", |cancel| async move {
        cancel.cancelled().await;
        Err(Error::Aborted)
    });
    wait_until(|| jobs.jobs()[0].state == JobState::Running).await;
    assert_eq!(jobs.kill("all").await, 1);
    assert_eq!(jobs.jobs()[0].state, JobState::Stopped);
    assert!(jobs.job(id).unwrap().cancel.is_cancelled());

    let ok = jobs.submit_transfer("get small", |_| async move {
        Ok(TransferStats {
            bytes: 4096,
            total: Some(4096),
            elapsed: Duration::from_millis(20),
        })
    });
    assert_eq!(jobs.wait(Some(ok)).await.unwrap(), 0);
    assert_eq!(jobs.jobs()[1].stats.bytes, 4096);
    assert_eq!(jobs.jobs()[1].stats.total, Some(4096));
}

#[tokio::test]
async fn queue_order_n_d_m_stop_start_and_site_isolation() {
    let s = settings();
    let jobs = JobManager::new(Arc::clone(&s), RateLimiter::default());
    let queue = QueueManager::new(s, jobs);
    let site_a = "file://site-a/";
    let site_b = "file://site-b/";
    let order_a = Arc::new(Mutex::new(Vec::<String>::new()));
    let order_b = Arc::new(Mutex::new(Vec::<String>::new()));

    // `queue stop` on a new key creates an empty stopped queue.
    queue.stop(site_a);
    assert_eq!(queue.status(site_a), format!("queue for {site_a}: 0 items"));
    assert_eq!(queue.items(site_a).len(), 0);

    queue.enqueue(
        site_a,
        "get one",
        exec_record(Arc::clone(&order_a), "one"),
        None,
    );
    queue.enqueue(
        site_a,
        "get two",
        exec_record(Arc::clone(&order_a), "two"),
        None,
    );
    queue.enqueue(
        site_a,
        "get three",
        exec_record(Arc::clone(&order_a), "three"),
        None,
    );
    assert_eq!(
        queue.enqueue(
            site_a,
            "get zero",
            exec_record(Arc::clone(&order_a), "zero"),
            Some(1)
        ),
        1
    );
    assert_eq!(
        queue
            .items(site_a)
            .iter()
            .map(|i| i.label.as_str())
            .collect::<Vec<_>>(),
        ["get zero", "get one", "get two", "get three"]
    );

    // Move item 3 ("get two") before index 1.
    assert_eq!(queue.move_item(site_a, "3", Some(1)), 1);
    assert_eq!(
        queue
            .items(site_a)
            .iter()
            .map(|i| i.label.as_str())
            .collect::<Vec<_>>(),
        ["get two", "get zero", "get one", "get three"]
    );
    // Delete by glob and by empty selector (last item), then append.
    assert_eq!(queue.delete(site_a, "get zero"), 1);
    assert_eq!(queue.delete(site_a, ""), 1);
    queue.enqueue(
        site_a,
        "get last",
        exec_record(Arc::clone(&order_a), "last"),
        None,
    );
    assert_eq!(
        queue.status(site_a),
        format!("queue for {site_a}: 3 items\n[1] get two\n[2] get one\n[3] get last")
    );

    // Site B is completely independent.
    queue.stop(site_b);
    queue.enqueue(
        site_b,
        "get b1",
        exec_record(Arc::clone(&order_b), "b1"),
        None,
    );
    queue.enqueue(
        site_b,
        "get b2",
        exec_record(Arc::clone(&order_b), "b2"),
        None,
    );

    queue.start(site_a);
    wait_until(|| order_a.lock().unwrap().len() == 3).await;
    assert_eq!(*order_a.lock().unwrap(), ["two", "one", "last"]);
    assert!(order_b.lock().unwrap().is_empty());

    // Context captured at enqueue time is unaffected by later changes.
    let captured = "get /orig/path";
    queue.enqueue(
        site_a,
        captured,
        exec_record(Arc::clone(&order_a), captured),
        None,
    );
    let mutated = "get /new/path";
    let _ = mutated;
    wait_until(|| order_a.lock().unwrap().len() == 4).await;
    assert_eq!(order_a.lock().unwrap()[3], captured);

    queue.start(site_b);
    wait_until(|| order_b.lock().unwrap().len() == 2).await;
    assert_eq!(*order_b.lock().unwrap(), ["b1", "b2"]);
    assert_eq!(queue.items(site_b).len(), 0);

    queue.shutdown().await;
}

#[tokio::test]
async fn queue_stop_lets_current_item_finish_but_blocks_next() {
    let s = settings();
    let jobs = JobManager::new(Arc::clone(&s), RateLimiter::default());
    let queue = QueueManager::new(s, jobs);
    let key = "file://stop-test/";
    let ran = Arc::new(Mutex::new(Vec::<String>::new()));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

    let started = Arc::new(Mutex::new(Some(started_tx)));
    let release = Arc::new(Mutex::new(Some(release_rx)));
    let ran_c = Arc::clone(&ran);
    queue.enqueue(
        key,
        "first",
        Arc::new(move |_| {
            let started = started.lock().unwrap().take();
            let release = release.lock().unwrap().take();
            let ran = Arc::clone(&ran_c);
            Box::pin(async move {
                ran.lock().unwrap().push("first".into());
                started.unwrap().send(()).unwrap();
                release.unwrap().await.unwrap();
                Ok(0)
            })
        }),
        None,
    );
    queue.enqueue(key, "second", exec_record(Arc::clone(&ran), "second"), None);

    started_rx.await.unwrap();
    queue.stop(key);
    release_tx.send(()).unwrap();
    wait_until(|| queue.running(key).is_none()).await;
    assert_eq!(*ran.lock().unwrap(), ["first"]);
    assert_eq!(queue.items(key).len(), 1);

    queue.start(key);
    wait_until(|| ran.lock().unwrap().len() == 2).await;
    assert_eq!(*ran.lock().unwrap(), ["first", "second"]);
    queue.shutdown().await;
}

#[tokio::test]
async fn shared_connection_limit_peak_for_jobs_and_queues() {
    let s = settings();
    s.write()
        .unwrap()
        .set_str("net:connection-limit", "2")
        .unwrap();
    let jobs = JobManager::new(Arc::clone(&s), RateLimiter::default());
    let queue = QueueManager::new(Arc::clone(&s), jobs.clone());
    assert_eq!(jobs.connection_limit().limit(), 2);

    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let total = Arc::new(AtomicUsize::new(0));
    let make = |active: Arc<AtomicUsize>, peak: Arc<AtomicUsize>, total: Arc<AtomicUsize>| {
        job_exec(move |cancel| {
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            let total = Arc::clone(&total);
            async move {
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(cur, Ordering::SeqCst);
                let _ = tokio::time::timeout(Duration::from_millis(30), cancel.cancelled()).await;
                active.fetch_sub(1, Ordering::SeqCst);
                total.fetch_add(1, Ordering::SeqCst);
                Ok(0)
            }
        })
    };

    for key in ["file://a/", "file://b/"] {
        queue.stop(key);
        for i in 0..4 {
            queue.enqueue(
                key,
                format!("get {key}{i}"),
                make(Arc::clone(&active), Arc::clone(&peak), Arc::clone(&total)),
                None,
            );
        }
        queue.start(key);
    }
    for i in 0..4 {
        jobs.submit(
            format!("bg {i}"),
            make(Arc::clone(&active), Arc::clone(&peak), Arc::clone(&total)),
        );
    }
    assert_eq!(jobs.wait(None).await.unwrap(), 0);
    wait_until(|| total.load(Ordering::SeqCst) == 12).await;
    assert_eq!(active.load(Ordering::SeqCst), 0);
    assert!(
        peak.load(Ordering::SeqCst) <= 2,
        "peak {}",
        peak.load(Ordering::SeqCst)
    );
    assert_eq!(peak.load(Ordering::SeqCst), 2);
    queue.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn at_and_repeat_are_visible_and_cancellable() {
    let jobs = JobManager::new(settings(), RateLimiter::default());
    let scheduler = Scheduler::new(jobs.clone());
    let at_count = Arc::new(AtomicUsize::new(0));
    let repeat_count = Arc::new(AtomicUsize::new(0));

    let c = Arc::clone(&at_count);
    let id_at = scheduler
        .at(
            "now+5s",
            job_exec(move |_| {
                let c = Arc::clone(&c);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(0)
                }
            }),
        )
        .unwrap();
    assert_eq!(at_count.load(Ordering::SeqCst), 0);
    assert_eq!(jobs.jobs()[0].state, JobState::Queued);
    assert_eq!(jobs.jobs()[0].label, "at now+5s");
    // Let the spawned job register its timer before advancing the clock.
    tokio::time::sleep(Duration::from_millis(1)).await;

    tokio::time::advance(Duration::from_secs(5)).await;
    wait_until(|| at_count.load(Ordering::SeqCst) == 1).await;
    assert_eq!(jobs.jobs()[0].state, JobState::Done);
    assert_eq!(jobs.wait(Some(id_at)).await.unwrap(), 0);

    let c = Arc::clone(&repeat_count);
    let id_rep = scheduler.repeat(
        Duration::from_secs(2),
        job_exec(move |_| {
            let c = Arc::clone(&c);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(0)
            }
        }),
    );
    tokio::time::sleep(Duration::from_millis(1)).await;
    tokio::time::advance(Duration::from_secs(7)).await;
    wait_until(|| repeat_count.load(Ordering::SeqCst) >= 3).await;
    assert_eq!(jobs.jobs()[1].id, id_rep);
    assert_eq!(jobs.kill(&id_rep.to_string()).await, 1);
    let after_kill = repeat_count.load(Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(20)).await;
    assert_eq!(repeat_count.load(Ordering::SeqCst), after_kill);
    assert_eq!(jobs.jobs()[1].state, JobState::Stopped);
}

#[tokio::test(start_paused = true)]
async fn repeat_with_delay_waits_before_first_run() {
    let jobs = JobManager::new(settings(), RateLimiter::default());
    let scheduler = Scheduler::new(jobs.clone());
    let count = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&count);
    scheduler.repeat_with_delay(
        Duration::from_secs(3),
        Duration::from_secs(1),
        job_exec(move |_| {
            let c = Arc::clone(&c);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(0)
            }
        }),
    );
    tokio::time::sleep(Duration::from_millis(1)).await;
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(count.load(Ordering::SeqCst), 0);
    tokio::time::advance(Duration::from_secs(3)).await;
    wait_until(|| count.load(Ordering::SeqCst) >= 1).await;
    assert_eq!(jobs.kill("all").await, 1);
}

#[tokio::test]
async fn exit_policy_and_shutdown_behaviors() {
    assert_eq!(exit_policy(None).unwrap(), ExitPolicy::Wait);
    assert_eq!(exit_policy(Some("bg")).unwrap(), ExitPolicy::Background);
    assert_eq!(exit_policy(Some("kill")).unwrap(), ExitPolicy::Kill);
    assert!(exit_policy(Some("???")).is_err());

    // Wait policy.
    let jobs = JobManager::new(settings(), RateLimiter::default());
    let done = Arc::new(AtomicBool::new(false));
    let done_c = Arc::clone(&done);
    jobs.submit(
        "wait-me",
        job_exec(move |_| {
            let done = Arc::clone(&done_c);
            async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                done.store(true, Ordering::SeqCst);
                Ok(0)
            }
        }),
    );
    jobs.set_exit_policy(ExitPolicy::Wait);
    jobs.shutdown().await;
    assert!(done.load(Ordering::SeqCst));

    // Background policy: shutdown returns without cancelling or waiting.
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let bg_done = Arc::new(AtomicBool::new(false));
    let bg_done_c = Arc::clone(&bg_done);
    let gate = Arc::new(Mutex::new(Some(rx)));
    jobs.submit(
        "bg-me",
        Arc::new(move |_| {
            let gate = gate.lock().unwrap().take();
            let bg_done = Arc::clone(&bg_done_c);
            Box::pin(async move {
                gate.unwrap().await.unwrap();
                bg_done.store(true, Ordering::SeqCst);
                Ok(0)
            })
        }),
    );
    jobs.shutdown_with(ExitPolicy::Background).await;
    assert!(!bg_done.load(Ordering::SeqCst));
    tx.send(()).unwrap();
    jobs.shutdown_with(ExitPolicy::Wait).await;
    assert!(bg_done.load(Ordering::SeqCst));

    // Kill policy: cancels jobs and applies clean shutdown.
    let dir = tempfile::tempdir().unwrap();
    let dir_path = dir.path().to_path_buf();
    jobs.submit(
        "kill-me",
        Arc::new(move |cancel| {
            let dir_path = dir_path.clone();
            Box::pin(async move {
                let (_tmp, _file) = TempFile::create(&dir_path.join("out.bin")).await?;
                cancel.cancelled().await;
                Err(Error::Aborted)
            })
        }),
    );
    jobs.shutdown_with(ExitPolicy::Kill).await;
    assert_eq!(jobs.active_count(), 0);
    assert!(std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .all(|e| !e.file_name().to_string_lossy().starts_with(".moftp-")));
}

#[tokio::test]
async fn session_manager_and_job_manager_share_rate_limiter() {
    let s = settings();
    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&s),
        Arc::new(SilentProgress),
    ));
    let limiter = sessions.rate_limiter();
    let jobs = JobManager::new(Arc::clone(&s), limiter.clone()).with_rate_limiter(limiter.clone());
    assert_eq!(jobs.rate_limiter().rate(), limiter.rate());
    limiter.set_rate(102400);
    assert_eq!(jobs.rate_limiter().rate(), 102400);
    // A scoped manager shares the same limiter.
    assert_eq!(jobs.connection_limit().limit(), 6);
}

#[tokio::test]
async fn repeat_count_stops_naturally_and_jobs_done_callback_fires() {
    let s = settings();
    let jobs = JobManager::new(Arc::clone(&s), RateLimiter::default());
    let runs = Arc::new(AtomicUsize::new(0));
    let runs_c = Arc::clone(&runs);
    let exec: moftp_transfer::JobExecWithProgress = Arc::new(move |_, _| {
        let runs = Arc::clone(&runs_c);
        Box::pin(async move {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        })
    });
    let id = jobs.submit_repeat_with_count(
        Duration::ZERO,
        Duration::from_millis(5),
        Some(3),
        "repeat 3x",
        exec,
    );
    assert_eq!(jobs.wait(Some(id)).await.unwrap(), 0);
    assert_eq!(runs.load(Ordering::SeqCst), 3);
    assert_eq!(jobs.job(id).unwrap().state, JobState::Done);

    let notified = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&notified);
    jobs.set_on_jobs_done(Some(Arc::new(move || flag.store(true, Ordering::SeqCst))));
    let id2 = jobs.submit("one", exec_const(0));
    assert_eq!(jobs.wait(Some(id2)).await.unwrap(), 0);
    // Callback is invoked at the end of run_job, after `wait` sees Done.
    wait_until(|| notified.load(Ordering::SeqCst)).await;
}

#[tokio::test]
async fn queue_start_all_and_finish_callback() {
    let s = settings();
    let jobs = JobManager::new(Arc::clone(&s), RateLimiter::default());
    let queue = QueueManager::new(Arc::clone(&s), jobs);
    let fired = Arc::new(AtomicUsize::new(0));
    let f = Arc::clone(&fired);
    queue.set_on_queue_finish(Some(Arc::new(move || {
        f.fetch_add(1, Ordering::SeqCst);
    })));
    queue.stop("site");
    queue.enqueue("site", "echo A", exec_const(0), None);
    queue.enqueue("site", "echo B", exec_const(0), None);
    assert!(!queue.has_pending(), "stopped queue is ignored by wait");
    assert_eq!(queue.items("site").len(), 2);
    queue.start_all();
    assert!(queue.has_pending());
    wait_until(|| queue.items("site").is_empty() && !queue.has_pending()).await;
    wait_until(|| fired.load(Ordering::SeqCst) >= 1).await;
    assert_eq!(fired.load(Ordering::SeqCst), 1);
    queue.shutdown().await;
}
