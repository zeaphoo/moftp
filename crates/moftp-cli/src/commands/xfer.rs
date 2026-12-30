//! Transfer and mirror commands (WBS T4–T6, T6.1, T11.1):
//! `get` / `get1` / `reget`, `put` / `reput`, `mget` / `mput`, `pget`,
//! `mirror` / `upload` / `download`.
//!
//! Options may appear before or after positional file arguments (lftp allows
//! `get rfile -o lfile`); `-o` after an `rfile` pairs with that `rfile`.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use moftp_core::error::{Error, Result};
use moftp_core::path::{dirname, expand_tilde};
use moftp_transfer::ops::mirror::parse_mirror_args;
use moftp_transfer::{BatchOpts, GetOpts, PgetOpts, PutOpts};

use crate::commands::{register_temp_dir, report_error, Command, CommandCtx, CommandResult};

/// Bundle registered with the command registry (`Shell::new`).
pub struct XferCommands;

#[async_trait]
impl Command for XferCommands {
    fn name(&self) -> &'static str {
        "xfer"
    }

    fn help(&self) -> &'static str {
        "xfer - file transfer and mirror commands"
    }

    async fn run(&self, _ctx: &mut CommandCtx, _args: &[String]) -> CommandResult {
        CommandResult::code(2)
    }

    fn subcommands(&self) -> Vec<Arc<dyn Command>> {
        vec![
            Arc::new(Get),
            Arc::new(Get1),
            Arc::new(Reget),
            Arc::new(Put),
            Arc::new(Reput),
            Arc::new(Mget),
            Arc::new(Mput),
            Arc::new(Pget),
            Arc::new(Mirror),
            Arc::new(Upload),
            Arc::new(Download),
        ]
    }
}

// ---------------------------------------------------------------------------
// Common option parser
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum XferKind {
    Get,
    Put,
    Batch,
    Pget,
}

#[derive(Clone, Debug, Default)]
struct XferFlags {
    base: Option<String>,
    continue_: bool,
    erase_target: bool,
    remove_source: bool,
    ascii: bool,
    parallel: Option<usize>,
    keep_dirs: bool,
    source_region: Option<(u64, u64)>,
    target_position: Option<u64>,
    pget_n: Option<usize>,
}

#[derive(Clone, Debug)]
struct XferItem {
    path: String,
    output: Option<String>,
}

fn parse_region(spec: &str) -> Result<(u64, u64)> {
    let (from, to) = spec
        .split_once('-')
        .or_else(|| spec.split_once(','))
        .ok_or_else(|| {
            Error::Command(format!(
                "invalid --source-region '{spec}' (expected FROM-TO)"
            ))
        })?;
    let from: u64 = from
        .trim()
        .parse()
        .map_err(|_| Error::Command(format!("invalid --source-region '{spec}' (bad start)")))?;
    let to: u64 = to
        .trim()
        .parse()
        .map_err(|_| Error::Command(format!("invalid --source-region '{spec}' (bad end)")))?;
    if to < from {
        return Err(Error::Command(format!(
            "invalid --source-region '{spec}' (end < start)"
        )));
    }
    Ok((from, to))
}

fn parse_positive(s: &str, opt: &str) -> Result<usize> {
    s.parse::<usize>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| Error::Command(format!("{opt}: invalid positive integer '{s}'")))
}

