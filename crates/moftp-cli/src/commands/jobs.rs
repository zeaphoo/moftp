//! Job control, per-site queues and scheduled commands (WBS T7.2–T7.4;
//! SPEC §4.2, §6).
//!
//! Every submitted command captures the submitting runtime's cwd, local cwd,
//! session slot, alias table, registry and interpreter handle so later `cd` /
//! `lcd` / `slot` changes in the interactive shell do not affect it.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use moftp_core::error::{Error, Result};
use moftp_transfer::jobs::job_exec;
use moftp_transfer::ops::common::link_cancel;
use moftp_transfer::session::Session as RemoteSession;

use crate::commands::{
    report_error, Command, CommandCtx, CommandResult, ListCache, Runtime, RuntimeState,
};
use crate::complete::CompletionCache;

/// Bundle registered with the command registry (`Shell::new`).
pub struct JobsCommands;

#[async_trait]
impl Command for JobsCommands {
    fn name(&self) -> &'static str {
        "jobs"
    }

    fn help(&self) -> &'static str {
        "jobs - background job and queue control commands"
    }

    async fn run(&self, _ctx: &mut CommandCtx, _args: &[String]) -> CommandResult {
        CommandResult::code(2)
    }

    fn subcommands(&self) -> Vec<Arc<dyn Command>> {
        vec![
            Arc::new(Jobs),
            Arc::new(Wait),
            Arc::new(Fg),
            Arc::new(Kill),
            Arc::new(Queue),
            Arc::new(Start),
            Arc::new(Stop),
            Arc::new(Bg),
            Arc::new(At),
            Arc::new(Repeat),
        ]
    }
}

// ---------------------------------------------------------------------------
// Captured submission context
// ---------------------------------------------------------------------------

/// Create a child runtime that snapshots the current session's cwd, lcwd and
/// slot into an isolated `SessionManager::scoped`, while sharing jobs, queues,
/// settings, registry, aliases and the shell interpreter handle.
pub async fn captured_runtime(rt: &Runtime) -> Runtime {
    let Ok(session) = rt.sessions().current() else {
        return rt.child();
    };
    let cwd = session.cwd.read().await.clone();
    let lcwd = session.lcwd.read().await.clone();
    let snapshot = Arc::new(RemoteSession::new(
        session.url.clone(),
        Arc::clone(&session.fs),
        cwd,
        lcwd,
    ));
    let scoped = rt.sessions().scoped(snapshot);
    let base = rt.child();
    base.set_interactive(false);
    Runtime {
        inner: Arc::new(RuntimeState {
            sessions: scoped,
            jobs: base.jobs(),
            queue: base.queue(),
            scheduler: base.scheduler(),
            aliases: base.aliases(),
            registry: RwLock::new(base.registry()),
            output: base.output(),
            interactive: AtomicBool::new(false),
            last_exit_code: AtomicI32::new(base.last_exit_code()),
            exit_requested: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
            history: Mutex::new(Vec::new()),
            executor: RwLock::new(base.executor()),
            startup_overrides: Mutex::new(base.startup_overrides()),
            last_job_id: AtomicUsize::new(0),
            last_open_target: Mutex::new(base.last_open_target()),
            list_cache: Mutex::new(ListCache::default()),
            completion_cache: Mutex::new(CompletionCache::default()),
            progress: RwLock::new(base.progress()),
            repl_mode: AtomicBool::new(false),
            pipe_stdin: Mutex::new(None),
            hook_active: Arc::clone(&base.inner.hook_active),
            fired_hooks: Arc::clone(&base.inner.fired_hooks),
        }),
    }
}

/// Build a `JobExec` body that runs `text` in `child`, linking the job's
/// cancellation token to the child session manager so `kill <id>` aborts
/// in-flight transfers spawned by this job.
pub fn captured_exec(child: Runtime, text: String) -> moftp_transfer::jobs::JobExec {
    job_exec(move |token| {
        let child = child.clone();
        let text = text.clone();
        async move {
            let _link = link_cancel(token.clone(), child.sessions().cancel_token());
            tokio::select! {
                biased;
                _ = token.cancelled() => Ok(130),
                result = child.run_script(&text) => Ok(result.code),
            }
        }
    })
}

