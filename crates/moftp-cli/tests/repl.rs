//! REPL, prompt, history and terminal progress integration tests (WBS T9.2/T9.5).

mod common;

use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use common::{code, stderr, stdout, Fixture};
use moftp::commands::{Output, Runtime};
use moftp::progress::{DynamicProgress, StatusLine};
use moftp_core::progress::{with_output_lock, ProgressSink, TerminalProgress};
use moftp_transfer::jobs::{JobInfo, JobState};
use moftp_transfer::ops::common::TransferStats;
use std::time::Duration;

fn repl_process(fx: &Fixture, stdin_text: &str) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_moftp"))
        .arg("--norc")
        .env("HOME", &fx.home)
        .env("XDG_CONFIG_HOME", &fx.xdg_config)
        .env("XDG_DATA_HOME", &fx.xdg_data)
        .env("MOFTP_SYSTEM_RC", &fx.system_rc)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn moftp REPL");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_text.as_bytes())
        .unwrap();
    child.wait_with_output().expect("wait for REPL")
}

#[test]
fn eof_exits_normally_and_persists_history() {
    let fx = Fixture::new();
    let out = repl_process(&fx, "echo one\necho two\n");
    assert_eq!(code(&out), 0, "stderr={}", stderr(&out));
    assert!(stdout(&out).contains("one"));
    assert!(stdout(&out).contains("two"));
    let history = fx.xdg_data.join("moftp/history");
    assert!(history.exists(), "history path: {}", history.display());
    let text = std::fs::read_to_string(&history).unwrap();
    assert!(text.contains("echo one"), "{text}");
    assert!(text.contains("echo two"), "{text}");
    let prompt = repl_process(&fx, "history 5\n");
    assert_eq!(code(&prompt), 0);
    assert!(stdout(&prompt).contains("echo one"));
    assert!(stdout(&prompt).contains("echo two"));
}

#[test]
fn history_respects_size_limit_and_save_flag() {
    let fx = Fixture::new();
    let out = repl_process(&fx, "set cmd:history-size 2\necho h1\necho h2\necho h3\n");
    assert_eq!(code(&out), 0, "stderr={}", stderr(&out));
    let history = fx.xdg_data.join("moftp/history");
    let text = std::fs::read_to_string(&history).unwrap();
    assert!(!text.contains("echo h1"), "{text}");
    assert!(
        text.contains("echo h2") && text.contains("echo h3"),
        "{text}"
    );
    assert_eq!(text.lines().count(), 2, "{text}");

    // With cmd:save-rl-history=no the persisted file is not rewritten.
    let before = std::fs::read_to_string(&history).unwrap();
    let out = repl_process(&fx, "set cmd:save-rl-history no\necho skipped\n");
    assert_eq!(code(&out), 0, "stderr={}", stderr(&out));
    assert_eq!(std::fs::read_to_string(&history).unwrap(), before);
}

#[test]
fn non_tty_script_mode_never_emits_ansi_progress_sequences() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let local = fx.dir("local");
    std::fs::write(remote.join("data.bin"), vec![b'x'; 128 * 1024]).unwrap();
    let script = format!(
        "{}get data.bin -o {}/data.bin",
        fx.open(&remote),
        local.display()
    );
    let out = fx.run(&script);
    assert_eq!(code(&out), 0, "stderr={}", stderr(&out));
    assert_eq!(
        std::fs::read(local.join("data.bin")).unwrap().len(),
        128 * 1024
    );
    assert!(
        !stdout(&out).contains('\x1b'),
        "ANSI in stdout: {:?}",
        stdout(&out)
    );
    assert!(
        !stderr(&out).contains('\x1b'),
        "ANSI in stderr: {:?}",
        stderr(&out)
    );

    // `-f -` reads the script from stdin and stays silent as well.
    let mut child = Command::new(env!("CARGO_BIN_EXE_moftp"))
        .arg("--norc")
        .arg("-f")
        .arg("-")
        .env("HOME", &fx.home)
        .env("XDG_DATA_HOME", &fx.xdg_data)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(code(&out), 0, "stderr={}", stderr(&out));
    assert!(!stdout(&out).contains('\x1b'));
    assert!(!stderr(&out).contains('\x1b'));
}

