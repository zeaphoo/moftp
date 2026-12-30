//! Shell built-in commands (WBS T8.5).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use globset::GlobBuilder;
use moftp_core::error::Error;
use moftp_core::path::split_words;
use moftp_transfer::jobs::ExitPolicy;
use tokio::io::AsyncReadExt;
use tokio::process::Command as TokioCommand;
use walkdir::WalkDir;

use crate::commands::{Command, CommandCtx, CommandResult, ExecOpts};
use crate::lang::ast::quote_word;

/// Bundle of all built-ins; `registry.register(Arc::new(Builtins))` registers
/// each member command.
pub struct Builtins;

#[async_trait]
impl Command for Builtins {
    fn name(&self) -> &'static str {
        "builtins"
    }

    fn help(&self) -> &'static str {
        "builtins - shell built-in commands"
    }

    async fn run(&self, _ctx: &mut CommandCtx, _args: &[String]) -> CommandResult {
        CommandResult::code(2)
    }

    fn subcommands(&self) -> Vec<Arc<dyn Command>> {
        vec![
            Arc::new(Alias),
            Arc::new(Unalias),
            Arc::new(CommandBuiltin),
            Arc::new(Eval),
            Arc::new(Source),
            Arc::new(Glob),
            Arc::new(Echo),
            Arc::new(Sleep),
            Arc::new(Exit),
            Arc::new(History),
            Arc::new(Version),
            Arc::new(Help),
            Arc::new(Set),
            Arc::new(Unset),
        ]
    }
}

fn error_result(e: &Error) -> CommandResult {
    CommandResult::code(e.code())
}

// ---------------------------------------------------------------------------
// alias / unalias / command
// ---------------------------------------------------------------------------

pub struct Alias;

#[async_trait]
impl Command for Alias {
    fn name(&self) -> &'static str {
        "alias"
    }

    fn help(&self) -> &'static str {
        "alias [<name> [<value>]] - define, undefine or list command aliases"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let map = ctx.aliases();
        let mut aliases = map.write().unwrap_or_else(|e| e.into_inner());
        match args.len() {
            0 => {
                let mut lines: Vec<String> = aliases
                    .iter()
                    .map(|(name, words)| {
                        format!(
                            "alias {name} {}",
                            words
                                .iter()
                                .map(|w| quote_word(w))
                                .collect::<Vec<_>>()
                                .join(" ")
                        )
                    })
                    .collect();
                lines.sort();
                CommandResult::with_output(0, lines.join("\n"))
            }
            1 => match aliases.remove(&args[0]) {
                Some(_) => CommandResult::ok(),
                None => CommandResult::with_output(1, format!("alias: {}: not found", args[0])),
            },
            _ => {
                let joined = args[1..].join(" ");
                match split_words(&joined) {
                    Ok(words) if !words.is_empty() => {
                        aliases.insert(args[0].clone(), words);
                        CommandResult::ok()
                    }
                    Ok(_) => CommandResult::code(2),
                    Err(e) => CommandResult::with_output(2, format!("alias: {e}")),
                }
            }
        }
    }
}

pub struct Unalias;

#[async_trait]
impl Command for Unalias {
    fn name(&self) -> &'static str {
        "unalias"
    }

    fn help(&self) -> &'static str {
        "unalias [-a] <name>... - remove command aliases"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let map = ctx.aliases();
        let mut aliases = map.write().unwrap_or_else(|e| e.into_inner());
        if args.iter().any(|a| a == "-a" || a == "--all") {
            aliases.clear();
            return CommandResult::ok();
        }
        if args.is_empty() {
            return CommandResult::with_output(2, "unalias: missing alias name");
        }
        let mut code = 0;
        for name in args {
            if aliases.remove(name).is_none() {
                let _ = ctx
                    .stderr()
                    .write_line(&format!("unalias: {name}: not found"));
                code = 1;
            }
        }
        CommandResult::code(code)
    }
}

pub struct CommandBuiltin;