/// Submit `text` as a background job using a captured runtime snapshot.
pub async fn submit_captured(rt: &Runtime, label: String, text: String) -> Result<usize> {
    let child = captured_runtime(rt).await;
    let exec = captured_exec(child, text);
    let id = rt.jobs().submit(label, exec);
    rt.set_last_job_id(id);
    Ok(id)
}

fn current_site_key(ctx: &CommandCtx) -> String {
    ctx.sessions()
        .current()
        .map(|s| s.url.key())
        .unwrap_or_else(|_| "file://".to_string())
}

fn fail(ctx: &CommandCtx, e: &Error) -> CommandResult {
    report_error(ctx, e)
}

fn fail_msg(ctx: &CommandCtx, code: i32, msg: impl AsRef<str>) -> CommandResult {
    let _ = ctx.stderr().write_line(msg.as_ref());
    CommandResult::code(code)
}

fn parse_secs(raw: &str) -> Result<Duration> {
    let raw = raw.trim().to_ascii_lowercase();
    let (num, mult) = if let Some(n) = raw.strip_suffix("ms") {
        (n, 0.001)
    } else if let Some(n) = raw.strip_suffix('m') {
        (n, 60.0)
    } else if let Some(n) = raw.strip_suffix('h') {
        (n, 3600.0)
    } else if let Some(n) = raw.strip_suffix('s') {
        (n, 1.0)
    } else {
        (raw.as_str(), 1.0)
    };
    let value: f64 = num
        .parse()
        .map_err(|_| Error::Command(format!("invalid duration '{raw}'")))?;
    if !value.is_finite() || value < 0.0 {
        return Err(Error::Command(format!("invalid duration '{raw}'")));
    }
    Duration::try_from_secs_f64(value * mult)
        .map_err(|_| Error::Command(format!("invalid duration '{raw}'")))
}

// ---------------------------------------------------------------------------
// jobs / wait / fg / kill
// ---------------------------------------------------------------------------

pub struct Jobs;

#[async_trait]
impl Command for Jobs {
    fn name(&self) -> &'static str {
        "jobs"
    }

    fn help(&self) -> &'static str {
        "jobs [-l] [id...] - list background jobs"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let mut long = false;
        let mut ids = Vec::new();
        for arg in args {
            if arg == "-l" || arg == "--long" {
                long = true;
            } else if let Ok(id) = arg.parse::<usize>() {
                ids.push(id);
            } else {
                return fail_msg(ctx, 2, format!("jobs: invalid argument '{arg}'"));
            }
        }
        let _ = long; // SPEC §4.2 format is used for both short and long listings.
        for info in ctx.jobs().jobs() {
            if !ids.is_empty() && !ids.contains(&info.id) {
                continue;
            }
            ctx.output_line(&info.display());
        }
        CommandResult::ok()
    }
}

pub struct Wait;

#[async_trait]
impl Command for Wait {
    fn name(&self) -> &'static str {
        "wait"
    }

    fn help(&self) -> &'static str {
        "wait [id] - wait for one or all active jobs and return its exit code"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let id = match args.first() {
            None => None,
            Some(raw) => match raw.parse::<usize>() {
                Ok(n) => Some(n),
                Err(_) => return fail_msg(ctx, 2, format!("wait: invalid job id '{raw}'")),
            },
        };
        if id.is_none() {
            // Queue workers submit jobs asynchronously; wait for started
            // queues to drain before checking active jobs (SPEC §6.1/§6.2).
            let _ = ctx.queue().wait_idle(Duration::from_secs(30)).await;
        }
        match ctx.jobs().wait(id).await {
            Ok(code) => CommandResult::code(code),
            Err(e) => fail(ctx, &e),
        }
    }
}

pub struct Fg;

#[async_trait]
impl Command for Fg {
    fn name(&self) -> &'static str {
        "fg"
    }

    fn help(&self) -> &'static str {
        "fg [id] - bring a job to the foreground (wait and return its exit code)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let id = match args.first() {
            Some(raw) => match raw.parse::<usize>() {
                Ok(n) => Some(n),
                Err(_) => return fail_msg(ctx, 2, format!("fg: invalid job id '{raw}'")),
            },
            None => {
                let last = ctx.runtime.last_job_id();
                (last > 0).then_some(last)
            }
        };
        match ctx.jobs().wait(id).await {
            Ok(code) => CommandResult::code(code),
            Err(e) => fail(ctx, &e),
        }
    }
}