/// Parse interleaved options and positionals into `(items, flags)`.
fn parse_xfer_args(args: &[String], kind: XferKind) -> Result<(Vec<XferItem>, XferFlags)> {
    let mut flags = XferFlags::default();
    let mut items: Vec<XferItem> = Vec::new();
    let mut global_output: Option<String> = None;
    let mut paired_outputs = 0usize;
    let mut end_of_opts = false;
    let mut i = 0usize;
    let value_for =
        |inline: Option<&str>, args: &[String], i: &mut usize, opt: &str| -> Result<String> {
            if let Some(v) = inline {
                if !v.is_empty() {
                    return Ok(v.to_string());
                }
            }
            let next = args
                .get(*i)
                .ok_or_else(|| Error::Command(format!("{opt}: missing argument")))?;
            *i += 1;
            Ok(next.clone())
        };

    while i < args.len() {
        let arg = args[i].as_str();
        i += 1;
        if end_of_opts || !arg.starts_with('-') || arg == "-" {
            items.push(XferItem {
                path: arg.to_string(),
                output: None,
            });
            continue;
        }
        if arg == "--" {
            end_of_opts = true;
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (long, None),
            };
            match name {
                "source-region" => {
                    flags.source_region = Some(parse_region(&value_for(
                        inline,
                        args,
                        &mut i,
                        "--source-region",
                    )?)?);
                }
                "target-position" => {
                    let raw = value_for(inline, args, &mut i, "--target-position")?;
                    flags.target_position = Some(raw.parse().map_err(|_| {
                        Error::Command(format!("invalid --target-position '{raw}'"))
                    })?);
                }
                "continue" => flags.continue_ = true,
                "erase" => flags.erase_target = true,
                "remove-source" => flags.remove_source = true,
                "ascii" => flags.ascii = true,
                "parallel" => {
                    let raw = value_for(inline, args, &mut i, "--parallel")?;
                    flags.parallel = Some(parse_positive(&raw, "--parallel")?);
                }
                "keep-directories" => flags.keep_dirs = true,
                "output" | "base" => {
                    let raw = value_for(inline, args, &mut i, name)?;
                    if name == "base" {
                        flags.base = Some(expand_tilde(&raw).to_string_lossy().into_owned());
                    } else if items.is_empty() {
                        global_output = Some(raw);
                    } else {
                        if let Some(last) = items.last_mut() {
                            last.output = Some(raw);
                            paired_outputs += 1;
                        }
                    }
                }
                _ => {
                    return Err(Error::Command(format!("unknown option '--{name}'")));
                }
            }
            continue;
        }

        // Short options: clusters such as `-ceE`, `-oFILE`, `-O dir`, `-P4`.
        let bytes = arg.as_bytes();
        let mut j = 1usize;
        while j < bytes.len() {
            let c = bytes[j] as char;
            j += 1;
            let rest = &arg[j..];
            let mut take_value = |opt: &str| -> Result<String> {
                if !rest.is_empty() {
                    let v = rest.to_string();
                    j = bytes.len();
                    Ok(v)
                } else {
                    let v = args
                        .get(i)
                        .ok_or_else(|| Error::Command(format!("{opt}: missing argument")))?;
                    i += 1;
                    Ok(v.clone())
                }
            };
            match c {
                'c' => flags.continue_ = true,
                'e' => flags.erase_target = true,
                'E' => flags.remove_source = true,
                'a' => flags.ascii = true,
                'd' if kind == XferKind::Batch => flags.keep_dirs = true,
                'o' if kind != XferKind::Batch => {
                    let raw = take_value("-o")?;
                    if items.is_empty() {
                        global_output = Some(raw);
                    } else {
                        if let Some(last) = items.last_mut() {
                            last.output = Some(raw);
                            paired_outputs += 1;
                        }
                    }
                }
                'O' => {
                    let raw = take_value("-O")?;
                    flags.base = Some(expand_tilde(&raw).to_string_lossy().into_owned());
                }
                'P' => {
                    let raw = take_value("-P")?;
                    flags.parallel = Some(parse_positive(&raw, "-P")?);
                }
                'n' if kind == XferKind::Pget => {
                    let raw = take_value("-n")?;
                    flags.pget_n = Some(parse_positive(&raw, "-n")?);
                }
                _ => return Err(Error::Command(format!("unknown option '-{c}'"))),
            }
        }
    }

    if global_output.is_some() && paired_outputs == 0 {
        for item in &mut items {
            item.output = global_output.clone();
        }
        global_output = None;
    }
    if items.len() > 1
        && items.iter().any(|it| it.output.is_some())
        && items.iter().filter(|it| it.output.is_some()).count() != items.len()
    {
        return Err(Error::Command(
            "-o requires one output file per source file".into(),
        ));
    }
    let _ = &global_output;
    Ok((items, flags))
}