#[async_trait]
impl Command for CommandBuiltin {
    fn name(&self) -> &'static str {
        "command"
    }

    fn help(&self) -> &'static str {
        "command <cmd> [args...] - execute a command without alias expansion"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        if args.is_empty() {
            return CommandResult::with_output(2, "command: missing command name");
        }
        let opts = ExecOpts { skip_alias: true };
        ctx.run_argv(args.to_vec(), opts).await
    }
}

// ---------------------------------------------------------------------------
// eval / source
// ---------------------------------------------------------------------------

pub struct Eval;

#[async_trait]
impl Command for Eval {
    fn name(&self) -> &'static str {
        "eval"
    }

    fn help(&self) -> &'static str {
        "eval [-f format] [args...] - evaluate arguments as a command (format uses $0..$9, $@)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let (format, rest): (Option<&str>, &[String]) = match args.first().map(String::as_str) {
            Some("-f") => {
                if args.len() < 3 {
                    return CommandResult::with_output(
                        2,
                        "eval: -f requires a format and arguments",
                    );
                }
                (Some(args[1].as_str()), &args[2..])
            }
            _ => (None, args),
        };
        let text = match format {
            Some(fmt) => format_eval(fmt, rest),
            None => rest
                .iter()
                .map(|w| quote_word(w))
                .collect::<Vec<_>>()
                .join(" "),
        };
        if text.trim().is_empty() {
            return CommandResult::ok();
        }
        ctx.run_script(&text).await
    }
}

/// Expand lftp `eval -f` placeholders `$0`..`$9` and `$@`.
fn format_eval(fmt: &str, args: &[String]) -> String {
    let mut out = String::new();
    let mut chars = fmt.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('@') => {
                chars.next();
                out.push_str(
                    &args
                        .iter()
                        .map(|w| quote_word(w))
                        .collect::<Vec<_>>()
                        .join(" "),
                );
            }
            Some(d @ '0'..='9') => {
                chars.next();
                if let Some(arg) = args.get((d as u8 - b'0') as usize) {
                    out.push_str(&quote_word(arg));
                }
            }
            _ => out.push('$'),
        }
    }
    out
}

pub struct Source;

#[async_trait]
impl Command for Source {
    fn name(&self) -> &'static str {
        "source"
    }

    fn help(&self) -> &'static str {
        "source <file> | -e <command> - execute commands from a file or external command"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        if args.is_empty() {
            return CommandResult::with_output(2, "source: missing file or -e command");
        }
        let text = if args[0] == "-e" {
            let cmd = args[1..].join(" ");
            if cmd.trim().is_empty() {
                return CommandResult::with_output(2, "source: -e requires a command");
            }
            let output = match TokioCommand::new("/bin/sh")
                .arg("-c")
                .arg(&cmd)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .await
            {
                Ok(out) => {
                    if !out.status.success() {
                        let err = String::from_utf8_lossy(&out.stderr);
                        return CommandResult::with_output(
                            1,
                            format!("source: external command failed: {}", err.trim()),
                        );
                    }
                    String::from_utf8_lossy(&out.stdout).into_owned()
                }
                Err(e) => return CommandResult::with_output(1, format!("source: {e}")),
            };
            output
        } else if args[0] == "-" {
            let mut buf = String::new();
            if let Err(e) = tokio::io::stdin().read_to_string(&mut buf).await {
                return CommandResult::with_output(1, format!("source: {e}"));
            }
            buf
        } else {
            let path = moftp_core::path::expand_tilde(&args[0]);
            match tokio::fs::read_to_string(&path).await {
                Ok(content) => content,
                Err(e) => {
                    return CommandResult::with_output(
                        1,
                        format!("source: {}: {e}", path.display()),
                    )
                }
            }
        };
        let result = ctx.run_script(&text).await;
        CommandResult::code(result.code)
    }
}

// ---------------------------------------------------------------------------
// glob
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum GlobKind {
    File,
    Dir,
    All,
}

pub struct Glob;