pub struct Kill;

#[async_trait]
impl Command for Kill {
    fn name(&self) -> &'static str {
        "kill"
    }

    fn help(&self) -> &'static str {
        "kill <id|all> - cancel and clean up background jobs"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let selector = match args.first() {
            Some(s) if !s.starts_with('-') => args.join(" "),
            _ => return fail_msg(ctx, 2, "kill: expected <id>|all"),
        };
        let count = ctx.jobs().kill(&selector).await;
        if count == 0 {
            return fail_msg(
                ctx,
                1,
                format!("kill: no matching active job for '{selector}'"),
            );
        }
        CommandResult::ok()
    }
}

// ---------------------------------------------------------------------------
// queue / start / stop
// ---------------------------------------------------------------------------

pub struct Queue;

#[async_trait]
impl Command for Queue {
    fn name(&self) -> &'static str {
        "queue"
    }

    fn help(&self) -> &'static str {
        "queue [<cmd>|-n idx <cmd>|-d [sel]|-m <sel> [dest]|stop|start] - per-site serial queue"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let site = current_site_key(ctx);
        let queue = ctx.queue();
        if args.is_empty() {
            ctx.output_line(&queue.status(&site));
            return CommandResult::ok();
        }
        match args[0].as_str() {
            "stop" => {
                queue.stop(&site);
                return CommandResult::ok();
            }
            "start" => {
                queue.start(&site);
                return CommandResult::ok();
            }
            "-d" | "--delete" => {
                let selector = args.get(1).map(String::as_str).unwrap_or("");
                queue.delete(&site, selector);
                return CommandResult::ok();
            }
            "-m" | "--move" => {
                let Some(selector) = args.get(1) else {
                    return fail_msg(ctx, 2, "queue -m: missing selector");
                };
                let dest = match args.get(2) {
                    Some(raw) => match raw.parse::<usize>() {
                        Ok(n) if n > 0 => Some(n),
                        _ => return fail_msg(ctx, 2, format!("queue -m: invalid dest '{raw}'")),
                    },
                    None => None,
                };
                queue.move_item(&site, selector, dest);
                return CommandResult::ok();
            }
            "-n" => {
                let Some(raw) = args.get(1) else {
                    return fail_msg(ctx, 2, "queue -n: missing index");
                };
                let Ok(idx) = raw.parse::<usize>() else {
                    return fail_msg(ctx, 2, format!("queue -n: invalid index '{raw}'"));
                };
                if args.len() < 3 {
                    return fail_msg(ctx, 2, "queue -n: missing command");
                }
                return enqueue_command(ctx, &site, args[2..].join(" "), Some(idx)).await;
            }
            _ => {}
        }
        enqueue_command(ctx, &site, args.join(" "), None).await
    }
}

async fn enqueue_command(
    ctx: &CommandCtx,
    site: &str,
    text: String,
    insert_before: Option<usize>,
) -> CommandResult {
    let child = captured_runtime(&ctx.runtime).await;
    let queue = ctx.queue();
    queue.enqueue(
        site.to_string(),
        text.clone(),
        captured_exec(child, text),
        insert_before,
    );
    CommandResult::ok()
}

pub struct Start;

#[async_trait]
impl Command for Start {
    fn name(&self) -> &'static str {
        "start"
    }

    fn help(&self) -> &'static str {
        "start [site] - start the (site's) command queue"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let site = args
            .first()
            .cloned()
            .unwrap_or_else(|| current_site_key(ctx));
        ctx.queue().start(&site);
        CommandResult::ok()
    }
}

pub struct Stop;

#[async_trait]
impl Command for Stop {
    fn name(&self) -> &'static str {
        "stop"
    }

    fn help(&self) -> &'static str {
        "stop [site] - stop the (site's) command queue"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let site = args
            .first()
            .cloned()
            .unwrap_or_else(|| current_site_key(ctx));
        ctx.queue().stop(&site);
        CommandResult::ok()
    }
}