#[tokio::test]
async fn set_interactive_and_show_status_toggle_progress() {
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let writer: Arc<Mutex<Box<dyn Write + Send>>> =
        Arc::new(Mutex::new(Box::new(SharedBuf(Arc::clone(&buf)))));
    let terminal = Arc::new(TerminalProgress::with_writer(true, writer));
    let progress = Arc::new(DynamicProgress::with_terminal(terminal));

    let base = Runtime::default_script();
    let (output, _, _) = Output::buffered();
    let rt = Runtime::new(
        base.sessions(),
        base.jobs(),
        base.queue(),
        base.scheduler(),
        output,
        false,
    );
    let _shell = moftp::shell::Shell::new(rt.clone());
    rt.set_repl_mode(true);
    rt.attach_progress(Arc::clone(&progress));
    assert!(rt.interactive());
    assert!(progress.is_enabled());
    progress.start("a.bin", Some(100));
    progress.finish("a.bin", true);
    assert!(String::from_utf8(buf.lock().unwrap().clone())
        .unwrap()
        .contains("a.bin:"));

    // `set interactive no` turns terminal progress off immediately.
    rt.run_script("set interactive no").await;
    assert!(!rt.interactive());
    assert!(!progress.is_enabled());
    let len = buf.lock().unwrap().len();
    progress.start("b.bin", Some(100));
    progress.finish("b.bin", true);
    assert_eq!(buf.lock().unwrap().len(), len);

    // Re-enabling interactive respects `cmd:show-status`.
    rt.run_script("set interactive yes; set cmd:show-status no")
        .await;
    assert!(rt.interactive());
    assert!(!progress.is_enabled());
    rt.run_script("set cmd:show-status yes").await;
    assert!(progress.is_enabled());
    progress.start("c.bin", None);
    progress.finish("c.bin", true);
    assert!(String::from_utf8(buf.lock().unwrap().clone())
        .unwrap()
        .contains("c.bin: 0 B"));
}

#[test]
fn status_line_and_progress_coordinate_through_output_lock() {
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let shared: Arc<Mutex<Box<dyn Write + Send>>> =
        Arc::new(Mutex::new(Box::new(SharedBuf(Arc::clone(&buf)))));
    let terminal = Arc::new(TerminalProgress::with_writer(true, Arc::clone(&shared)));
    let progress = DynamicProgress::with_terminal(Arc::clone(&terminal));
    let status = StatusLine::new(Arc::clone(&shared));

    progress.start("job.bin", Some(1024));
    progress.finish("job.bin", true);
    let info = JobInfo {
        id: 1,
        label: "get job.bin".into(),
        state: JobState::Running,
        stats: TransferStats {
            bytes: 128,
            total: Some(1024),
            elapsed: Duration::from_secs(1),
        },
        exit_code: None,
    };
    status.render(&[info], false).unwrap();
    assert!(status.is_drawn());
    // rustyline takes over: both sinks must clear their lines and stay quiet.
    progress.suspend();
    status.render(&[], true).unwrap();
    let before = buf.lock().unwrap().len();
    progress.start("hidden.bin", Some(10));
    progress.finish("hidden.bin", true);
    assert_eq!(buf.lock().unwrap().len(), before);
    assert!(!status.is_drawn());
    with_output_lock(|| {
        shared.lock().unwrap().write_all(b"prompt> ").unwrap();
    });
    let out = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    assert!(out.contains("job.bin: 0/1024"));
    assert!(out.contains("status: [1] Running get job.bin"));
    assert!(out.ends_with("prompt> "));
    assert!(!out.contains("hidden.bin"));
}