#[async_trait]
impl Command for Glob {
    fn name(&self) -> &'static str {
        "glob"
    }

    fn help(&self) -> &'static str {
        "glob [-f|-d|-a|--exist|--not-exist] [cmd] patterns - expand local wildcards and run cmd"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let mut kind = GlobKind::File;
        let mut mode = None::<bool>; // Some(true) = --exist, Some(false) = --not-exist

        let mut idx = 0;
        while idx < args.len() {
            match args[idx].as_str() {
                "-f" => kind = GlobKind::File,
                "-d" => kind = GlobKind::Dir,
                "-a" => kind = GlobKind::All,
                "--exist" => mode = Some(true),
                "--not-exist" => mode = Some(false),
                other if other.starts_with('-') => {
                    return CommandResult::with_output(
                        2,
                        format!("glob: unknown option '{other}'"),
                    );
                }
                _ => break,
            }
            idx += 1;
        }
        let rest = &args[idx..];
        if rest.is_empty() {
            return CommandResult::with_output(2, "glob: missing pattern");
        }

        // With --exist / --not-exist no command is given: all args are patterns.
        let (cmd, patterns): (Option<&str>, &[String]) = match mode {
            Some(_) => (None, rest),
            None => {
                let looks_like_command = ctx.registry().get(&rest[0]).is_some()
                    || ctx
                        .aliases()
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains_key(&rest[0]);
                if looks_like_command || rest.len() > 1 {
                    (Some(rest[0].as_str()), &rest[1..])
                } else {
                    // Single non-command argument: expand and print matches.
                    (None, rest)
                }
            }
        };
        if cmd.is_some() && patterns.is_empty() {
            return CommandResult::with_output(2, "glob: missing pattern");
        }

        let matches = expand_local_glob(patterns, kind);
        if let Some(expect_exists) = mode {
            let ok = matches.is_empty() != expect_exists;
            return CommandResult::code(i32::from(!ok));
        }

        match cmd {
            Some(command) => {
                if matches.is_empty() {
                    if ctx
                        .settings()
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .bool("cmd:nullglob")
                    {
                        return CommandResult::ok();
                    }
                    return CommandResult::with_output(1, "glob: No such file");
                }
                let mut argv = vec![command.to_string()];
                argv.extend(matches);
                ctx.run_argv(argv, ExecOpts::default()).await
            }
            None => {
                let _ = ctx.stdout().write_str(&matches.join("\n"));
                if !matches.is_empty() {
                    let _ = ctx.stdout().write_str("\n");
                }
                CommandResult::ok()
            }
        }
    }
}

fn glob_compiler(pattern: &str) -> Option<globset::GlobMatcher> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .case_insensitive(false)
        .build()
        .ok()
        .map(|g| g.compile_matcher())
}

fn has_meta(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

/// Expand glob patterns against the local filesystem, sorted and de-duplicated.
/// Single-component patterns scan only one directory; multi-component patterns
/// walk from the longest literal directory prefix with a bounded depth.
fn expand_local_glob(patterns: &[String], kind: GlobKind) -> Vec<String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut found = Vec::new();
    for pattern in patterns {
        let Some(matcher) = glob_compiler(pattern) else {
            continue;
        };
        let absolute = Path::new(pattern).is_absolute();
        if !pattern.contains('/') {
            for entry in std::fs::read_dir(&cwd).into_iter().flatten().flatten() {
                let ft = entry.file_type();
                let keep = match kind {
                    GlobKind::File => ft.is_ok_and(|t| t.is_file()),
                    GlobKind::Dir => ft.is_ok_and(|t| t.is_dir()),
                    GlobKind::All => true,
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if keep && matcher.is_match(&name) && !found.contains(&name) {
                    found.push(name);
                }
            }
            continue;
        }

        // Longest literal directory prefix before the first metacharacter.
        let segments: Vec<&str> = pattern.split('/').collect();
        let mut literal = PathBuf::new();
        let mut rest = 0;
        for seg in &segments {
            if has_meta(seg) {
                break;
            }
            literal.push(seg);
            rest += 1;
        }
        let base = if absolute {
            if literal.as_os_str().is_empty() {
                PathBuf::from("/")
            } else {
                literal
            }
        } else {
            cwd.join(literal)
        };
        if !base.is_dir() {
            continue;
        }
        let max_depth = if pattern.contains("**") {
            32
        } else {
            (segments.len() - rest + 2).max(2)
        };
        for entry in WalkDir::new(&base)
            .max_depth(max_depth)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let ft = entry.file_type();
            let keep = match kind {
                GlobKind::File => ft.is_file(),
                GlobKind::Dir => ft.is_dir(),
                GlobKind::All => true,
            };
            if !keep {
                continue;
            }
            let candidate = if absolute {
                entry.path().to_string_lossy().into_owned()
            } else {
                entry
                    .path()
                    .strip_prefix(&cwd)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .into_owned()
            };
            if matcher.is_match(&candidate) && !found.contains(&candidate) {
                found.push(candidate);
            }
        }
    }
    found.sort();
    found
}