// ---------------------------------------------------------------------------
// bg / at / repeat
// ---------------------------------------------------------------------------

pub struct Bg;

#[async_trait]
impl Command for Bg {
    fn name(&self) -> &'static str {
        "bg"
    }

    fn help(&self) -> &'static str {
        "bg [<command>] - submit a command to the background"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        if args.is_empty() {
            let id = ctx.runtime.last_job_id();
            if id > 0 {
                ctx.output_line(&format!("[{id}] background jobs running"));
            }
            return CommandResult::ok();
        }
        let text = args.join(" ");
        match submit_captured(&ctx.runtime, text.clone(), text.clone()).await {
            Ok(id) => {
                ctx.output_line(&format!("[{id}] {text}"));
                CommandResult::ok()
            }
            Err(e) => fail(ctx, &e),
        }
    }
}

pub struct At;

#[async_trait]
impl Command for At {
    fn name(&self) -> &'static str {
        "at"
    }

    fn help(&self) -> &'static str {
        "at <time> -- <command> - schedule a command once (HH:MM, now+5m, tomorrow, week ago, <file>)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let Some(sep) = args.iter().position(|a| a == "--") else {
            return fail_msg(ctx, 2, "at: expected <time> -- <command>");
        };
        if sep == 0 || sep + 1 >= args.len() {
            return fail_msg(ctx, 2, "at: expected <time> -- <command>");
        }
        let time = args[..sep].join(" ");
        let text = args[sep + 1..].join(" ");
        let child = captured_runtime(&ctx.runtime).await;
        let exec = captured_exec(child, text.clone());
        let id = match ctx.scheduler().at(&time, exec) {
            Ok(id) => id,
            Err(e) => return fail(ctx, &e),
        };
        ctx.runtime.set_last_job_id(id);
        ctx.output_line(&format!("[{id}] at {time} -- {text}"));
        CommandResult::ok()
    }
}

pub struct Repeat;

#[async_trait]
impl Command for Repeat {
    fn name(&self) -> &'static str {
        "repeat"
    }

    fn help(&self) -> &'static str {
        "repeat [-d delay] [-c count] [interval] <command> - run a command periodically"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let mut delay = Duration::ZERO;
        let mut count: Option<usize> = None;
        let mut interval: Option<Duration> = None;
        let mut i = 0usize;
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "-d" || arg == "--delay" {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| Error::Command("repeat -d: missing delay".into()));
                delay = match raw {
                    Ok(v) => match parse_secs(v) {
                        Ok(d) => d,
                        Err(e) => return fail(ctx, &e),
                    },
                    Err(e) => return fail(ctx, &e),
                };
                i += 1;
            } else if arg == "-c" || arg == "--count" {
                i += 1;
                let Some(raw) = args.get(i) else {
                    return fail_msg(ctx, 2, "repeat -c: missing count");
                };
                match raw.parse::<usize>() {
                    Ok(n) if n > 0 => count = Some(n),
                    _ => return fail_msg(ctx, 2, format!("repeat -c: invalid count '{raw}'")),
                }
                i += 1;
            } else {
                break;
            }
        }
        if i < args.len() {
            if let Ok(d) = parse_secs(&args[i]) {
                interval = Some(d.max(Duration::from_millis(1)));
                i += 1;
            }
        }
        if i >= args.len() {
            return fail_msg(ctx, 2, "repeat: missing command");
        }
        let interval = interval.unwrap_or(Duration::from_secs(1));
        let text = args[i..].join(" ");
        let child = captured_runtime(&ctx.runtime).await;
        let exec = captured_exec(child, text.clone());
        let id = ctx
            .scheduler()
            .repeat_with_count(delay, interval, count, exec);
        ctx.runtime.set_last_job_id(id);
        ctx.output_line(&format!("[{id}] repeat {text}"));
        CommandResult::ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_parsing() {
        assert_eq!(parse_secs("0.1").unwrap(), Duration::from_millis(100));
        assert_eq!(parse_secs("1s").unwrap(), Duration::from_secs(1));
        assert_eq!(parse_secs("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_secs("500ms").unwrap(), Duration::from_millis(500));
        assert!(parse_secs("bogus").is_err());
    }
}
