//! Shell facade: command registration, rc loading, alias expansion and dispatch
//! (WBS T8.2, T9.1, T9.2, T9.5, T10).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use chrono::Local;
use moftp_core::error::Result;
use rustyline::config::{CompletionType, Config};
use rustyline::error::ReadlineError;
use rustyline::history::DefaultHistory;
use rustyline::Editor;

use crate::commands::builtin::Builtins;
use crate::commands::fs::FsCommands;
use crate::commands::jobs::JobsCommands;
use crate::commands::xfer::XferCommands;
use crate::commands::{
    expand_alias, CommandCtx, CommandRegistry, CommandResult, Exec, ExecOpts, Executor, Runtime,
};
use crate::complete::MoftpCompleter;
use crate::config::{history_path, load_rc, redact_secrets, InteractivePassword};
use crate::lang::exec;
use crate::progress::spawn_status_reporter;

/// Top-level shell: owns the [`CommandRegistry`] and a [`Runtime`], and exposes
/// an [`Executor`] handle back into the interpreter without creating an Arc cycle.
pub struct Shell {
    pub runtime: Runtime,
    pub registry: CommandRegistry,
}

/// Reason the interactive REPL stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplOutcome {
    /// End-of-input (Ctrl-D / EOF) triggers a normal exit.
    Eof,
    /// `exit` command, SIGTERM or fatal I/O error.
    Exit,
}

/// Values available for `cmd:prompt` placeholder expansion.
#[derive(Clone, Debug, Default)]
pub struct PromptInfo {
    pub user: String,
    pub host: String,
    pub path: String,
    pub scheme: String,
    pub url: String,
    pub slot: String,
    pub lcwd: String,
    pub version: String,
}

impl PromptInfo {
    /// Snapshot the current session and working directories.
    pub async fn from_runtime(rt: &Runtime) -> Self {
        let mut info = Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            lcwd: std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .display()
                .to_string(),
            ..Default::default()
        };
        let sessions = rt.sessions();
        if let Ok(session) = sessions.current() {
            info.user = session.url.user.clone().unwrap_or_default();
            info.host = session.url.host.clone();
            info.scheme = session.url.protocol.to_string();
            info.path = session.cwd.read().await.clone();
            info.lcwd = session.lcwd.read().await.display().to_string();
            info.url = redact_secrets(&crate::cli::format_connection_url(&session.url));
            if let Some(slot) = sessions
                .sessions()
                .iter()
                .position(|s| Arc::ptr_eq(s, &session))
            {
                info.slot = slot.to_string();
            }
        }
        info
    }
}