// ---------------------------------------------------------------------------
// echo / sleep / exit / history / version / help / set / unset
// ---------------------------------------------------------------------------

pub struct Echo;

#[async_trait]
impl Command for Echo {
    fn name(&self) -> &'static str {
        "echo"
    }

    fn help(&self) -> &'static str {
        "echo [-n] [args...] - print arguments"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let (no_newline, rest) = match args.first().map(String::as_str) {
            Some("-n") => (true, &args[1..]),
            _ => (false, args),
        };
        let text = rest.join(" ");
        if no_newline {
            let _ = ctx.stdout().write_str(&text);
        } else {
            let _ = ctx.stdout().write_line(&text);
        }
        CommandResult::ok()
    }
}

pub struct Sleep;

#[async_trait]
impl Command for Sleep {
    fn name(&self) -> &'static str {
        "sleep"
    }

    fn help(&self) -> &'static str {
        "sleep <time>[unit] - pause execution (units: s, m, h, d, ms)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let Some(spec) = args.first() else {
            return CommandResult::with_output(2, "sleep: missing time argument");
        };
        let dur = match parse_sleep(spec) {
            Some(d) => d,
            None => return CommandResult::with_output(2, format!("sleep: invalid time '{spec}'")),
        };
        let cancel = ctx.cancel_token();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => CommandResult::code(130),
            _ = tokio::time::sleep(dur) => CommandResult::ok(),
        }
    }
}

fn parse_sleep(spec: &str) -> Option<Duration> {
    let spec = spec.trim().to_ascii_lowercase();
    let (num, unit) = if let Some(s) = spec.strip_suffix("ms") {
        (s, 0.001)
    } else if let Some(s) = spec.strip_suffix('d') {
        (s, 86400.0)
    } else if let Some(s) = spec.strip_suffix('h') {
        (s, 3600.0)
    } else if let Some(s) = spec.strip_suffix('m') {
        (s, 60.0)
    } else if let Some(s) = spec.strip_suffix('s') {
        (s, 1.0)
    } else {
        (spec.as_str(), 1.0)
    };
    let n: f64 = num.parse().ok()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(n * unit).ok()
}

pub struct Exit;

#[async_trait]
impl Command for Exit {
    fn name(&self) -> &'static str {
        "exit"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["bye"]
    }

    fn help(&self) -> &'static str {
        "exit [bg|top|parent|kill] [code] - exit the shell (code defaults to last exit code)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let mut policy_arg: Option<&str> = None;
        let mut code: Option<i32> = None;
        for arg in args {
            if let Ok(n) = arg.parse::<i32>() {
                if code.is_some() {
                    return CommandResult::with_output(2, "exit: duplicate exit code");
                }
                code = Some(n);
            } else if policy_arg.is_none() {
                policy_arg = Some(arg.as_str());
            } else {
                return CommandResult::with_output(2, format!("exit: invalid argument '{arg}'"));
            }
        }
        let jobs = ctx.jobs();
        if let Some(arg) = policy_arg {
            if let Err(e) = jobs.suspend_exit_policy(Some(arg)) {
                return error_result(&e);
            }
        }
        let policy = jobs.exit_policy();
        // Fire `cmd:at-exit` / `cmd:at-background` / `cmd:at-exit-*` via the
        // interpreter before tearing anything down (B1.1). Guards prevent
        // hooks containing `exit` from recursing.
        ctx.runtime.fire_exit_hooks(policy).await;
        match policy {
            ExitPolicy::Wait => {
                // B4.2: on non-kill exit, automatically start stopped queues
                // and drain them before returning.
                ctx.queue().start_all();
                if jobs.active_count() > 0 || ctx.queue().has_pending() {
                    let _ = ctx.queue().wait_idle(Duration::from_secs(30)).await;
                    let _ = jobs.wait(None).await;
                }
            }
            ExitPolicy::Background => {
                // B4.1: do not wait and do not cancel; main's finalization
                // detaches the remaining jobs and queues in this process.
            }
            ExitPolicy::Kill => {
                ctx.queue().cancel_all();
                jobs.shutdown_with(ExitPolicy::Kill).await;
            }
        }
        let code = code.unwrap_or_else(|| ctx.last_exit_code());
        ctx.request_exit(code);
        CommandResult::code(code)
    }
}

