//! moftp entry point: startup arguments, signal cancellation, logging and
//! temporary-file cleanup (WBS T8.4, T11.1, T11.3, T11.4).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use clap::Parser;
use moftp::cli::Cli;
use moftp::commands::{cleanup_temp_files, Output, Runtime};
use moftp::config::rc_paths;
use moftp::encoding::{self, cmd_encoding_from_rc};
use moftp::lang::parser::parse;
use moftp::shell::{self, Shell};
use moftp_core::rate::RateLimiter;
use moftp_core::settings::{Settings, SharedSettings};
use moftp_core::types::Protocol;
use moftp_transfer::{ExitPolicy, JobManager, QueueManager, Scheduler, SessionManager};

use moftp::progress::DynamicProgress;

#[derive(Default)]
struct SignalFlags {
    sigint: AtomicBool,
    sigterm: AtomicBool,
}

static SIGNALS: OnceLock<Arc<SignalFlags>> = OnceLock::new();

fn signal_flags() -> Arc<SignalFlags> {
    Arc::clone(SIGNALS.get_or_init(|| Arc::new(SignalFlags::default())))
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    // Decode argv using `cmd:encoding` from rc so non-UTF-8 filenames (e.g.
    // GBK) are accepted without panicking (SPEC §8, T11.2).
    let encoding = cmd_encoding_from_rc(&rc_paths());
    let argv: Vec<String> = std::env::args_os()
        .map(|arg| encoding::os_arg_to_utf8(&arg, &encoding))
        .collect();
    let cli = Cli::parse_from(argv);
    let code = run(cli).await;
    std::process::ExitCode::from(code.clamp(0, 255) as u8)
}

async fn run(cli: Cli) -> i32 {
    let settings: SharedSettings = Arc::new(RwLock::new(Settings::default()));
    let progress = Arc::new(DynamicProgress::new(!cli.is_script_mode()));
    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&settings),
        Arc::clone(&progress) as Arc<dyn moftp_core::progress::ProgressSink>,
    ));
    let jobs = Arc::new(JobManager::new(
        Arc::clone(&settings),
        RateLimiter::default(),
    ));
    let queue = Arc::new(QueueManager::new(
        Arc::clone(&settings),
        jobs.as_ref().clone(),
    ));
    let scheduler = Arc::new(Scheduler::new(jobs.as_ref().clone()));
    let runtime = Runtime::new(
        sessions.clone(),
        jobs.clone(),
        queue.clone(),
        scheduler,
        Output::stdio(),
        !cli.is_script_mode(),
    );
    runtime.attach_progress(progress);
    match cli.startup_overrides() {
        Ok(mut overrides) => {
            if cli.env_password {
                if let Ok(pass) =
                    std::env::var("LFTP_PASSWORD").or_else(|_| std::env::var("MOFTP_PASSWORD"))
                {
                    overrides.password = Some(pass);
                }
            }
            runtime.set_startup_overrides(overrides);
        }
        Err(e) => {
            let _ = runtime.stderr().write_line(&e.to_string());
            return 2;
        }
    }
    if cli.debug {
        let _ = shell::apply_debug(&runtime);
    }

    let shell = Shell::startup(runtime.clone(), cli.norc).await;
    runtime.sync_managers();
    let flags = signal_flags();
    install_signals(
        jobs.clone(),
        sessions.clone(),
        queue.clone(),
        runtime.clone(),
        flags.clone(),
    );

    // lftp startup order: <site> -> -e -> (-c/-f script | interactive).
    let default_protocol = Protocol::from_str_opt(
        &settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .string("cmd:default-protocol"),
    )
    .unwrap_or(Protocol::Ftp);
    match cli.startup_open(default_protocol) {
        Ok(Some(open)) => {
            let syntax_error = parse(&open).is_err();
            let code = shell.execute_script(&open).await;
            if syntax_error || code == 2 {
                let _ = queue.shutdown().await;
                cleanup_temp_files(&[]);
                return 2;
            }
        }
        Ok(None) => {}
        Err(e) => {
            let _ = runtime.stderr().write_line(&e.to_string());
            return 2;
        }
    }

    if let Some(commands) = &cli.execute {
        let syntax_error = parse(commands).is_err();
        let _ = shell.execute_script(commands).await;
        if syntax_error {
            let _ = queue.shutdown().await;
            cleanup_temp_files(&[]);
            return 2;
        }
        if runtime.exit_requested() {
            let code = runtime.exit_code();
            return finalize_exit(&runtime, code, flags.sigint.load(Ordering::Relaxed)).await;
        }
    }

    let script = match cli.script_text().await {
        Ok(script) => script,
        Err(e) => {
            let _ = runtime.stderr().write_line(&e.to_string());
            return 2;
        }
    };
    if let Some(text) = script {
        let syntax_error = parse(&text).is_err();
        let _ = shell.execute_script(&text).await;
        let mut code = if runtime.exit_requested() {
            runtime.exit_code()
        } else {
            runtime.last_exit_code()
        };
        if flags.sigint.load(Ordering::Relaxed) && code == 0 {
            code = 130;
        }
        let killed = flags.sigterm.load(Ordering::Relaxed) || flags.sigint.load(Ordering::Relaxed);
        code = finalize_exit(&runtime, code, killed).await;
        if flags.sigterm.load(Ordering::Relaxed) && !syntax_error {
            return 143;
        }
        if syntax_error {
            return 2;
        }
        return code;
    }

    // Interactive REPL: Ctrl-C cancels the current transfer/job without
    // terminating the process; SIGTERM cancels all and exits 143.
    let _ = runtime.stdout().write_line(&format!(
        "moftp {} ready (press Ctrl-D or type 'exit' to quit)",
        env!("CARGO_PKG_VERSION")
    ));
    let _ = shell.run_repl(&flags.sigint, &flags.sigterm).await;
    let mut code = if runtime.exit_requested() {
        runtime.exit_code()
    } else {
        runtime.last_exit_code()
    };
    if flags.sigterm.load(Ordering::Relaxed) {
        jobs.shutdown_with(ExitPolicy::Kill).await;
        cleanup_temp_files(&[]);
        return 143;
    }
    if flags.sigint.load(Ordering::Relaxed) && code == 0 {
        code = 130;
    }
    finalize_exit(&runtime, code, flags.sigint.load(Ordering::Relaxed)).await
}