fn register_target_dir(ctx: &CommandCtx, output: Option<&str>, base: Option<&str>) {
    if let Some(path) = output {
        let p = expand_tilde(path);
        if let Some(dir) = p.parent() {
            register_temp_dir(dir);
        }
    }
    if let Some(dir) = base {
        register_temp_dir(expand_tilde(dir));
    }
    if let Ok(session) = ctx.sessions().current() {
        let lcwd = session.lcwd.try_read().ok().map(|g| g.clone());
        if let Some(dir) = lcwd {
            register_temp_dir(dir);
        }
    }
    register_temp_dir(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
}

fn fail(ctx: &CommandCtx, e: &Error) -> CommandResult {
    report_error(ctx, e)
}

fn fail_msg(ctx: &CommandCtx, code: i32, msg: impl AsRef<str>) -> CommandResult {
    let _ = ctx.stderr().write_line(msg.as_ref());
    CommandResult::code(code)
}

fn cancel_token(ctx: &CommandCtx) -> moftp_transfer::CancellationToken {
    ctx.cancel_token().child_token()
}

// ---------------------------------------------------------------------------
// get / get1 / reget
// ---------------------------------------------------------------------------

pub struct Get;

#[async_trait]
impl Command for Get {
    fn name(&self) -> &'static str {
        "get"
    }

    fn help(&self) -> &'static str {
        "get [-o file|-O dir] [-c] [-e] [-E] [-a] [-P n] [--source-region=F-T] [--target-position=pos] rfile... - download files"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_get(ctx, args, false, false).await
    }
}

pub struct Get1;

#[async_trait]
impl Command for Get1 {
    fn name(&self) -> &'static str {
        "get1"
    }

    fn help(&self) -> &'static str {
        "get1 [opts] rfile [lfile] - download a single file (no glob/multi-file pairing)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_get(ctx, args, false, true).await
    }
}

pub struct Reget;

#[async_trait]
impl Command for Reget {
    fn name(&self) -> &'static str {
        "reget"
    }

    fn help(&self) -> &'static str {
        "reget [opts] rfile... - download with resume (-c)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_get(ctx, args, true, false).await
    }
}

async fn run_get(
    ctx: &CommandCtx,
    args: &[String],
    force_continue: bool,
    single: bool,
) -> CommandResult {
    let (items, flags) = match parse_xfer_args(args, XferKind::Get) {
        Ok(v) => v,
        Err(e) => return fail(ctx, &e),
    };
    if items.is_empty() {
        return fail_msg(ctx, 2, "get: missing remote file");
    }
    if single && items.len() > 1 {
        return fail_msg(ctx, 2, "get1: expected exactly one remote file");
    }
    register_target_dir(
        ctx,
        items.iter().find_map(|i| i.output.as_deref()),
        flags.base.as_deref(),
    );
    let ops = ctx.sessions().ops();
    for item in &items {
        let opts = GetOpts {
            output: item.output.as_ref().map(PathBuf::from),
            base: flags.base.as_ref().map(PathBuf::from),
            continue_: flags.continue_ || force_continue,
            remove_source: flags.remove_source,
            erase_target: flags.erase_target,
            overwrite_in_place: false,
            ascii: flags.ascii,
            parallel: flags.parallel.unwrap_or(1),
            source_region: flags.source_region,
            target_position: flags.target_position,
            pget_n: None,
            cancel: cancel_token(ctx),
        };
        match ops.get(&item.path, opts).await {
            Ok(stats) => {
                if stats.bytes == 0 && stats.total.unwrap_or(0) > 0 {
                    ctx.output_line(&format!("{} already downloaded", item.path));
                }
            }
            Err(e) => return fail(ctx, &e),
        }
    }
    CommandResult::ok()
}

// ---------------------------------------------------------------------------
// put / reput
// ---------------------------------------------------------------------------

pub struct Put;

#[async_trait]
impl Command for Put {
    fn name(&self) -> &'static str {
        "put"
    }

    fn help(&self) -> &'static str {
        "put [-o file|-O dir] [-c] [-e] [-E] [-a] [-P n] [--source-region=F-T] [--target-position=pos] lfile... - upload files"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_put(ctx, args, false).await
    }
}

pub struct Reput;

#[async_trait]
impl Command for Reput {
    fn name(&self) -> &'static str {
        "reput"
    }

    fn help(&self) -> &'static str {
        "reput [opts] lfile... - upload with resume (-c)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_put(ctx, args, true).await
    }
}