pub struct History;

#[async_trait]
impl Command for History {
    fn name(&self) -> &'static str {
        "history"
    }

    fn help(&self) -> &'static str {
        "history [-c] [count] - show or clear command history (REPL integration in T9.2)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let mut history = ctx
            .runtime
            .inner
            .history
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if args.iter().any(|a| a == "-c" || a == "clear") {
            history.clear();
            return CommandResult::ok();
        }
        let count = args.first().and_then(|a| a.parse::<usize>().ok());
        let lines: Vec<String> = history
            .iter()
            .enumerate()
            .skip_while(|(i, _)| count.is_some_and(|n| history.len().saturating_sub(*i) > n))
            .map(|(i, entry)| format!("{:>5}  {}", i + 1, entry))
            .collect();
        CommandResult::with_output(0, lines.join("\n"))
    }
}

pub struct Version;

#[async_trait]
impl Command for Version {
    fn name(&self) -> &'static str {
        "version"
    }

    fn help(&self) -> &'static str {
        "version - print moftp version"
    }

    async fn run(&self, _ctx: &mut CommandCtx, _args: &[String]) -> CommandResult {
        CommandResult::with_output(
            0,
            format!("moftp {} (FTP/FTPS/SFTP)", env!("CARGO_PKG_VERSION")),
        )
    }
}

pub struct Help;

#[async_trait]
impl Command for Help {
    fn name(&self) -> &'static str {
        "help"
    }

    fn help(&self) -> &'static str {
        "help [cmd] - list commands or show help for cmd"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        match ctx.registry().help(args.first().map(String::as_str)) {
            Ok(text) => CommandResult::with_output(0, text),
            Err(e) => error_result(&e),
        }
    }
}

pub struct Set;

#[async_trait]
impl Command for Set {
    fn name(&self) -> &'static str {
        "set"
    }

    fn help(&self) -> &'static str {
        "set [-a|-d] [key [value]] - display or modify settings"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let result = {
            let shared = ctx.settings();
            let mut settings = shared.write().unwrap_or_else(|e| e.into_inner());
            settings.apply_set(args)
        };
        match result {
            Ok(out) => {
                ctx.runtime.sync_managers();
                match out {
                    Some(text) => CommandResult::with_output(0, text),
                    None => CommandResult::ok(),
                }
            }
            Err(e) => {
                let _ = ctx.stderr().write_line(&e.to_string());
                CommandResult::code(e.code())
            }
        }
    }
}

pub struct Unset;

#[async_trait]
impl Command for Unset {
    fn name(&self) -> &'static str {
        "unset"
    }

    fn help(&self) -> &'static str {
        "unset <key>... - restore settings to their defaults"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        if args.is_empty() {
            return CommandResult::with_output(2, "unset: missing variable name");
        }
        let shared = ctx.settings();
        let mut settings = shared.write().unwrap_or_else(|e| e.into_inner());
        for key in args {
            if let Err(e) = settings.unset(key) {
                let _ = ctx.stderr().write_line(&e.to_string());
                return CommandResult::code(e.code());
            }
        }
        drop(settings);
        ctx.runtime.sync_managers();
        CommandResult::ok()
    }
}
