//! Dynamic progress sink and terminal status-line coordination (WBS T9.5,
//! SPEC §4.3).
//!
//! [`DynamicProgress`] is installed into [`moftp_transfer::SessionManager`] at
//! startup and can be switched between [`TerminalProgress`] and
//! [`SilentProgress`] at runtime (`set interactive`, `cmd:show-status`). All
//! rendering goes through [`moftp_core::progress::with_output_lock`] so it
//! never interleaves with rustyline redraws or command output.

use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use moftp_core::progress::{with_output_lock, ProgressSink, SilentProgress, TerminalProgress};
use moftp_transfer::jobs::JobInfo;

use crate::commands::Runtime;

/// A `ProgressSink` whose backend can be swapped without rebuilding sessions.
#[derive(Clone)]
pub struct DynamicProgress {
    inner: Arc<RwLock<Arc<dyn ProgressSink>>>,
    terminal: Arc<TerminalProgress>,
    tty: bool,
    enabled: Arc<AtomicBool>,
}

impl DynamicProgress {
    /// Create a sink that only renders on an interactive terminal.
    pub fn new(enabled: bool) -> Self {
        let tty = std::io::stdout().is_terminal();
        let on = enabled && tty;
        let terminal = Arc::new(TerminalProgress::forced(on));
        let inner: Arc<dyn ProgressSink> = if on {
            Arc::clone(&terminal) as Arc<dyn ProgressSink>
        } else {
            Arc::new(SilentProgress)
        };
        Self {
            inner: Arc::new(RwLock::new(inner)),
            terminal,
            tty,
            enabled: Arc::new(AtomicBool::new(on)),
        }
    }

    /// Create a sink backed by a caller-supplied [`TerminalProgress`] (tests).
    pub fn with_terminal(terminal: Arc<TerminalProgress>) -> Self {
        let on = terminal.is_enabled();
        let inner: Arc<dyn ProgressSink> = if on {
            Arc::clone(&terminal) as Arc<dyn ProgressSink>
        } else {
            Arc::new(SilentProgress)
        };
        Self {
            inner: Arc::new(RwLock::new(inner)),
            terminal,
            tty: true,
            enabled: Arc::new(AtomicBool::new(on)),
        }
    }

    /// Enable or disable progress rendering according to `cmd:interactive` and
    /// `cmd:show-status`. Disabling erases any drawn progress lines first.
    pub fn set_enabled(&self, enabled: bool) {
        let on = enabled && self.tty;
        self.terminal.set_enabled(on);
        let sink: Arc<dyn ProgressSink> = if on {
            Arc::clone(&self.terminal) as Arc<dyn ProgressSink>
        } else {
            Arc::new(SilentProgress)
        };
        *self.inner.write().unwrap_or_else(|e| e.into_inner()) = sink;
        self.enabled.store(on, Ordering::Relaxed);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Suspend rendering while rustyline redraws the prompt and erase lines.
    pub fn suspend(&self) {
        self.terminal.suspend();
    }

    /// Resume rendering after [`Self::suspend`].
    pub fn resume(&self) {
        self.terminal.resume();
    }

    pub fn is_suspended(&self) -> bool {
        self.terminal.is_suspended()
    }

    pub fn terminal(&self) -> Arc<TerminalProgress> {
        Arc::clone(&self.terminal)
    }
}

impl ProgressSink for DynamicProgress {
    fn start(&self, label: &str, total: Option<u64>) {
        let sink = Arc::clone(&self.inner.read().unwrap_or_else(|e| e.into_inner()));
        sink.start(label, total);
    }

    fn update(&self, label: &str, bytes: u64) {
        let sink = Arc::clone(&self.inner.read().unwrap_or_else(|e| e.into_inner()));
        sink.update(label, bytes);
    }