async fn run_put(ctx: &CommandCtx, args: &[String], force_continue: bool) -> CommandResult {
    let (items, flags) = match parse_xfer_args(args, XferKind::Put) {
        Ok(v) => v,
        Err(e) => return fail(ctx, &e),
    };
    if items.is_empty() {
        return fail_msg(ctx, 2, "put: missing local file");
    }
    register_target_dir(ctx, None, flags.base.as_deref());
    let ops = ctx.sessions().ops();
    for item in &items {
        let local = expand_tilde(&item.path);
        let opts = PutOpts {
            output: item.output.clone(),
            base: flags.base.clone(),
            continue_: flags.continue_ || force_continue,
            remove_source: flags.remove_source,
            erase_target: flags.erase_target,
            ascii: flags.ascii,
            parallel: flags.parallel.unwrap_or(1),
            source_region: flags.source_region,
            target_position: flags.target_position,
            cancel: cancel_token(ctx),
        };
        match ops.put(&local, opts).await {
            Ok(stats) => {
                if stats.bytes == 0 && stats.total.unwrap_or(0) > 0 {
                    ctx.output_line(&format!("{} already uploaded", item.path));
                }
            }
            Err(e) => return fail(ctx, &e),
        }
    }
    CommandResult::ok()
}

// ---------------------------------------------------------------------------
// mget / mput
// ---------------------------------------------------------------------------

pub struct Mget;

#[async_trait]
impl Command for Mget {
    fn name(&self) -> &'static str {
        "mget"
    }

    fn help(&self) -> &'static str {
        "mget [-c] [-d] [-P n] [-O dir] [-a] [-e] [-E] pattern... - download matching files"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_batch(ctx, args, true).await
    }
}

pub struct Mput;

#[async_trait]
impl Command for Mput {
    fn name(&self) -> &'static str {
        "mput"
    }

    fn help(&self) -> &'static str {
        "mput [-c] [-d] [-P n] [-O dir] [-a] [-e] [-E] pattern... - upload matching files"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_batch(ctx, args, false).await
    }
}

async fn run_batch(ctx: &CommandCtx, args: &[String], download: bool) -> CommandResult {
    let (items, flags) = match parse_xfer_args(args, XferKind::Batch) {
        Ok(v) => v,
        Err(e) => return fail(ctx, &e),
    };
    let patterns: Vec<String> = items.into_iter().map(|i| i.path).collect();
    if patterns.is_empty() {
        let cmd = if download { "mget" } else { "mput" };
        return fail_msg(ctx, 2, format!("{cmd}: missing pattern"));
    }
    register_target_dir(ctx, None, flags.base.as_deref());
    let opts = BatchOpts {
        base: if download {
            flags.base.as_ref().map(PathBuf::from)
        } else {
            None
        },
        remote_base: if download { None } else { flags.base.clone() },
        continue_: flags.continue_,
        remove_source: flags.remove_source,
        erase_target: flags.erase_target,
        ascii: flags.ascii,
        keep_dirs: flags.keep_dirs,
        parallel: flags.parallel.unwrap_or(1),
        cancel: cancel_token(ctx),
    };
    let ops = ctx.sessions().ops();
    let result = if download {
        ops.mget(&patterns, opts).await
    } else {
        ops.mput(&patterns, opts).await
    };
    match result {
        Ok(_) => CommandResult::ok(),
        Err(e) => fail(ctx, &e),
    }
}

// ---------------------------------------------------------------------------
// pget
// ---------------------------------------------------------------------------

pub struct Pget;

#[async_trait]
impl Command for Pget {
    fn name(&self) -> &'static str {
        "pget"
    }

    fn help(&self) -> &'static str {
        "pget [-n N] [-c] [-o file|-O dir] [-e] [-E] [-a] rfile - parallel chunked download"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let (items, flags) = match parse_xfer_args(args, XferKind::Pget) {
            Ok(v) => v,
            Err(e) => return fail(ctx, &e),
        };
        if items.len() != 1 {
            return fail_msg(ctx, 2, "pget: expected exactly one remote file");
        }
        let item = &items[0];
        register_target_dir(ctx, item.output.as_deref(), flags.base.as_deref());
        let opts = PgetOpts {
            output: item.output.as_ref().map(PathBuf::from),
            base: flags.base.as_ref().map(PathBuf::from),
            continue_: flags.continue_,
            remove_source: flags.remove_source,
            erase_target: flags.erase_target,
            ascii: flags.ascii,
            pget_n: flags.pget_n,
            cancel: cancel_token(ctx),
        };
        match ctx.sessions().ops().pget_detailed(&item.path, opts).await {
            Ok(outcome) => {
                if outcome.degraded {
                    let _ = ctx.stderr().write_line(
                        "pget: parallel/rest not supported by backend; degraded to single connection",
                    );
                }
                if outcome.stats.bytes == 0 && outcome.stats.total.unwrap_or(0) > 0 {
                    ctx.output_line(&format!("{} already downloaded", item.path));
                }
                CommandResult::ok()
            }
            Err(e) => fail(ctx, &e),
        }
    }
}