/// Shared exit finalization for `-e`, `-c`/`-f` and the REPL (B1.1, B4).
///
/// - `Kill` / signals cancel jobs and queues immediately.
/// - Non-kill exits auto-start stopped queues and wait for them to drain.
/// - `ExitPolicy::Background` does not wait or cancel: jobs and queues keep
///   running in this process until completion, at which point `at-terminate`
///   fires, temp files are cleaned and the process exits with `code`.
async fn finalize_exit(rt: &Runtime, code: i32, killed: bool) -> i32 {
    let policy = rt.jobs().exit_policy();
    if killed || policy == ExitPolicy::Kill {
        rt.jobs().shutdown_with(ExitPolicy::Kill).await;
        rt.queue().shutdown().await;
        cleanup_temp_files(&[]);
        return code;
    }
    // B4.2: lftp starts stopped queues when exiting (unless killed).
    rt.queue().start_all();
    if policy == ExitPolicy::Background {
        rt.fire_exit_hooks(ExitPolicy::Background).await;
        if rt.jobs().active_count() == 0 && !rt.queue().has_pending() {
            rt.fire_terminate_hook().await;
            let _ = rt.queue().shutdown().await;
            cleanup_temp_files(&[]);
            return code;
        }
        let jobs = rt.jobs().clone();
        let queue = rt.queue().clone();
        let runtime = rt.clone();
        tokio::spawn(async move {
            let _ = queue.wait_idle(Duration::from_secs(3600)).await;
            let _ = jobs.wait(None).await;
            tokio::task::yield_now().await;
            runtime.fire_terminate_hook().await;
            let _ = queue.shutdown().await;
            cleanup_temp_files(&[]);
            std::process::exit(code.clamp(0, 255) as u8 as i32);
        });
        // Keep the tokio runtime alive so background jobs continue; the
        // detached monitor terminates the process when they finish.
        std::future::pending::<()>().await;
        return code;
    }
    let _ = rt.queue().wait_idle(Duration::from_secs(30)).await;
    let _ = rt.jobs().wait(None).await;
    tokio::task::yield_now().await;
    rt.fire_exit_hooks(ExitPolicy::Wait).await;
    rt.fire_terminate_hook().await;
    let _ = rt.queue().shutdown().await;
    cleanup_temp_files(&[]);
    code
}

/// Install global Ctrl-C / SIGTERM cancellation hooks backed by the
/// [`JobManager`] root cancellation token (SPEC §3, §6.1, T11.4).
///
/// - SIGINT in REPL input: cancel current transfers/jobs, keep the process alive.
/// - SIGINT in `-c`/`-f` script/non-interactive mode: cancel and exit 130.
/// - SIGTERM: `cancel_all` + cleanup temp files + exit 143.
fn install_signals(
    jobs: Arc<JobManager>,
    sessions: Arc<SessionManager>,
    queue: Arc<QueueManager>,
    runtime: Runtime,
    flags: Arc<SignalFlags>,
) {
    let cancel_state = Arc::new((
        jobs.clone(),
        sessions.clone(),
        queue.clone(),
        runtime.clone(),
    ));
    let int_flags = Arc::clone(&flags);
    tokio::spawn(async move {
        loop {
            if tokio::signal::ctrl_c().await.is_err() {
                break;
            }
            int_flags.sigint.store(true, Ordering::Relaxed);
            cancel_state.0.cancel_all();
            cancel_state.1.cancel_all();
            cancel_state.2.stop_all();
            cleanup_temp_files(&[]);
            if cancel_state.3.repl_mode() {
                // Keep the REPL alive: reset root tokens so fresh commands run
                // while already-submitted jobs stay cancelled.
                cancel_state.0.reset_cancel();
                cancel_state.1.reset_cancel();
            } else {
                cancel_state.3.request_exit(130);
            }
        }
    });

    let term_flags = Arc::clone(&flags);
    tokio::spawn(async move {
        terminate_signal().await;
        term_flags.sigterm.store(true, Ordering::Relaxed);
        jobs.cancel_all();
        sessions.cancel_all();
        queue.stop_all();
        cleanup_temp_files(&[]);
        runtime.request_exit(143);
    });
}

async fn terminate_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut sig) = signal(SignalKind::terminate()) {
            sig.recv().await;
            return;
        }
    }
    std::future::pending::<()>().await;
}