    fn finish(&self, label: &str, ok: bool) {
        let sink = Arc::clone(&self.inner.read().unwrap_or_else(|e| e.into_inner()));
        sink.finish(label, ok);
    }
}

/// Format the periodic status line for active jobs (SPEC §4.2, `cmd:show-status`).
pub fn format_status_line(jobs: &[JobInfo]) -> Option<String> {
    let active: Vec<&JobInfo> = jobs.iter().filter(|j| j.state.is_active()).collect();
    if active.is_empty() {
        return None;
    }
    let shown = active.len().min(4);
    let mut text = active[..shown]
        .iter()
        .map(|j| j.display())
        .collect::<Vec<_>>()
        .join(" | ");
    if active.len() > shown {
        text.push_str(&format!(" (+{} more)", active.len() - shown));
    }
    Some(format!("status: {text}"))
}

/// Single-line status renderer sharing the global output lock with rustyline
/// and progress drawing.
pub struct StatusLine<W: Write + Send> {
    writer: Arc<Mutex<W>>,
    drawn: AtomicBool,
}

impl<W: Write + Send> StatusLine<W> {
    pub fn new(writer: Arc<Mutex<W>>) -> Self {
        Self {
            writer,
            drawn: AtomicBool::new(false),
        }
    }

    /// Draw (or erase) one status line. `paused` is true while rustyline owns
    /// the terminal, in which case any previously drawn line is erased.
    pub fn render(&self, jobs: &[JobInfo], paused: bool) -> io::Result<()> {
        with_output_lock(|| {
            let line = if paused {
                None
            } else {
                format_status_line(jobs)
            };
            let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            match line {
                Some(text) => {
                    w.write_all(b"\r\x1b[J")?;
                    w.write_all(text.as_bytes())?;
                    w.flush()?;
                    self.drawn.store(true, Ordering::Relaxed);
                }
                None => {
                    if self.drawn.swap(false, Ordering::Relaxed) {
                        w.write_all(b"\r\x1b[J")?;
                        w.flush()?;
                    }
                }
            }
            Ok(())
        })
    }

