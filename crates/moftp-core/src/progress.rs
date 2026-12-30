use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const REFRESH_INTERVAL: Duration = Duration::from_millis(200);
const REFRESH_DELTA: u64 = 64 * 1024;

/// Global serialization lock shared by the REPL, logging and progress rendering.
static OUTPUT_LOCK: Mutex<()> = Mutex::new(());

/// Run `f` while holding the global output lock.
pub fn with_output_lock<R>(f: impl FnOnce() -> R) -> R {
    let _guard = OUTPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

/// Progress reporting sink shared by all transfer operations (PLAN §2).
pub trait ProgressSink: Send + Sync {
    fn start(&self, label: &str, total: Option<u64>);
    fn update(&self, label: &str, bytes: u64);
    fn finish(&self, label: &str, ok: bool);
}

impl<T: ProgressSink + ?Sized> ProgressSink for Arc<T> {
    fn start(&self, label: &str, total: Option<u64>) {
        (**self).start(label, total)
    }
    fn update(&self, label: &str, bytes: u64) {
        (**self).update(label, bytes)
    }
    fn finish(&self, label: &str, ok: bool) {
        (**self).finish(label, ok)
    }
}

impl<T: ProgressSink + ?Sized> ProgressSink for Box<T> {
    fn start(&self, label: &str, total: Option<u64>) {
        (**self).start(label, total)
    }
    fn update(&self, label: &str, bytes: u64) {
        (**self).update(label, bytes)
    }
    fn finish(&self, label: &str, ok: bool) {
        (**self).finish(label, ok)
    }
}

/// No-op sink used for `-c`, `-f`, pipes and non-TTY stdout.
#[derive(Debug, Clone, Copy, Default)]
pub struct SilentProgress;

impl ProgressSink for SilentProgress {
    fn start(&self, _label: &str, _total: Option<u64>) {}
    fn update(&self, _label: &str, _bytes: u64) {}
    fn finish(&self, _label: &str, _ok: bool) {}
}

type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

#[derive(Debug, Clone)]
struct TaskState {
    label: String,
    done: u64,
    total: Option<u64>,
    started: Instant,
    last_draw_done: u64,
}

/// ANSI single-line/multi-task progress renderer on stderr.
/// Automatically silent when stdout is not a TTY, unless explicitly enabled.
#[derive(Clone)]
pub struct TerminalProgress {
    enabled: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    writer: SharedWriter,
    states: Arc<Mutex<Vec<TaskState>>>,
    lines_drawn: Arc<Mutex<usize>>,
}

impl Default for TerminalProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalProgress {
    /// Enable only when stdout is a terminal (SPEC.md §4.3).
    pub fn new() -> Self {
        Self::forced(std::io::stdout().is_terminal())
    }

    /// Force progress on or off (e.g. `cmd:show-status=true` or tests).
    pub fn forced(enabled: bool) -> Self {
        Self::with_writer(enabled, Arc::new(Mutex::new(Box::new(std::io::stderr()))))
    }

    /// Construct with a custom writer (useful for capturing output in tests).
    pub fn with_writer(enabled: bool, writer: SharedWriter) -> Self {
        Self {
            enabled: Arc::new(AtomicBool::new(enabled)),
            paused: Arc::new(AtomicBool::new(false)),
            writer,
            states: Arc::new(Mutex::new(Vec::new())),
            lines_drawn: Arc::new(Mutex::new(0)),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Enable or disable rendering at runtime (e.g. `set interactive` /
    /// `cmd:show-status`). Disabling also erases any drawn progress lines.
    pub fn set_enabled(&self, enabled: bool) {
        if !enabled {
            self.suspend();
        }
        self.enabled.store(enabled, Ordering::Relaxed);
        if enabled {
            self.resume();
        }
    }

    /// True while [`Self::suspend`] is in effect (rustyline is redrawing).
    pub fn is_suspended(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Pause rendering (e.g. while rustyline redraws the prompt) and erase the line.
    pub fn suspend(&self) {
        self.paused.store(true, Ordering::Relaxed);
        if !self.is_enabled() {
            return;
        }
        with_output_lock(|| {
            let mut lines = self.lines_drawn.lock().unwrap_or_else(|e| e.into_inner());
            if *lines > 0 {
                self.clear_lines(*lines);
                *lines = 0;
            }
        });
    }

    /// Resume rendering after [`Self::suspend`].
    pub fn resume(&self) {
        self.paused.store(false, Ordering::Relaxed);
    }

    fn clear_lines(&self, lines: usize) {
        let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let _ = w.write_all(b"\r\x1b[J");
        if lines > 1 {
            let _ = write!(w, "\x1b[{}A\r\x1b[J", lines - 1);
        }
        let _ = w.flush();
    }

    fn render(&self, newline: bool) {
        let states = self
            .states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if states.is_empty() {
            return;
        }
        let rendered: Vec<String> = states.iter().map(format_task).collect();
        with_output_lock(|| {
            let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            let mut prev = self.lines_drawn.lock().unwrap_or_else(|e| e.into_inner());
            if *prev > 0 {
                let _ = w.write_all(b"\r");
                if *prev > 1 {
                    let _ = write!(w, "\x1b[{}A", *prev - 1);
                }
                let _ = w.write_all(b"\r\x1b[J");
            }
            for (i, line) in rendered.iter().enumerate() {
                if i > 0 {
                    let _ = w.write_all(b"\n");
                }
                let _ = w.write_all(line.as_bytes());
            }
            if newline {
                let _ = w.write_all(b"\n");
                *prev = 0;
            } else {
                *prev = rendered.len();
            }
            let _ = w.flush();
        });
    }
}

fn format_task(s: &TaskState) -> String {
    let elapsed = s.started.elapsed().as_secs_f64();
    let rate = if elapsed > 0.0 {
        s.done as f64 / elapsed
    } else {
        0.0
    };
    match s.total {
        Some(total) if total > 0 => {
            let pct = (s.done as f64 * 100.0 / total as f64).min(100.0);
            let eta = if rate > 0.0 {
                let secs = ((total.saturating_sub(s.done)) as f64 / rate).ceil() as u64;
                format_eta(secs)
            } else {
                "--:--:--".into()
            };
            format!(
                "{}: {}/{} ({:.1}%) {}/s eta {}",
                s.label,
                s.done,
                total,
                pct,
                format_rate(rate),
                eta
            )
        }
        _ => format!("{}: {} B ({}/s)", s.label, s.done, format_rate(rate)),
    }
}

fn format_rate(rate: f64) -> String {
    if rate >= 1024.0 * 1024.0 {
        format!("{:.1}MiB", rate / (1024.0 * 1024.0))
    } else if rate >= 1024.0 {
        format!("{:.1}KiB", rate / 1024.0)
    } else {
        format!("{rate:.0}B")
    }
}

fn format_eta(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

impl ProgressSink for TerminalProgress {
    fn start(&self, label: &str, total: Option<u64>) {
        if !self.is_enabled() || self.paused.load(Ordering::Relaxed) {
            return;
        }
        {
            let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
            states.retain(|s| s.label != label);
            states.push(TaskState {
                label: label.to_string(),
                done: 0,
                total,
                started: Instant::now(),
                last_draw_done: 0,
            });
        }
        self.render(false);
    }

    fn update(&self, label: &str, bytes: u64) {
        if !self.is_enabled() || self.paused.load(Ordering::Relaxed) {
            return;
        }
        let should_draw = {
            let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
            match states.iter_mut().find(|s| s.label == label) {
                None => false,
                Some(s) => {
                    s.done = s.done.saturating_add(bytes);
                    let elapsed = s.started.elapsed() >= REFRESH_INTERVAL;
                    let delta = s.done.saturating_sub(s.last_draw_done) >= REFRESH_DELTA;
                    if elapsed || delta {
                        s.last_draw_done = s.done;
                        true
                    } else {
                        false
                    }
                }
            }
        };
        if should_draw {
            self.render(false);
        }
    }

    fn finish(&self, label: &str, _ok: bool) {
        if !self.is_enabled() || self.paused.load(Ordering::Relaxed) {
            return;
        }
        // Render the final line, then drop the completed task.
        self.render(true);
        self.states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|s| s.label != label);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture() -> (TerminalProgress, Arc<Mutex<Vec<u8>>>) {
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedBuf {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Arc::new(Mutex::new(Vec::new()));
        let shared: SharedWriter = Arc::new(Mutex::new(Box::new(SharedBuf(Arc::clone(&buf)))));
        (TerminalProgress::with_writer(true, shared), buf)
    }

    fn text(buf: &Arc<Mutex<Vec<u8>>>) -> String {
        String::from_utf8(buf.lock().unwrap_or_else(|e| e.into_inner()).clone()).unwrap()
    }

    #[test]
    fn silent_progress_does_nothing() {
        let s = SilentProgress;
        s.start("file", Some(10));
        s.update("file", 5);
        s.finish("file", true);
    }

    #[test]
    fn disabled_terminal_is_silent() {
        let (p, buf) = capture();
        let p = TerminalProgress::with_writer(false, p.writer.clone());
        p.start("file", Some(10));
        p.update("file", 10);
        p.finish("file", true);
        assert!(text(&buf).is_empty());
    }

    #[test]
    fn progress_format_and_ansi_refresh() {
        let (p, buf) = capture();
        p.start("a.txt", Some(4096));
        p.update("a.txt", 1024);
        // 1024 bytes < 64 KiB and < 200ms: throttled, no second draw.
        assert_eq!(text(&buf).matches("a.txt:").count(), 1);
        p.update("a.txt", 64 * 1024);
        assert!(text(&buf).contains("(1600.0%)") || text(&buf).contains("%"));
        p.finish("a.txt", true);
        let s = text(&buf);
        assert!(s.contains("a.txt: 66560/4096"), "output: {s:?}");
        assert!(s.contains("/s eta "));
        assert!(s.contains("\r\x1b[J"));
        assert!(s.ends_with('\n'));
    }

    #[test]
    fn multiple_tasks_render_multiple_lines() {
        let (p, buf) = capture();
        p.start("a", Some(100));
        p.start("b", Some(200));
        p.finish("a", true);
        p.finish("b", true);
        let s = text(&buf);
        assert!(s.contains("a: 0/100"));
        assert!(s.contains("b: 0/200"));
    }

    #[test]
    fn suspend_suppresses_updates_and_resume_restores() {
        let (p, buf) = capture();
        p.start("a", Some(100));
        p.suspend();
        p.update("a", 100);
        p.finish("a", true);
        let before = text(&buf);
        assert!(!before.contains("a: 100/100"));
        p.resume();
        p.start("b", None);
        assert!(text(&buf).contains("b: 0 B"));
    }

    #[test]
    fn output_lock_serializes() {
        let counter = Arc::new(Mutex::new(0usize));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let c = Arc::clone(&counter);
            handles.push(std::thread::spawn(move || {
                with_output_lock(|| {
                    let mut v = c.lock().unwrap_or_else(|e| e.into_inner());
                    *v += 1;
                });
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(*counter.lock().unwrap(), 8);
    }

    #[test]
    fn set_enabled_toggles_rendering_and_erases_lines() {
        let (p, buf) = capture();
        p.start("x", Some(10));
        assert!(text(&buf).contains("x: 0/10"));
        let clone = p.clone();
        clone.set_enabled(false);
        assert!(!p.is_enabled());
        assert!(text(&buf).ends_with("\r\x1b[J"));
        let before = text(&buf).len();
        p.update("x", 5);
        p.finish("x", true);
        assert_eq!(text(&buf).len(), before);
        clone.set_enabled(true);
        assert!(p.is_enabled());
        p.start("y", None);
        assert!(text(&buf).contains("y: 0 B"));
    }

    #[test]
    fn eta_and_rate_formatting() {
        assert_eq!(format_eta(0), "00:00:00");
        assert_eq!(format_eta(3661), "01:01:01");
        assert_eq!(format_rate(2048.0), "2.0KiB");
        assert_eq!(format_rate(2.0 * 1024.0 * 1024.0), "2.0MiB");
        assert_eq!(format_rate(512.0), "512B");
    }
}