/// Expand `cmd:prompt` placeholders (lftp 4.8.1 style plus moftp additions):
///
/// | Escape | Meaning |
/// |---|---|
/// | `\u` | remote user |
/// | `\h` | remote host |
/// | `\p`, `\w` | remote working directory |
/// | `\P`, `\W` | basename of remote working directory |
/// | `\s` | scheme (`ftp`, `ftps`, `ftpes`, `sftp`, `file`) |
/// | `\@` | `user@host` (or `host` without user) |
/// | `\U` | redacted remote URL |
/// | `\S` | session slot index |
/// | `\l`, `\L` | local working directory / basename |
/// | `\v` | client version |
/// | `\t` | local time `HH:MM:SS` |
/// | `\?` | skip next character if previous substitution was empty |
/// | `\[` `\]` | non-printing sequence delimiters (stripped) |
/// | `\nnn` | character from 1–3 octal digits |
/// | `\a`, `\e`, `\n`, `\\` | bell, ESC, newline, backslash |
pub fn expand_prompt(template: &str, info: &PromptInfo) -> String {
    let mut out = String::with_capacity(template.len());
    let mut chars = template.chars().peekable();
    let mut last_empty = false;
    let mut in_nonprint = false;
    while let Some(c) = chars.next() {
        if in_nonprint {
            if c == '\\' && chars.peek() == Some(&']') {
                chars.next();
                in_nonprint = false;
            }
            continue;
        }
        if c != '\\' {
            out.push(c);
            last_empty = false;
            continue;
        }
        let Some(next) = chars.next() else {
            out.push('\\');
            break;
        };
        let prev_empty = std::mem::take(&mut last_empty);
        if next == '?' {
            if prev_empty {
                if let Some('\\') = chars.next() {
                    chars.next();
                }
            }
            continue;
        }
        let subst = match next {
            'u' => info.user.clone(),
            'h' => info.host.clone(),
            'p' | 'w' => info.path.clone(),
            'P' | 'W' => basename(&info.path).to_string(),
            's' => info.scheme.clone(),
            '@' => {
                if info.user.is_empty() {
                    info.host.clone()
                } else if info.host.is_empty() {
                    info.user.clone()
                } else {
                    format!("{}@{}", info.user, info.host)
                }
            }
            'U' => info.url.clone(),
            'S' => info.slot.clone(),
            'l' => info.lcwd.clone(),
            'L' => basename(&info.lcwd).to_string(),
            'v' => info.version.clone(),
            't' => Local::now().format("%H:%M:%S").to_string(),
            'a' => "\x07".to_string(),
            'e' => "\x1b".to_string(),
            'n' => "\n".to_string(),
            '\\' => "\\".to_string(),
            '[' => {
                in_nonprint = true;
                String::new()
            }
            ']' => String::new(),
            '0'..='7' => {
                let mut octal = String::from(next);
                for _ in 0..2 {
                    if let Some(d @ '0'..='7') = chars.peek().copied() {
                        octal.push(d);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if let Some(code) = u32::from_str_radix(&octal, 8).ok().filter(|&c| c <= 0xff) {
                    (code as u8 as char).to_string()
                } else {
                    format!("\\{octal}")
                }
            }
            other => {
                out.push('\\');
                out.push(other);
                last_empty = false;
                continue;
            }
        };
        if !matches!(next, '[' | ']') {
            last_empty = subst.is_empty();
        }
        out.push_str(&subst);
    }
    out
}

fn basename(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

/// Render the current `cmd:prompt` for the active session.
pub async fn current_prompt(rt: &Runtime) -> String {
    let template = rt
        .settings()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .string("cmd:prompt");
    let info = PromptInfo::from_runtime(rt).await;
    expand_prompt(&template, &info)
}

/// `(cmd:history-size, cmd:save-rl-history)`.
pub fn history_settings(rt: &Runtime) -> (usize, bool) {
    let shared = rt.settings();
    let s = shared.read().unwrap_or_else(|e| e.into_inner());
    (
        s.int("cmd:history-size").clamp(0, 1_000_000) as usize,
        s.bool("cmd:save-rl-history"),
    )
}

/// rustyline configuration honoring `cmd:history-size`.
pub fn editor_config(rt: &Runtime) -> Config {
    let (max_size, _) = history_settings(rt);
    Config::builder()
        .completion_type(CompletionType::List)
        .completion_show_all_if_ambiguous(true)
        .history_ignore_dups(false)
        .expect("history_ignore_dups always succeeds")
        .max_history_size(max_size)
        .expect("max_history_size always succeeds")
        .build()
}

/// Load plain-line history from `path`, keeping at most `max_size` entries.
/// Both plain files and rustyline `#V2` headers are accepted.
pub fn load_history(path: &Path, max_size: usize) -> Vec<String> {
    if max_size == 0 {
        return Vec::new();
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.starts_with("#V2") {
            continue;
        }
        let entry = unescape_history_line(line);
        if !entry.trim().is_empty() {
            lines.push(entry);
        }
    }
    let keep = lines.len().min(max_size);
    lines.split_off(lines.len() - keep)
}

/// Persist at most `max_size` history lines, creating parent directories.
pub fn save_history(path: &Path, entries: &[String], max_size: usize) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let keep = entries.len().min(max_size);
    let mut text = String::new();
    for line in &entries[entries.len() - keep..] {
        if !line.trim().is_empty() {
            text.push_str(&escape_history_line(line));
            text.push('\n');
        }
    }
    std::fs::write(path, text)
}

fn escape_history_line(line: &str) -> String {
    line.replace('\\', "\\\\").replace('\n', "\\n")
}

fn unescape_history_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Append one command line to the runtime's in-memory history bounded by
/// `cmd:history-size`.
pub fn record_history(rt: &Runtime, line: &str) {
    let (max_size, _) = history_settings(rt);
    if max_size == 0 || line.trim().is_empty() {
        return;
    }
    let mut history = rt.inner.history.lock().unwrap_or_else(|e| e.into_inner());
    if history.last().map(String::as_str) == Some(line) {
        return;
    }
    history.push(line.to_string());
    if history.len() > max_size {
        let excess = history.len() - max_size;
        history.drain(..excess);
    }
}

impl Shell {
    /// Create a shell with all currently implemented commands registered.
    /// Additional bundles can be registered with `shell.registry.register(...)`.
    pub fn new(runtime: Runtime) -> Arc<Self> {
        let registry = CommandRegistry::new();
        registry.register(Arc::new(Builtins));
        registry.register(Arc::new(FsCommands));
        registry.register(Arc::new(XferCommands));
        registry.register(Arc::new(JobsCommands));
        runtime.set_registry(registry.clone());
        runtime.wire_hooks();
        runtime
            .sessions()
            .set_interactive_auth(Arc::new(InteractivePassword));

        let shell = Arc::new(Self { runtime, registry });
        let weak: Weak<Shell> = Arc::downgrade(&shell);
        let executor = Executor::new(ShellExecutor { weak });
        shell.runtime.set_executor(executor);
        shell
    }

    /// Create a shell and load rc files unless `norc` is set (T9.1).
    pub async fn startup(runtime: Runtime, norc: bool) -> Arc<Self> {
        let shell = Self::new(runtime);
        if !norc {
            shell.load_rc().await;
        }
        shell
    }

    /// Load rc scripts in the documented order.
    pub async fn load_rc(&self) {
        load_rc(&self.runtime).await;
    }

    /// Parse and execute a script string, returning its final exit code.
    pub async fn execute_script(&self, text: &str) -> i32 {
        exec::execute_script(&self.runtime, text).await
    }

    /// Expand aliases, resolve the command (including unique prefix
    /// abbreviations) and dispatch it.
    pub async fn dispatch(&self, rt: &Runtime, argv: Vec<String>, opts: ExecOpts) -> CommandResult {
        let expanded = match expand_alias(rt, argv, opts.skip_alias, 0) {
            Ok(argv) => argv,
            Err(e) => {
                let _ = rt.stderr().write_line(&e.to_string());
                return CommandResult::from_error(&e);
            }
        };
        let Some((name, args)) = expanded.split_first() else {
            return CommandResult::ok();
        };
        let command = match self.registry.lookup(name) {
            Ok(cmd) => cmd,
            Err(e) => {
                let _ = rt.stderr().write_line(&e.to_string());
                return CommandResult::from_error(&e);
            }
        };
        if rt
            .settings()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .bool("cmd:trace")
        {
            let _ = rt.stderr().write_line(&format!("+ {}", expanded.join(" ")));
        }
        let mut ctx = CommandCtx {
            runtime: rt.clone(),
            skip_alias: opts.skip_alias,
            alias_depth: 0,
        };
        let result = command.run(&mut ctx, args).await;
        result.emit(&rt.output(), None);
        result
    }

    /// Run the rustyline 19 REPL until EOF or exit (WBS T9.2, T9.5).
    ///
    /// `sigint` / `sigterm` are the flags maintained by `main::install_signals`.
    /// Ctrl-C inside the editor or a SIGINT signal cancels in-flight work,
    /// resets both root cancellation tokens and keeps the REPL alive.
    pub async fn run_repl(&self, sigint: &AtomicBool, sigterm: &AtomicBool) -> ReplOutcome {
        self.runtime.set_repl_mode(true);
        self.runtime.sync_progress();
        let path = history_path();
        let (max_size, _) = history_settings(&self.runtime);
        let entries = load_history(&path, max_size);
        {
            let mut runtime_history = self
                .runtime
                .inner
                .history
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *runtime_history = entries.clone();
        }
        let mut editor = match Editor::with_config(editor_config(&self.runtime)) {
            Ok(e) => e,
            Err(_) => return ReplOutcome::Eof,
        };
        let completer =
            MoftpCompleter::with_handle(self.runtime.clone(), tokio::runtime::Handle::current());
        editor.set_helper(Some(completer));
        for entry in &entries {
            let _ = editor.add_history_entry(entry.as_str());
        }
        let mut repl = Repl {
            editor: Some(editor),
            runtime: self.runtime.clone(),
        };
        let outcome = repl.run(sigint, sigterm).await;
        let (_, save) = history_settings(&self.runtime);
        if save {
            let history = repl
                .runtime
                .inner
                .history
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let _ = save_history(&path, &history, max_size);
        }
        repl.runtime.progress().terminal().set_enabled(false);
        outcome
    }
}

/// Interactive line editor loop with progress suspension and history sync.
struct Repl {
    editor: Option<Editor<MoftpCompleter, DefaultHistory>>,
    runtime: Runtime,
}

impl Repl {
    async fn run(&mut self, sigint: &AtomicBool, sigterm: &AtomicBool) -> ReplOutcome {
        let status = spawn_status_reporter(self.runtime.clone(), self.runtime.progress());
        let outcome = loop {
            if sigterm.load(Ordering::Relaxed) || self.runtime.exit_requested() {
                break ReplOutcome::Exit;
            }
            if sigint.swap(false, Ordering::Relaxed) {
                self.handle_sigint();
            }
            let prompt = current_prompt(&self.runtime).await;
            let progress = self.runtime.progress();
            progress.suspend();
            let editor = self.editor.take().expect("editor present");
            let joined = tokio::task::spawn_blocking(move || {
                let mut editor = editor;
                let result = editor.readline(&prompt);
                (editor, result)
            })
            .await;
            let Ok((editor, result)) = joined else {
                break ReplOutcome::Eof;
            };
            self.editor = Some(editor);
            progress.resume();

            match result {
                Ok(line) => {
                    if !line.trim().is_empty() {
                        if let Some(editor) = self.editor.as_mut() {
                            let _ = editor.add_history_entry(line.as_str());
                        }
                        record_history(&self.runtime, &line);
                        let _ = self.runtime.run_script(&line).await;
                        // `history -c` clears the runtime history; mirror that
                        // into rustyline so cleared lines do not reappear.
                        let empty = self
                            .runtime
                            .inner
                            .history
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .is_empty();
                        if empty {
                            if let Some(editor) = self.editor.as_mut() {
                                let _ = editor.clear_history();
                            }
                        }
                    }
                    if sigint.swap(false, Ordering::Relaxed) {
                        self.handle_sigint();
                    }
                }
                Err(ReadlineError::Interrupted) => self.handle_sigint(),
                Err(ReadlineError::Eof) => break ReplOutcome::Eof,
                Err(_) => break ReplOutcome::Eof,
            }
        };
        if let Some(task) = status {
            task.abort();
        }
        outcome
    }

    /// Ctrl-C in the REPL: cancel active transfers and reset root tokens so
    /// subsequent commands still execute (SPEC §3, T9.2, T11.4).
    fn handle_sigint(&self) {
        let _ = self.runtime.stdout().write_str("^C\n");
        self.runtime.jobs().cancel_all();
        self.runtime.sessions().cancel_all();
        self.runtime.jobs().reset_cancel();
        self.runtime.sessions().reset_cancel();
    }
}

struct ShellExecutor {
    weak: Weak<Shell>,
}

#[async_trait]
impl Exec for ShellExecutor {
    async fn run_argv(&self, rt: Runtime, argv: Vec<String>, opts: ExecOpts) -> CommandResult {
        match self.weak.upgrade() {
            Some(shell) => shell.dispatch(&rt, argv, opts).await,
            None => CommandResult::with_output(1, "shell: executor unavailable"),
        }
    }

    async fn run_script(&self, rt: Runtime, text: String) -> CommandResult {
        let code = match self.weak.upgrade() {
            Some(_) => exec::execute_script(&rt, &text).await,
            None => {
                let _ = rt.stderr().write_line("shell: executor unavailable");
                1
            }
        };
        CommandResult::code(code)
    }
}

/// Utility used by startup / tests to apply `-d` (debug 3).
pub fn apply_debug(rt: &Runtime) -> Result<()> {
    let shared = rt.settings();
    let mut settings = shared.write().unwrap_or_else(|e| e.into_inner());
    settings.set_str("cmd:debug", "3")?;
    drop(settings);
    crate::config::set_debug_level(3);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::IsTerminal;

    fn info() -> PromptInfo {
        PromptInfo {
            user: "alice".into(),
            host: "ftp.example.com".into(),
            path: "/var/www/html".into(),
            scheme: "sftp".into(),
            url: "sftp://alice@ftp.example.com/var/www/html".into(),
            slot: "0".into(),
            lcwd: "/home/alice/project".into(),
            version: "0.1.0".into(),
        }
    }

    #[test]
    fn prompt_expands_core_placeholders() {
        let i = info();
        assert_eq!(
            expand_prompt("\\u@\\h:\\p> ", &i),
            "alice@ftp.example.com:/var/www/html> "
        );
        assert_eq!(
            expand_prompt("\\s \\@ \\U \\v", &i),
            "sftp alice@ftp.example.com sftp://alice@ftp.example.com/var/www/html 0.1.0"
        );
        assert_eq!(expand_prompt("\\P|\\W|\\L|\\S", &i), "html|html|project|0");
        assert_eq!(
            expand_prompt("\\n\\\\\\a\\e\\t", &i),
            format!("\n\\\x07\x1b{}", Local::now().format("%H:%M:%S"))
        );
    }

    #[test]
    fn prompt_octal_nonprinting_and_skip_placeholder() {
        let mut i = info();
        assert_eq!(expand_prompt("\\[\\e[32m\\]hi\\[\\e[0m\\]", &i), "hi");
        assert_eq!(expand_prompt("\\101\\012\\134", &i), "A\n\\");
        assert_eq!(expand_prompt("\\s\\? / \\h", &i), "sftp / ftp.example.com");
        i.scheme.clear();
        assert_eq!(expand_prompt("\\s\\? / \\h", &i), "/ ftp.example.com");
        assert_eq!(expand_prompt("\\s\\?/\\h", &i), "ftp.example.com");
        assert_eq!(expand_prompt("\\u\\?x", &i), "alicex");
    }

    #[test]
    fn history_path_size_and_save_flag() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("history");
        let entries: Vec<String> = (0..12).map(|n| format!("echo {n}")).collect();
        save_history(&path, &entries, 5).unwrap();
        assert!(path.exists());
        assert_eq!(
            load_history(&path, 5),
            vec!["echo 7", "echo 8", "echo 9", "echo 10", "echo 11"]
        );
        assert_eq!(load_history(&path, 2), vec!["echo 10", "echo 11"]);
        assert!(load_history(&path, 0).is_empty());
        // rustyline V2 header and escaped backslashes/newlines.
        std::fs::write(&path, "#V2\necho one\necho a\\\\b\n").unwrap();
        assert_eq!(load_history(&path, 10), vec!["echo one", "echo a\\b"]);
        // Default path honors XDG_DATA_HOME / data_dir.
        assert_eq!(history_path(), crate::config::data_dir().join("history"));
        assert!(history_path().ends_with("moftp/history"));
    }

    #[test]
    fn record_history_bounds_size() {
        let rt = Runtime::default_script();
        rt.settings()
            .write()
            .unwrap()
            .set_str("cmd:history-size", "3")
            .unwrap();
        for cmd in ["echo 1", "echo 2", "echo 3", "echo 4"] {
            record_history(&rt, cmd);
        }
        let history = rt.inner.history.lock().unwrap().clone();
        assert_eq!(history, vec!["echo 2", "echo 3", "echo 4"]);
        let (size, save) = history_settings(&rt);
        assert_eq!(size, 3);
        assert!(save);
        rt.settings()
            .write()
            .unwrap()
            .set_str("cmd:save-rl-history", "no")
            .unwrap();
        assert!(!history_settings(&rt).1);
    }

    #[test]
    fn editor_config_uses_history_size_and_list_completion() {
        let rt = Runtime::default_script();
        rt.settings()
            .write()
            .unwrap()
            .set_str("cmd:history-size", "17")
            .unwrap();
        let cfg = editor_config(&rt);
        assert_eq!(cfg.max_history_size(), 17);
        assert_eq!(cfg.completion_type(), CompletionType::List);
    }

    #[test]
    fn no_ansi_progress_when_not_a_tty() {
        assert!(!std::io::stdout().is_terminal());
        assert!(!crate::progress::DynamicProgress::new(true).is_enabled());
    }
}