    pub fn is_drawn(&self) -> bool {
        self.drawn.load(Ordering::Relaxed)
    }
}

/// Spawn the periodic status-line task for an interactive terminal.
/// Returns `None` on non-TTY stdout so ANSI sequences are never emitted there.
pub fn spawn_status_reporter(
    rt: Runtime,
    progress: Arc<DynamicProgress>,
) -> Option<tokio::task::JoinHandle<()>> {
    if !std::io::stdout().is_terminal() {
        return None;
    }
    let line = StatusLine::new(Arc::new(Mutex::new(io::stderr())));
    Some(tokio::spawn(async move {
        loop {
            let interval = {
                let s = rt
                    .settings()
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .string("cmd:status-interval")
                    .parse::<f64>()
                    .unwrap_or(0.8);
                Duration::from_secs_f64(s.clamp(0.05, 5.0))
            };
            tokio::time::sleep(interval).await;
            let show = rt.interactive()
                && rt
                    .settings()
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .bool("cmd:show-status")
                && !progress.is_suspended();
            let jobs = if show { rt.jobs().jobs() } else { Vec::new() };
            let _ = line.render(&jobs, !show);
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use moftp_core::progress::TerminalProgress;

    type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

    fn shared_writer() -> (SharedWriter, Arc<Mutex<Vec<u8>>>) {
        struct Shared(Arc<Mutex<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let buf = Arc::new(Mutex::new(Vec::new()));
        (
            Arc::new(Mutex::new(Box::new(Shared(Arc::clone(&buf))))),
            buf,
        )
    }

    fn text(buf: &Arc<Mutex<Vec<u8>>>) -> String {
        String::from_utf8(buf.lock().unwrap_or_else(|e| e.into_inner()).clone()).unwrap()
    }

    #[test]
    fn dynamic_progress_switches_between_terminal_and_silent() {
        let (writer, buf) = shared_writer();
        let terminal = Arc::new(TerminalProgress::with_writer(true, writer));
        let progress = DynamicProgress::with_terminal(Arc::clone(&terminal));
        assert!(progress.is_enabled());
        progress.start("a.txt", Some(100));
        progress.update("a.txt", 65536);
        progress.finish("a.txt", true);
        let drawn = text(&buf);
        assert!(drawn.contains("a.txt: 65536/100"), "{drawn:?}");
        assert!(drawn.contains("eta "));

        progress.start("live.txt", Some(10));
        let before = text(&buf).len();
        progress.set_enabled(false);
        assert!(!progress.is_enabled());
        assert!(text(&buf).ends_with("\r\x1b[J"), "{:?}", text(&buf));
        progress.start("b.txt", Some(10));
        progress.update("b.txt", 10);
        progress.finish("b.txt", true);
        assert!(!text(&buf).contains("b.txt:"));

        progress.set_enabled(true);
        assert!(progress.is_enabled());
        progress.start("c.txt", None);
        progress.finish("c.txt", true);
        assert!(text(&buf)[before..].contains("c.txt: 0 B"));
    }

    #[test]
    fn suspend_and_resume_coordinate_with_output_lock() {
        let (writer, buf) = shared_writer();
        let terminal = Arc::new(TerminalProgress::with_writer(true, writer));
        let progress = DynamicProgress::with_terminal(Arc::clone(&terminal));
        progress.suspend();
        assert!(progress.is_suspended());
        progress.start("secret.txt", Some(10));
        progress.update("secret.txt", 10);
        progress.finish("secret.txt", true);
        assert!(!text(&buf).contains("secret.txt"));
        // Output lock remains usable while suspended (rustyline redraw / logs).
        with_output_lock(|| {
            let mut out = io::stdout();
            let _ = out.flush();
        });
        progress.resume();
        assert!(!progress.is_suspended());
        progress.start("visible.txt", None);
        progress.finish("visible.txt", true);
        assert!(text(&buf).contains("visible.txt: 0 B"));
    }

    #[test]
    fn non_tty_dynamic_progress_is_always_silent() {
        let progress = DynamicProgress::new(true);
        // Tests never attach a TTY; explicit enable must still stay silent.
        progress.set_enabled(true);
        assert!(!progress.is_enabled());
        progress.start("x", Some(1));
        progress.update("x", 1);
        progress.finish("x", true);
    }

    #[test]
    fn status_line_renders_and_erases_under_output_lock() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        struct Shared(Arc<Mutex<Vec<u8>>>);
        impl Write for Shared {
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
        let line = StatusLine::new(Arc::new(Mutex::new(Shared(Arc::clone(&buf)))));
        line.render(&[], false).unwrap();
        assert!(!line.is_drawn());
        assert!(text(&buf).is_empty());
        let info = JobInfo {
            id: 7,
            label: "get a.txt".into(),
            state: moftp_transfer::jobs::JobState::Running,
            stats: moftp_transfer::ops::common::TransferStats {
                bytes: 10,
                total: Some(100),
                elapsed: Duration::from_secs(1),
            },
            exit_code: None,
        };
        line.render(&[info], false).unwrap();
        assert!(line.is_drawn());
        assert!(text(&buf).contains("[7] Running get a.txt"));
        // Paused (rustyline editing): erases leftover status line.
        line.render(&[], true).unwrap();
        assert!(!line.is_drawn());
        assert!(text(&buf).ends_with("\r\x1b[J"));
    }

    #[test]
    fn status_line_format_uses_job_display() {
        let info = JobInfo {
            id: 1,
            label: "get a.txt".into(),
            state: moftp_transfer::jobs::JobState::Running,
            stats: moftp_transfer::ops::common::TransferStats {
                bytes: 512,
                total: Some(1024),
                elapsed: Duration::from_secs(1),
            },
            exit_code: None,
        };
        let text = format_status_line(&[info]).unwrap();
        assert!(text.starts_with("status: [1] Running get a.txt"));
        assert!(text.contains("512/1024"));
        assert_eq!(format_status_line(&[]), None);
    }
}