// ---------------------------------------------------------------------------
// mirror / upload / download
// ---------------------------------------------------------------------------

pub struct Mirror;

#[async_trait]
impl Command for Mirror {
    fn name(&self) -> &'static str {
        "mirror"
    }

    fn help(&self) -> &'static str {
        "mirror [OPTS] [source [target]] - incremental bidirectional directory mirror"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_mirror(ctx, args, None).await
    }
}

pub struct Upload;

#[async_trait]
impl Command for Upload {
    fn name(&self) -> &'static str {
        "upload"
    }

    fn help(&self) -> &'static str {
        "upload [OPTS] [local [remote]] - mirror -R (upload local tree)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_mirror(ctx, args, Some(true)).await
    }
}

pub struct Download;

#[async_trait]
impl Command for Download {
    fn name(&self) -> &'static str {
        "download"
    }

    fn help(&self) -> &'static str {
        "download [OPTS] [remote [local]] - mirror (download remote tree)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_mirror(ctx, args, Some(false)).await
    }
}

async fn run_mirror(ctx: &CommandCtx, args: &[String], reverse: Option<bool>) -> CommandResult {
    let mut argv = Vec::with_capacity(args.len() + 1);
    if reverse == Some(true) {
        argv.push("-R".to_string());
    }
    argv.extend_from_slice(args);
    let (source, target, mut opts) = match parse_mirror_args(&argv) {
        Ok(v) => v,
        Err(e) => return fail(ctx, &e),
    };
    {
        let shared = ctx.settings();
        let s = shared.read().unwrap_or_else(|e| e.into_inner());
        if !opts.parallel_explicit {
            let n = s.int("mirror:parallel"); // alias: mirror:parallel-transfer-count
            if n > 0 {
                opts.parallel = n as usize;
            }
        }
        if opts.pget_n.is_none() {
            let n = s.int("mirror:use-pget-n");
            if n > 0 {
                opts.pget_n = Some(n as usize);
            }
        }
        if s.bool("mirror:skip-noaccess") {
            opts.skip_noaccess = true;
        }
        if opts.overwrite.is_none() {
            opts.overwrite = Some(s.bool("mirror:overwrite"));
        }
    }
    opts.cancel = cancel_token(ctx);
    register_target_dir(
        ctx,
        None,
        opts.log
            .as_ref()
            .map(|p| dirname(&p.display().to_string()))
            .as_deref(),
    );
    if let Ok(session) = ctx.sessions().current() {
        if let Ok(lcwd) = session.lcwd.try_read() {
            register_temp_dir(lcwd.clone());
        }
    }
    let script_mode = opts.is_script_mode();
    let result = match ctx
        .sessions()
        .ops()
        .mirror_ops()
        .mirror(source.as_deref(), target.as_deref(), opts)
        .await
    {
        Ok(r) => r,
        Err(e) => return fail(ctx, &e),
    };
    if script_mode {
        if let Some(text) = &result.script {
            if !text.is_empty() {
                let _ = ctx.stdout().write_str(text);
            }
        }
    }
    for err in &result.errors {
        let _ = ctx.stderr().write_line(&crate::config::redact_secrets(err));
    }
    if result.aborted || !result.success() {
        return fail_msg(
            ctx,
            1,
            "mirror: aborted or completed with errors (see --max-errors)",
        );
    }
    for cmd in &result.on_change_commands {
        let res = ctx.run_script(cmd).await;
        if res.code != 0 {
            return CommandResult::code(res.code);
        }
    }
    CommandResult::ok()
}
