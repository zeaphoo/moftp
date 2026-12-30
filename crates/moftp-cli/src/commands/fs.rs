//! Remote filesystem, navigation, listing, mutation and protocol commands
//! (WBS T10.1–T10.4, T9.4).
//!
//! `FsCommands` is a command bundle: registering it with
//! `registry.register(Arc::new(FsCommands))` registers every command below.

use std::collections::BTreeSet;
use std::io::{Cursor, IsTerminal, Read};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use flate2::read::GzDecoder;
use moftp_core::error::{Error, Result};
use moftp_core::path::{
    basename, dirname, expand_tilde, glob_match, glob_match_case, has_glob, join_remote,
    normalize_remote, split_words,
};
use moftp_core::types::{ConnectionUrl, Entry, EntryKind, Protocol};
use moftp_transfer::ops::finish_reader;
use moftp_transfer::session::Session as RemoteSession;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::cli::format_connection_url;
use crate::commands::{report_error, Command, CommandCtx, CommandResult};
use crate::config::{
    human_size, normalize_location, redact_secrets, resolve_open_target, set_debug_level,
    BookmarkStore,
};
use crate::lang::ast::quote_word;

/// Bundle of all remote filesystem and protocol commands.
pub struct FsCommands;

#[async_trait]
impl Command for FsCommands {
    fn name(&self) -> &'static str {
        "fs"
    }

    fn help(&self) -> &'static str {
        "fs - remote filesystem, navigation and protocol commands"
    }

    async fn run(&self, _ctx: &mut CommandCtx, _args: &[String]) -> CommandResult {
        CommandResult::code(2)
    }

    fn subcommands(&self) -> Vec<Arc<dyn Command>> {
        vec![
            Arc::new(Open),
            Arc::new(Close),
            Arc::new(Reopen),
            Arc::new(User),
            Arc::new(SessionCmd),
            Arc::new(Slot),
            Arc::new(Pwd),
            Arc::new(Cd),
            Arc::new(Cdup),
            Arc::new(Lcd),
            Arc::new(Lpwd),
            Arc::new(Ls),
            Arc::new(Rels),
            Arc::new(Cls),
            Arc::new(Nlist),
            Arc::new(Renlist),
            Arc::new(Mkdir),
            Arc::new(Rmdir),
            Arc::new(Rm),
            Arc::new(Mrm),
            Arc::new(Mv),
            Arc::new(Mmv),
            Arc::new(Ln),
            Arc::new(Chmod),
            Arc::new(Chown),
            Arc::new(Cat),
            Arc::new(Zcat),
            Arc::new(More),
            Arc::new(Zmore),
            Arc::new(Du),
            Arc::new(Find),
            Arc::new(Size),
            Arc::new(Mdtm),
            Arc::new(Cache),
            Arc::new(Quote),
            Arc::new(Site),
            Arc::new(Debug),
            Arc::new(Bookmark),
        ]
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn fail(ctx: &CommandCtx, e: &Error) -> CommandResult {
    report_error(ctx, e)
}

fn fail_msg(ctx: &CommandCtx, code: i32, msg: impl AsRef<str>) -> CommandResult {
    let _ = ctx.stderr().write_line(msg.as_ref());
    CommandResult::code(code)
}

fn ok_text(text: impl Into<String>) -> CommandResult {
    CommandResult::with_output(0, text)
}

fn current_session(ctx: &CommandCtx) -> Result<Arc<RemoteSession>> {
    ctx.sessions().current()
}

fn flush_cache(ctx: &CommandCtx) {
    ctx.runtime
        .inner
        .list_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .flush();
    ctx.runtime.flush_completion_cache();
}

/// List a remote directory, consulting the in-memory cache unless bypassed.
async fn list_dir(
    ctx: &CommandCtx,
    session: &RemoteSession,
    path: Option<&str>,
    bypass: bool,
) -> Result<Vec<Entry>> {
    let settings = ctx
        .settings()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let cwd = session.cwd.read().await.clone();
    let key = format!("{}|{}|{}", session.url.key(), cwd, path.unwrap_or("."));
    let expire = settings.int("cache:expire");
    if !bypass && settings.bool("cache:enable") {
        if let Some(entries) = ctx
            .runtime
            .inner
            .list_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key, expire)
        {
            return Ok(entries);
        }
    }
    let entries = session.fs.list(path).await?;
    let cache_empty = settings.bool("cache:cache-empty-listings");
    if !entries.is_empty() || cache_empty {
        ctx.runtime
            .inner
            .list_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(&key, entries.clone());
    }
    Ok(entries)
}

fn remote_path(cwd: &str, path: &str) -> String {
    join_remote(cwd, path)
}

/// Parse combined short options and long options shared by `ls`/`cls`/`find`.
#[derive(Clone, Debug, Default)]
struct ListOpts {
    long: bool,
    all: bool,
    recursive: bool,
    one: bool,
    classify: bool,
    human: bool,
    dir: bool,
    size: bool,
    quiet: bool,
    basename: bool,
    nocase_glob: bool,
    sort_nocase: bool,
    dirsfirst: bool,
    si: bool,
    max_depth: Option<usize>,
    sort: Option<String>,
    time_style: Option<String>,
}

impl ListOpts {
    fn from_args(
        args: &[String],
        defaults: &[String],
        allow_recursive: bool,
        dash_d_depth: bool,
    ) -> Result<(Self, Vec<String>)> {
        // lftp leaves dotfile visibility to the server by default (FTP LIST
        // normally includes them); `-A` explicitly filters them client-side.
        let mut opts = Self {
            all: true,
            ..Self::default()
        };
        let mut positional = Vec::new();
        let mut tokens: Vec<String> = defaults.to_vec();
        tokens.extend_from_slice(args);
        let mut i = 0;
        while i < tokens.len() {
            let arg = tokens[i].as_str();
            if dash_d_depth && (arg == "-d" || arg == "--max-depth") {
                i += 1;
                let val = tokens
                    .get(i)
                    .ok_or_else(|| Error::Command("missing depth value".into()))?;
                opts.max_depth = Some(
                    val.parse()
                        .map_err(|_| Error::Command(format!("invalid depth '{val}'")))?,
                );
            } else if let Some(val) = arg.strip_prefix("--sort=") {
                opts.sort = Some(val.to_ascii_lowercase());
            } else if arg == "--sort" {
                i += 1;
                let val = tokens
                    .get(i)
                    .ok_or_else(|| Error::Command("missing --sort value".into()))?;
                opts.sort = Some(val.to_ascii_lowercase());
            } else if let Some(val) = arg.strip_prefix("--time-style=") {
                opts.time_style = Some(val.to_string());
            } else if arg == "--time-style" {
                i += 1;
                let val = tokens
                    .get(i)
                    .ok_or_else(|| Error::Command("missing --time-style value".into()))?;
                opts.time_style = Some(val.clone());
            } else if let Some(val) = arg
                .strip_prefix("--max-depth=")
                .or_else(|| arg.strip_prefix("-d="))
            {
                opts.max_depth = Some(
                    val.parse()
                        .map_err(|_| Error::Command(format!("invalid depth '{val}'")))?,
                );
            } else if arg.starts_with("--") {
                match arg {
                    "--all" => opts.all = true,
                    "--almost-all" => opts.all = false,
                    "--long" => opts.long = true,
                    "--directory" => opts.dir = true,
                    "--classify" => opts.classify = true,
                    "--human-readable" => opts.human = true,
                    "--si" => {
                        opts.human = true;
                        opts.si = true;
                    }
                    "--size" => opts.size = true,
                    "--quiet" => opts.quiet = true,
                    "--basename" => opts.basename = true,
                    "--nocase" => opts.nocase_glob = true,
                    "--sortnocase" => opts.sort_nocase = true,
                    "--dirsfirst" => opts.dirsfirst = true,
                    "-R" | "--recursive" if allow_recursive => opts.recursive = true,
                    _ => return Err(Error::Command(format!("unknown option '{arg}'"))),
                }
            } else if arg.starts_with('-') && arg.len() > 1 {
                for c in arg[1..].chars() {
                    match c {
                        'l' => opts.long = true,
                        'a' => opts.all = true,
                        'A' => opts.all = false,
                        'R' if allow_recursive => opts.recursive = true,
                        '1' => opts.one = true,
                        'F' => opts.classify = true,
                        'h' => opts.human = true,
                        'd' => opts.dir = true,
                        's' => opts.size = true,
                        'S' => {
                            opts.sort = Some("size".into());
                        }
                        'q' => opts.quiet = true,
                        'B' => opts.basename = true,
                        'i' => opts.nocase_glob = true,
                        'I' => opts.sort_nocase = true,
                        'D' => opts.dirsfirst = true,
                        'k' | 'H' => {}
                        other => return Err(Error::Command(format!("unknown option '-{other}'"))),
                    }
                }
            } else {
                positional.push(arg.to_string());
            }
            i += 1;
        }
        Ok((opts, positional))
    }

    fn sort_mode(&self) -> &str {
        self.sort.as_deref().unwrap_or("name")
    }
}

fn perm_string(entry: &Entry) -> String {
    let mode = entry.perms.unwrap_or(0);
    let type_char = match entry.kind {
        EntryKind::Dir => 'd',
        EntryKind::Link => 'l',
        EntryKind::File => '-',
        EntryKind::Unknown => '?',
    };
    let mut s = String::with_capacity(10);
    s.push(type_char);
    for (shift, x, s_special) in [(6, 'x', 's'), (3, 'x', 's'), (0, 'x', 't')] {
        let triplet = (mode >> shift) & 0o7;
        s.push(if triplet & 4 != 0 { 'r' } else { '-' });
        s.push(if triplet & 2 != 0 { 'w' } else { '-' });
        let special = (mode & 0o7000) >> (shift + 6);
        if shift == 0 {
            s.push(if triplet & 1 != 0 {
                if special & 1 != 0 {
                    s_special.to_ascii_lowercase()
                } else {
                    x
                }
            } else if special & 1 != 0 {
                s_special.to_ascii_uppercase()
            } else {
                '-'
            });
        } else {
            let bit = 1 << (2 - shift / 3);
            s.push(if triplet & 1 != 0 {
                if special & bit != 0 {
                    s_special.to_ascii_lowercase()
                } else {
                    x
                }
            } else if special & bit != 0 {
                s_special.to_ascii_uppercase()
            } else {
                '-'
            });
        }
    }
    s
}

fn format_time(dt: Option<DateTime<Utc>>, style: &str) -> String {
    let Some(dt) = dt else {
        return "---------- --:--".to_string();
    };
    let fmt = match style {
        "long-iso" | "" => "%Y-%m-%d %H:%M",
        "iso" => "%Y-%m-%d",
        "full-iso" => "%Y-%m-%d %H:%M:%S%.f %z",
        other => other.strip_prefix('+').unwrap_or(other),
    };
    dt.format(fmt).to_string()
}

fn classify_suffix(entry: &Entry) -> &'static str {
    match entry.kind {
        EntryKind::Dir => "/",
        EntryKind::Link => "@",
        EntryKind::File => {
            if entry.perms.is_some_and(|m| m & 0o111 != 0) {
                "*"
            } else {
                ""
            }
        }
        EntryKind::Unknown => "",
    }
}

fn display_name(entry: &Entry, opts: &ListOpts) -> String {
    let base = if opts.basename {
        basename(&entry.path)
    } else if opts.long {
        entry.path.clone()
    } else {
        entry.name.clone()
    };
    let mut name = if opts.quiet && base.chars().any(|c| c.is_whitespace() || c == '\'') {
        quote_word(&base)
    } else {
        base
    };
    if opts.classify {
        name.push_str(classify_suffix(entry));
    }
    if opts.long && entry.kind == EntryKind::Link {
        if let Some(target) = &entry.link_target {
            name.push_str(" -> ");
            name.push_str(target);
        }
    }
    name
}

fn entry_size(entry: &Entry) -> u64 {
    entry.size.unwrap_or(0)
}

fn sort_entries(entries: &mut [Entry], opts: &ListOpts) {
    let mode = opts.sort_mode();
    entries.sort_by(|a, b| {
        if opts.dirsfirst {
            let ord = b.kind.is_dir().cmp(&a.kind.is_dir());
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        match mode {
            "size" => entry_size(a)
                .cmp(&entry_size(b))
                .then_with(|| a.name.cmp(&b.name)),
            "date" => a
                .modified
                .cmp(&b.modified)
                .then_with(|| a.name.cmp(&b.name)),
            _ => {
                if opts.sort_nocase {
                    a.name
                        .to_lowercase()
                        .cmp(&b.name.to_lowercase())
                        .then_with(|| a.name.cmp(&b.name))
                } else {
                    a.name.cmp(&b.name)
                }
            }
        }
    });
}

fn format_entries(entries: &[Entry], opts: &ListOpts, time_style: &str) -> String {
    let mut lines = Vec::new();
    for entry in entries {
        let name = display_name(entry, opts);
        if opts.long {
            let size = if opts.human {
                human_size(entry_size(entry), opts.si)
            } else {
                entry_size(entry).to_string()
            };
            let linkcount = if entry.kind == EntryKind::Dir { 2 } else { 1 };
            lines.push(format!(
                "{} {:>2} user group {:>8} {} {}",
                perm_string(entry),
                linkcount,
                size,
                format_time(entry.modified, time_style),
                name
            ));
        } else if opts.size {
            let size = if opts.human {
                human_size(entry_size(entry), opts.si)
            } else {
                entry_size(entry).to_string()
            };
            lines.push(format!("{size:>8} {name}"));
        } else {
            lines.push(name);
        }
    }
    let mut text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    text
}

/// Filter dotfiles unless `-a` was given.
fn filter_all(entries: Vec<Entry>, opts: &ListOpts) -> Vec<Entry> {
    if opts.all {
        entries
    } else {
        entries
            .into_iter()
            .filter(|e| !e.name.starts_with('.'))
            .collect()
    }
}

/// Collect listings for `ls`/`cls`, handling `-d` and `-R`.
async fn collect_listings(
    ctx: &CommandCtx,
    session: &RemoteSession,
    paths: &[String],
    opts: &ListOpts,
    bypass: bool,
) -> Result<Vec<(Option<String>, Vec<Entry>)>> {
    let cwd = session.cwd.read().await.clone();
    let mut groups = Vec::new();
    let targets: Vec<String> = if paths.is_empty() {
        vec![".".to_string()]
    } else {
        paths.to_vec()
    };
    for p in targets {
        let display = remote_path(&cwd, &p);
        if opts.dir {
            let entry = session.fs.stat(&p).await?;
            groups.push((None, vec![entry]));
            continue;
        }
        if has_glob(&p) {
            let full = remote_path(&cwd, &p);
            let (dir, pat) = if p.contains('/') {
                (dirname(&full), basename(&full))
            } else {
                (cwd.clone(), basename(&full))
            };
            let mut entries = filter_all(list_dir(ctx, session, Some(&dir), bypass).await?, opts);
            entries.retain(|e| glob_match_case(&pat, &e.name, !opts.nocase_glob));
            sort_entries(&mut entries, opts);
            groups.push((None, entries));
            continue;
        }
        let mut queue = vec![(p.clone(), display.clone(), 0usize)];
        let mut seen = BTreeSet::new();
        while !queue.is_empty() {
            let (target, disp, depth) = queue.remove(0);
            let listed = match list_dir(ctx, session, Some(&target), bypass).await {
                Ok(entries) => entries,
                Err(_) => vec![session.fs.stat(&target).await?],
            };
            let mut entries = filter_all(listed, opts);
            sort_entries(&mut entries, opts);
            let subdirs: Vec<String> = if opts.recursive {
                entries
                    .iter()
                    .filter(|e| e.kind == EntryKind::Dir)
                    .map(|e| e.path.clone())
                    .collect()
            } else {
                Vec::new()
            };
            groups.push((
                if opts.recursive {
                    Some(disp.clone())
                } else {
                    None
                },
                entries,
            ));
            for sub in subdirs {
                if !seen.insert(sub.clone()) {
                    continue;
                }
                queue.push((sub.clone(), sub, depth + 1));
            }
        }
    }
    Ok(groups)
}

fn default_list_options(ctx: &CommandCtx, key: &str) -> Vec<String> {
    let raw = ctx
        .settings()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .string(key);
    split_words(&raw).unwrap_or_default()
}

fn time_style_for(ctx: &CommandCtx, opts: &ListOpts) -> String {
    opts.time_style.clone().unwrap_or_else(|| {
        ctx.settings()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .string("cmd:time-style")
    })
}

async fn run_list(
    ctx: &CommandCtx,
    args: &[String],
    local_format: bool,
    bypass: bool,
    raw_names_only: bool,
) -> CommandResult {
    let defaults = if raw_names_only {
        Vec::new()
    } else {
        let settings_key = if local_format {
            "cmd:cls-default"
        } else {
            "cmd:ls-default"
        };
        default_list_options(ctx, settings_key)
    };
    let (opts, paths) = match ListOpts::from_args(args, &defaults, true, false) {
        Ok(v) => v,
        Err(e) => return fail(ctx, &e),
    };
    let session = match current_session(ctx) {
        Ok(s) => s,
        Err(e) => return fail(ctx, &e),
    };
    let groups = match collect_listings(ctx, &session, &paths, &opts, bypass).await {
        Ok(g) => g,
        Err(e) => return fail(ctx, &e),
    };
    let style = time_style_for(ctx, &opts);
    let mut out = String::new();
    for (header, mut entries) in groups {
        if let Some(h) = header {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("{h}:\n"));
        }
        if raw_names_only {
            for e in &entries {
                let mut name = if opts.quiet && e.name.chars().any(char::is_whitespace) {
                    quote_word(&e.name)
                } else {
                    e.name.clone()
                };
                if opts.classify {
                    name.push_str(classify_suffix(e));
                }
                out.push_str(&name);
                out.push('\n');
            }
            continue;
        }
        let use_raw = !local_format
            && !opts.long
            && !opts.size
            && !opts.classify
            && !opts.human
            && !opts.one
            && opts.sort.is_none()
            && opts.time_style.is_none();
        if use_raw && entries.iter().any(|e| e.raw.is_some()) {
            for e in &entries {
                if let Some(raw) = &e.raw {
                    out.push_str(raw);
                    out.push('\n');
                } else {
                    out.push_str(&format!("{}\n", e.name));
                }
            }
        } else {
            sort_entries(&mut entries, &opts);
            out.push_str(&format_entries(&entries, &opts, &style));
        }
    }
    ok_text(out)
}

// ---------------------------------------------------------------------------
// Connection / session commands
// ---------------------------------------------------------------------------

pub struct Open;

#[async_trait]
impl Command for Open {
    fn name(&self) -> &'static str {
        "open"
    }

    fn help(&self) -> &'static str {
        "open [OPTS] <site|bookmark> - connect to a site (-p port, -u user[,pass], \
         --user, --password, --env-password, -e cmd, -s slot); -s also selects a slot"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let mut port: Option<u16> = None;
        let mut user: Option<String> = None;
        let mut password: Option<String> = None;
        let mut env_password = false;
        let mut execute: Option<String> = None;
        let mut slot: Option<usize> = None;
        let mut site: Option<String> = None;
        let mut i = 0;
        while i < args.len() {
            let arg = args[i].as_str();
            match arg {
                "-p" | "--port" => {
                    i += 1;
                    let Some(v) = args.get(i) else {
                        return fail_msg(ctx, 2, "open: missing port value");
                    };
                    port = match v.parse() {
                        Ok(p) => Some(p),
                        Err(_) => return fail_msg(ctx, 2, format!("open: invalid port '{v}'")),
                    };
                }
                "-u" | "--user" => {
                    i += 1;
                    let Some(v) = args.get(i) else {
                        return fail_msg(ctx, 2, "open: missing user value");
                    };
                    let (u, p) = split_user_pass(v);
                    user = Some(u);
                    if p.is_some() {
                        password = p;
                    }
                }
                "--password" => {
                    i += 1;
                    let Some(v) = args.get(i) else {
                        return fail_msg(ctx, 2, "open: missing password value");
                    };
                    password = Some(v.clone());
                }
                "--env-password" => env_password = true,
                "-e" | "--execute" => {
                    i += 1;
                    let Some(v) = args.get(i) else {
                        return fail_msg(ctx, 2, "open: missing -e command");
                    };
                    execute = Some(v.clone());
                }
                "-s" | "--slot" => {
                    i += 1;
                    let Some(v) = args.get(i) else {
                        return fail_msg(ctx, 2, "open: missing slot number");
                    };
                    slot = match v.parse() {
                        Ok(n) => Some(n),
                        Err(_) => return fail_msg(ctx, 2, format!("open: invalid slot '{v}'")),
                    };
                }
                "-d" | "--debug" => set_debug_level(3),
                other if other.starts_with('-') => {
                    return fail_msg(ctx, 2, format!("open: unknown option '{other}'"));
                }
                _ => {
                    if site.is_some() {
                        return fail_msg(ctx, 2, "open: too many site arguments");
                    }
                    site = Some(arg.to_string());
                }
            }
            i += 1;
        }
        let sessions = ctx.sessions();
        if site.is_none() {
            if let Some(index) = slot {
                return match sessions.select(index) {
                    Ok(_) => CommandResult::ok(),
                    Err(e) => fail(ctx, &e),
                };
            }
            return fail_msg(ctx, 2, "open: missing site");
        }
        let Some(site) = site else {
            return fail_msg(ctx, 2, "open: missing site");
        };
        let store = match BookmarkStore::load() {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        let target = match resolve_open_target(&site, &store) {
            Ok(t) => t,
            Err(e) => return fail(ctx, &e),
        };
        let default_protocol = Protocol::from_str_opt(
            &ctx.settings()
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .string("cmd:default-protocol"),
        )
        .unwrap_or(Protocol::Ftp);
        let mut url = match ConnectionUrl::parse_with_default(&target, default_protocol) {
            Ok(u) => u,
            Err(e) => return fail(ctx, &e),
        };
        let overrides = ctx.runtime.startup_overrides();
        if let Some(p) = port.or(overrides.port) {
            url.port = Some(p);
        }
        if let Some(u) = user.or(overrides.user) {
            url.user = Some(u);
            if let Some(p) = password.or_else(|| overrides.password.clone()) {
                url.password = Some(p);
            }
        } else if let Some(p) = password {
            url.password = Some(p);
        }
        if env_password {
            let env_pass = std::env::var("LFTP_PASSWORD")
                .or_else(|_| std::env::var("MOFTP_PASSWORD"))
                .ok();
            if let Some(p) = env_pass.filter(|p| !p.is_empty()) {
                url.password = Some(p);
            }
        }
        // Password prompt callback (only on an interactive terminal).
        if url.protocol.is_ftp() && url.user.is_some() && url.password.is_none() {
            if let Some(p) = crate::config::prompt_password(&format!(
                "Password for {}@{}: ",
                url.user.as_deref().unwrap_or(""),
                url.host
            )) {
                url.password = Some(p);
            }
        }
        tracing::debug!("opening {}", redact_secrets(&format_connection_url(&url)));
        let session = match sessions.open(&url).await {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        // For URL paths on remote protocols, change into the requested directory.
        if let Some(path) = &url.path {
            if !path.is_empty() && path != "/" && url.protocol != Protocol::File {
                if let Err(e) = session.fs.cwd(path).await {
                    tracing::debug!("open: cwd {} failed: {e}", redact_secrets(path));
                    let _ = sessions.close_current().await;
                    return fail(ctx, &e);
                }
                *session.cwd.write().await = normalize_remote(path);
            }
        }
        ctx.runtime.set_last_open_target(Some(url.redacted()));
        flush_cache(ctx);
        if let Some(index) = slot {
            if let Err(e) = sessions.select(index) {
                return fail(ctx, &e);
            }
        }
        if let Some(cmd) = execute {
            let code = ctx.run_script(&cmd).await.code;
            return CommandResult::code(code);
        }
        CommandResult::ok()
    }
}

fn split_user_pass(spec: &str) -> (String, Option<String>) {
    match spec.find([',', ':']) {
        Some(idx) => {
            let (u, rest) = spec.split_at(idx);
            let p = rest[1..].to_string();
            (u.to_string(), (!p.is_empty()).then_some(p))
        }
        None => (spec.to_string(), None),
    }
}

pub struct Close;

#[async_trait]
impl Command for Close {
    fn name(&self) -> &'static str {
        "close"
    }

    fn help(&self) -> &'static str {
        "close [-a] - close the current session (or all with -a)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        if args.iter().any(|a| a == "-a" || a == "--all") {
            let sessions = ctx.sessions();
            let mut count = 0;
            while sessions.current().is_ok() {
                if let Err(e) = sessions.close_current().await {
                    return fail(ctx, &e);
                }
                count += 1;
            }
            flush_cache(ctx);
            return ok_text(format!("closed {count} session(s)"));
        }
        if !args.is_empty() {
            return fail_msg(ctx, 2, "close: unknown option");
        }
        let res = ctx.sessions().close_current().await;
        match res {
            Ok(()) => {
                flush_cache(ctx);
                CommandResult::ok()
            }
            Err(e) => fail(ctx, &e),
        }
    }
}

pub struct Reopen;

#[async_trait]
impl Command for Reopen {
    fn name(&self) -> &'static str {
        "reopen"
    }

    fn help(&self) -> &'static str {
        "reopen - reconnect the current session"
    }

    async fn run(&self, ctx: &mut CommandCtx, _args: &[String]) -> CommandResult {
        match ctx.sessions().reopen_current().await {
            Ok(_) => {
                flush_cache(ctx);
                CommandResult::ok()
            }
            Err(e) => fail(ctx, &e),
        }
    }
}

pub struct User;

#[async_trait]
impl Command for User {
    fn name(&self) -> &'static str {
        "user"
    }

    fn help(&self) -> &'static str {
        "user [<user>[,<pass>]] - set or show login credentials for subsequent opens"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let mut overrides = ctx.runtime.startup_overrides();
        if args.is_empty() {
            return match &overrides.user {
                Some(u) => ok_text(format!("set user to {u}")),
                None => ok_text("set user to anonymous"),
            };
        }
        let spec = if args.len() > 1 {
            format!("{},{}", args[0], args[1])
        } else {
            args[0].clone()
        };
        let (u, p) = split_user_pass(&spec);
        overrides.user = Some(u.clone());
        overrides.password = p;
        ctx.runtime.set_startup_overrides(overrides);
        ok_text(format!("set user to {u}"))
    }
}

pub struct SessionCmd;

#[async_trait]
impl Command for SessionCmd {
    fn name(&self) -> &'static str {
        "session"
    }

    fn help(&self) -> &'static str {
        "session - list open sessions"
    }

    async fn run(&self, ctx: &mut CommandCtx, _args: &[String]) -> CommandResult {
        let sessions = ctx.sessions();
        let list = sessions.sessions();
        if list.is_empty() {
            return ok_text("no sessions");
        }
        let current = sessions.current().ok().map(|s| s.url.key());
        let lines: Vec<String> = list
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let mark = if current.as_deref() == Some(s.url.key().as_str()) {
                    "* "
                } else {
                    "  "
                };
                format!("{mark}[{i}] {}", s.url.redacted())
            })
            .collect();
        ok_text(lines.join("\n"))
    }
}

pub struct Slot;

#[async_trait]
impl Command for Slot {
    fn name(&self) -> &'static str {
        "slot"
    }

    fn help(&self) -> &'static str {
        "slot [N] - show or switch the current session slot"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let sessions = ctx.sessions();
        if args.is_empty() {
            let list = sessions.sessions();
            if list.is_empty() {
                return ok_text("no slots");
            }
            let lines: Vec<String> = list
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let mark = if sessions.current().is_ok_and(|c| Arc::ptr_eq(&c, s)) {
                        "* "
                    } else {
                        "  "
                    };
                    format!("{mark}[{i}] {}", s.url.redacted())
                })
                .collect();
            return ok_text(lines.join("\n"));
        }
        let Some(index) = args[0].parse::<usize>().ok() else {
            return fail_msg(ctx, 2, format!("slot: invalid slot '{}'", args[0]));
        };
        match sessions.select(index) {
            Ok(_) => CommandResult::ok(),
            Err(e) => fail(ctx, &e),
        }
    }
}

// ---------------------------------------------------------------------------
// Navigation
// ---------------------------------------------------------------------------

pub struct Pwd;

#[async_trait]
impl Command for Pwd {
    fn name(&self) -> &'static str {
        "pwd"
    }

    fn help(&self) -> &'static str {
        "pwd [-p] - print the remote working directory (-p includes password)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        if args.iter().any(|a| a == "-p" || a == "--password") {
            let session = match current_session(ctx) {
                Ok(s) => s,
                Err(e) => return fail(ctx, &e),
            };
            return ok_text(format_connection_url(&session.url));
        }
        if !args.is_empty() {
            return fail_msg(ctx, 2, "pwd: unknown option");
        }
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        let cwd = session.cwd.read().await.clone();
        ok_text(cwd)
    }
}

pub struct Cd;

#[async_trait]
impl Command for Cd {
    fn name(&self) -> &'static str {
        "cd"
    }

    fn help(&self) -> &'static str {
        "cd <dir|-> - change the remote directory ('-' returns to the previous one)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let Some(path) = args.first() else {
            return fail_msg(ctx, 2, "cd: missing directory");
        };
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        if path == "-" {
            let Some(prev) = session.pop_cwd().await else {
                return fail_msg(ctx, 1, "cd: no previous directory");
            };
            match session.fs.cwd(&prev).await {
                Ok(new) => {
                    *session.cwd.write().await = new;
                    flush_cache(ctx);
                    CommandResult::ok()
                }
                Err(e) => fail(ctx, &e),
            }
        } else {
            session.push_cwd().await;
            match session.fs.cwd(path).await {
                Ok(new) => {
                    *session.cwd.write().await = new;
                    flush_cache(ctx);
                    CommandResult::ok()
                }
                Err(e) => {
                    session.pop_cwd().await;
                    fail(ctx, &e)
                }
            }
        }
    }
}

pub struct Cdup;

#[async_trait]
impl Command for Cdup {
    fn name(&self) -> &'static str {
        "cdup"
    }

    fn help(&self) -> &'static str {
        "cdup - change to the parent remote directory"
    }

    async fn run(&self, ctx: &mut CommandCtx, _args: &[String]) -> CommandResult {
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        session.push_cwd().await;
        match session.fs.cdup().await {
            Ok(new) => {
                *session.cwd.write().await = new;
                flush_cache(ctx);
                CommandResult::ok()
            }
            Err(e) => {
                session.pop_cwd().await;
                fail(ctx, &e)
            }
        }
    }
}

pub struct Lcd;

#[async_trait]
impl Command for Lcd {
    fn name(&self) -> &'static str {
        "lcd"
    }

    fn help(&self) -> &'static str {
        "lcd <dir|-> - change the local working directory"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let Some(path) = args.first() else {
            return fail_msg(ctx, 2, "lcd: missing directory");
        };
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        if path == "-" {
            let Some(prev) = session.pop_lcwd().await else {
                return fail_msg(ctx, 1, "lcd: no previous directory");
            };
            if let Err(e) = std::env::set_current_dir(&prev) {
                return fail(ctx, &Error::Io(e));
            }
            *session.lcwd.write().await = prev;
            return CommandResult::ok();
        }
        let base = session.lcwd.read().await.clone();
        let target = expand_tilde(path);
        let target = if target.is_absolute() {
            target
        } else {
            base.join(target)
        };
        let canon = match tokio::fs::canonicalize(&target).await {
            Ok(p) => p,
            Err(e) => return fail(ctx, &Error::Path(format!("{path}: {e}"))),
        };
        if !canon.is_dir() {
            return fail(ctx, &Error::Path(format!("not a directory: {path}")));
        }
        // Keep the process cwd in sync so `glob`, completion and relative local
        // paths resolve against the directory selected by `lcd` (lftp behavior).
        if let Err(e) = std::env::set_current_dir(&canon) {
            return fail(ctx, &Error::Io(e));
        }
        session.push_lcwd().await;
        *session.lcwd.write().await = canon;
        CommandResult::ok()
    }
}

pub struct Lpwd;

#[async_trait]
impl Command for Lpwd {
    fn name(&self) -> &'static str {
        "lpwd"
    }

    fn help(&self) -> &'static str {
        "lpwd - print the local working directory"
    }

    async fn run(&self, ctx: &mut CommandCtx, _args: &[String]) -> CommandResult {
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        let lcwd = session.lcwd.read().await.display().to_string();
        ok_text(lcwd)
    }
}

// ---------------------------------------------------------------------------
// Listing commands
// ---------------------------------------------------------------------------

pub struct Ls;

#[async_trait]
impl Command for Ls {
    fn name(&self) -> &'static str {
        "ls"
    }

    fn help(&self) -> &'static str {
        "ls [-l -a -R -1 -F -h -d -s -S --sort --time-style -q] [path...] - list remote files"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_list(ctx, args, false, false, false).await
    }
}

pub struct Rels;

#[async_trait]
impl Command for Rels {
    fn name(&self) -> &'static str {
        "rels"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["recls"]
    }

    fn help(&self) -> &'static str {
        "rels [OPTS] [path...] - list remote files, bypassing the listing cache"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_list(ctx, args, false, true, false).await
    }
}

pub struct Cls;

#[async_trait]
impl Command for Cls {
    fn name(&self) -> &'static str {
        "cls"
    }

    fn help(&self) -> &'static str {
        "cls [-1 -a -B -d -F -h -l -q -s -i -I -D --sort --time-style] [path...] - locally formatted listing"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_list(ctx, args, true, false, false).await
    }
}

pub struct Nlist;

#[async_trait]
impl Command for Nlist {
    fn name(&self) -> &'static str {
        "nlist"
    }

    fn help(&self) -> &'static str {
        "nlist [path...] - list plain remote file names"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_list(ctx, args, true, false, true).await
    }
}

pub struct Renlist;

#[async_trait]
impl Command for Renlist {
    fn name(&self) -> &'static str {
        "renlist"
    }

    fn help(&self) -> &'static str {
        "renlist [path...] - list plain remote file names, bypassing the cache"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        run_list(ctx, args, true, true, true).await
    }
}

// ---------------------------------------------------------------------------
// Mutation commands
// ---------------------------------------------------------------------------

pub struct Mkdir;

#[async_trait]
impl Command for Mkdir {
    fn name(&self) -> &'static str {
        "mkdir"
    }

    fn help(&self) -> &'static str {
        "mkdir [-p] [-f] <dir>... - create remote directories"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let mut parents = false;
        let mut force = false;
        let mut dirs = Vec::new();
        for arg in args {
            if arg.starts_with('-') && arg.len() > 1 {
                for c in arg[1..].chars() {
                    match c {
                        'p' => parents = true,
                        'f' => force = true,
                        _ => return fail_msg(ctx, 2, format!("mkdir: unknown option '-{c}'")),
                    }
                }
            } else {
                dirs.push(arg.clone());
            }
        }
        if dirs.is_empty() {
            return fail_msg(ctx, 2, "mkdir: missing directory");
        }
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        for dir in dirs {
            if force {
                if let Ok(entry) = session.fs.stat(&dir).await {
                    if entry.kind == EntryKind::Dir {
                        continue;
                    }
                }
            }
            if let Err(e) = session.fs.mkdir(&dir, parents).await {
                if force && !matches!(e, Error::PermissionDenied(_) | Error::Auth(_)) {
                    if let Ok(entry) = session.fs.stat(&dir).await {
                        if entry.kind == EntryKind::Dir {
                            continue;
                        }
                    }
                }
                return fail(ctx, &e);
            }
        }
        flush_cache(ctx);
        CommandResult::ok()
    }
}

pub struct Rmdir;

#[async_trait]
impl Command for Rmdir {
    fn name(&self) -> &'static str {
        "rmdir"
    }

    fn help(&self) -> &'static str {
        "rmdir <dir>... - remove empty remote directories"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        if args.is_empty() {
            return fail_msg(ctx, 2, "rmdir: missing directory");
        }
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        for dir in args {
            if let Err(e) = session.fs.rmdir(dir).await {
                return fail(ctx, &e);
            }
        }
        flush_cache(ctx);
        CommandResult::ok()
    }
}

/// Recursively collect entries under `path` (bottom-up order for deletion).
async fn collect_tree(ctx: &CommandCtx, session: &RemoteSession, path: &str) -> Result<Vec<Entry>> {
    let mut out = Vec::new();
    let entry = session.fs.stat(path).await?;
    if entry.kind != EntryKind::Dir {
        out.push(entry);
        return Ok(out);
    }
    // Pre-order: parent first, so reversing produces children-before-parents.
    out.push(entry);
    let mut stack = vec![path.to_string()];
    let mut seen = BTreeSet::new();
    while let Some(dir) = stack.pop() {
        if !seen.insert(dir.clone()) {
            continue;
        }
        let entries = list_dir(ctx, session, Some(&dir), false).await?;
        for e in entries {
            if e.kind == EntryKind::Dir {
                stack.push(e.path.clone());
            }
            out.push(e);
        }
    }
    Ok(out)
}

pub struct Rm;

#[async_trait]
impl Command for Rm {
    fn name(&self) -> &'static str {
        "rm"
    }

    fn help(&self) -> &'static str {
        "rm [-r] [-f] <path>... - remove remote files (or directories with -r)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let mut recursive = false;
        let mut force = false;
        let mut paths = Vec::new();
        for arg in args {
            if arg.starts_with('-') && arg.len() > 1 {
                for c in arg[1..].chars() {
                    match c {
                        'r' | 'R' => recursive = true,
                        'f' => force = true,
                        _ => return fail_msg(ctx, 2, format!("rm: unknown option '-{c}'")),
                    }
                }
            } else {
                paths.push(arg.clone());
            }
        }
        if paths.is_empty() {
            return fail_msg(ctx, 2, "rm: missing operand");
        }
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        let mut code = 0;
        for path in paths {
            let to_delete = if recursive {
                match collect_tree(ctx, &session, &path).await {
                    Ok(tree) => tree,
                    Err(_e) if force => {
                        code = 1;
                        continue;
                    }
                    Err(e) => return fail(ctx, &e),
                }
            } else {
                match session.fs.stat(&path).await {
                    Ok(entry) => vec![entry],
                    Err(_e) if force => {
                        code = 1;
                        continue;
                    }
                    Err(_) => {
                        // Still attempt remove() for servers whose stat is limited.
                        vec![Entry::new(basename(&path), path.clone(), EntryKind::File)]
                    }
                }
            };
            // Children before parents: collect_tree pushes the root last, and
            // nested dirs are appended before their own children; reverse for deletion.
            let mut to_delete = to_delete;
            to_delete.reverse();
            for entry in to_delete {
                let res = if entry.kind == EntryKind::Dir {
                    session.fs.rmdir(&entry.path).await
                } else {
                    session.fs.remove(&entry.path).await
                };
                if let Err(e) = res {
                    if force {
                        code = 1;
                    } else {
                        return fail(ctx, &e);
                    }
                }
            }
        }
        flush_cache(ctx);
        CommandResult::code(code)
    }
}

/// Expand remote glob patterns against the current directory.
async fn expand_remote_glob(
    ctx: &CommandCtx,
    session: &RemoteSession,
    patterns: &[String],
    case_insensitive: bool,
) -> Result<Vec<String>> {
    let cwd = session.cwd.read().await.clone();
    let mut found = Vec::new();
    for pattern in patterns {
        let full = remote_path(&cwd, pattern);
        let (dir, pat) = if pattern.contains('/') {
            (dirname(&full), basename(&full))
        } else {
            (cwd.clone(), basename(&full))
        };
        if !moftp_core::path::has_glob(&full) {
            if session.fs.stat(&full).await.is_ok() && !found.contains(&full) {
                found.push(full);
            }
            continue;
        }
        let entries = list_dir(ctx, session, Some(&dir), false).await?;
        for e in entries {
            let matched = glob_match(&pat, &e.name)
                || (!case_insensitive && glob_match(&pat.to_lowercase(), &e.name.to_lowercase()));
            if matched && !found.contains(&e.path) {
                found.push(e.path);
            }
        }
    }
    found.sort();
    Ok(found)
}

pub struct Mrm;

#[async_trait]
impl Command for Mrm {
    fn name(&self) -> &'static str {
        "mrm"
    }

    fn help(&self) -> &'static str {
        "mrm [-i] <glob>... - remove all remote files matching glob patterns"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let mut case_insensitive = false;
        let mut patterns = Vec::new();
        for arg in args {
            if arg == "-i" {
                case_insensitive = true;
            } else if arg.starts_with('-') {
                return fail_msg(ctx, 2, format!("mrm: unknown option '{arg}'"));
            } else {
                patterns.push(arg.clone());
            }
        }
        if patterns.is_empty() {
            return fail_msg(ctx, 2, "mrm: missing pattern");
        }
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        let matches = match expand_remote_glob(ctx, &session, &patterns, case_insensitive).await {
            Ok(m) => m,
            Err(e) => return fail(ctx, &e),
        };
        if matches.is_empty() {
            return fail_msg(ctx, 1, "mrm: No such file");
        }
        for path in matches {
            if let Err(e) = session.fs.remove(&path).await {
                return fail(ctx, &e);
            }
        }
        flush_cache(ctx);
        CommandResult::ok()
    }
}

pub struct Mv;

#[async_trait]
impl Command for Mv {
    fn name(&self) -> &'static str {
        "mv"
    }

    fn help(&self) -> &'static str {
        "mv <from> <to> - rename or move a remote file"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        if args.len() != 2 {
            return fail_msg(ctx, 2, "mv: usage: mv <from> <to>");
        }
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        let mut to = args[1].clone();
        if let Ok(entry) = session.fs.stat(&to).await {
            if entry.kind == EntryKind::Dir {
                to = join_remote(&to, &basename(&args[0]));
            }
        }
        match session.fs.rename(&args[0], &to).await {
            Ok(()) => {
                flush_cache(ctx);
                CommandResult::ok()
            }
            Err(e) => fail(ctx, &e),
        }
    }
}

pub struct Mmv;

#[async_trait]
impl Command for Mmv {
    fn name(&self) -> &'static str {
        "mmv"
    }

    fn help(&self) -> &'static str {
        "mmv [-O dir] <glob> <target> - move all remote files matching glob"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let mut target_dir: Option<String> = None;
        let mut rest = args.to_vec();
        if rest.first().map(String::as_str) == Some("-O") {
            if rest.len() < 4 {
                return fail_msg(ctx, 2, "mmv: -O requires a destination directory");
            }
            target_dir = Some(rest[1].clone());
            rest.drain(..2);
        }
        if rest.len() != 2 {
            return fail_msg(ctx, 2, "mmv: usage: mmv [-O dir] <glob> <target>");
        }
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        let matches = match expand_remote_glob(ctx, &session, &[rest[0].clone()], false).await {
            Ok(m) => m,
            Err(e) => return fail(ctx, &e),
        };
        if matches.is_empty() {
            return fail_msg(ctx, 1, "mmv: No such file");
        }
        let dest = target_dir.unwrap_or_else(|| rest[1].clone());
        let dest_is_dir = dest.ends_with('/')
            || session
                .fs
                .stat(&dest)
                .await
                .is_ok_and(|e| e.kind == EntryKind::Dir);
        if matches.len() > 1 && !dest_is_dir {
            return fail_msg(
                ctx,
                1,
                "mmv: target must be a directory for multiple matches",
            );
        }
        for path in matches {
            let to = if dest_is_dir {
                join_remote(&dest, &basename(&path))
            } else {
                dest.clone()
            };
            if let Err(e) = session.fs.rename(&path, &to).await {
                return fail(ctx, &e);
            }
        }
        flush_cache(ctx);
        CommandResult::ok()
    }
}

pub struct Ln;

#[async_trait]
impl Command for Ln {
    fn name(&self) -> &'static str {
        "ln"
    }

    fn help(&self) -> &'static str {
        "ln -s <target> <link> - create a symbolic link"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let mut symbolic = false;
        let mut rest = args.to_vec();
        while rest
            .first()
            .is_some_and(|a| a.starts_with('-') && a.len() > 1)
        {
            let flag = rest.remove(0);
            for c in flag[1..].chars() {
                match c {
                    's' => symbolic = true,
                    _ => return fail_msg(ctx, 2, format!("ln: unknown option '-{c}'")),
                }
            }
        }
        if rest.len() != 2 {
            return fail_msg(ctx, 2, "ln: usage: ln -s <target> <link>");
        }
        if !symbolic {
            return fail(
                ctx,
                &Error::Unsupported("hard links are not supported".into()),
            );
        }
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        match session.fs.symlink(&rest[0], &rest[1]).await {
            Ok(()) => {
                flush_cache(ctx);
                CommandResult::ok()
            }
            Err(e) => fail(ctx, &e),
        }
    }
}

/// Parse an octal or symbolic chmod mode (`u+x,go-w,u=rw`) against `current`.
pub fn parse_chmod_mode(spec: &str, current: u32) -> Result<u32> {
    if !spec.is_empty() && spec.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        let mode = u32::from_str_radix(spec, 8)
            .map_err(|_| Error::Command(format!("invalid mode '{spec}'")))?;
        if mode <= 0o7777 {
            return Ok(mode);
        }
        return Err(Error::Command(format!("invalid mode '{spec}'")));
    }
    let mut mode = current & 0o7777;
    for clause in spec.split(',') {
        if clause.is_empty() {
            return Err(Error::Command(format!("invalid mode '{spec}'")));
        }
        let mut who = 0u32;
        let mut op = None;
        let mut perms = String::new();
        for c in clause.chars() {
            if op.is_none() {
                match c {
                    'u' => who |= 4,
                    'g' => who |= 2,
                    'o' => who |= 1,
                    'a' => who |= 7,
                    '+' | '-' | '=' => op = Some(c),
                    _ => return Err(Error::Command(format!("invalid mode '{spec}'"))),
                }
            } else {
                perms.push(c);
            }
        }
        let op = op.ok_or_else(|| Error::Command(format!("invalid mode '{spec}'")))?;
        if who == 0 {
            who = 7;
        }
        let mut bits = 0u32;
        for c in perms.chars() {
            match c {
                'r' => bits |= 0o444,
                'w' => bits |= 0o222,
                'x' | 'X' => bits |= 0o111,
                's' => bits |= 0o6000,
                't' => bits |= 0o1000,
                'u' | 'g' | 'o' => {
                    let src = match c {
                        'u' => (mode >> 6) & 0o7,
                        'g' => (mode >> 3) & 0o7,
                        _ => mode & 0o7,
                    };
                    bits |= src * 0o111;
                }
                _ => return Err(Error::Command(format!("invalid mode '{spec}'"))),
            }
        }
        // Restrict permission bits to the selected `who` classes.
        let mask = if who & 4 != 0 { 0o700 } else { 0 }
            | if who & 2 != 0 { 0o070 } else { 0 }
            | if who & 1 != 0 { 0o007 } else { 0 };
        let special = bits & 0o7000;
        let bits = bits & 0o777 & mask;
        match op {
            '+' => mode |= bits | special,
            '-' => mode &= !(bits | special),
            '=' => {
                mode &= !mask;
                mode |= bits | special;
            }
            _ => unreachable!(),
        }
    }
    Ok(mode & 0o7777)
}

pub struct Chmod;

#[async_trait]
impl Command for Chmod {
    fn name(&self) -> &'static str {
        "chmod"
    }

    fn help(&self) -> &'static str {
        "chmod <octal|symbolic> <path>... - change remote permissions"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        if args.len() < 2 {
            return fail_msg(ctx, 2, "chmod: usage: chmod <mode> <path>...");
        }
        let spec = &args[0];
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        for path in &args[1..] {
            let current = session
                .fs
                .stat(path)
                .await
                .ok()
                .and_then(|e| e.perms)
                .unwrap_or(0o644);
            let mode = match parse_chmod_mode(spec, current) {
                Ok(m) => m,
                Err(e) => return fail(ctx, &e),
            };
            if let Err(e) = session.fs.chmod(path, mode).await {
                return fail(ctx, &e);
            }
        }
        flush_cache(ctx);
        CommandResult::ok()
    }
}

/// Resolve a `user[:group]` specification to numeric uid/gid when possible.
fn parse_owner(spec: &str) -> (Option<u32>, Option<u32>) {
    let (user, group) = spec.split_once(':').unwrap_or((spec, ""));
    let uid = if user.is_empty() {
        None
    } else {
        user.parse::<u32>()
            .ok()
            .or_else(|| lookup_id("/etc/passwd", user))
    };
    let gid = if group.is_empty() {
        None
    } else {
        group
            .parse::<u32>()
            .ok()
            .or_else(|| lookup_id("/etc/group", group))
    };
    (uid, gid)
}

fn lookup_id(file: &str, name: &str) -> Option<u32> {
    let text = std::fs::read_to_string(file).ok()?;
    for line in text.lines() {
        let mut parts = line.split(':');
        let entry = parts.next()?;
        let _pass = parts.next()?;
        let id = parts.next()?;
        if entry == name {
            return id.parse().ok();
        }
    }
    None
}

pub struct Chown;

#[async_trait]
impl Command for Chown {
    fn name(&self) -> &'static str {
        "chown"
    }

    fn help(&self) -> &'static str {
        "chown <user[:group]> <path>... - change remote ownership"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        if args.len() < 2 {
            return fail_msg(ctx, 2, "chown: usage: chown <user[:group]> <path>...");
        }
        let (uid, gid) = parse_owner(&args[0]);
        if uid.is_none() && gid.is_none() {
            return fail_msg(ctx, 1, format!("chown: unknown user/group '{}'", args[0]));
        }
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        for path in &args[1..] {
            if let Err(e) = session.fs.chown(path, uid, gid).await {
                return fail(ctx, &e);
            }
        }
        flush_cache(ctx);
        CommandResult::ok()
    }
}

// ---------------------------------------------------------------------------
// Query / protocol commands
// ---------------------------------------------------------------------------

async fn read_remote(session: &RemoteSession, path: &str, force_gzip: bool) -> Result<Vec<u8>> {
    let mut reader = session.fs.read_range(path, 0, None).await?;
    let mut data = Vec::new();
    reader.read_to_end(&mut data).await?;
    finish_reader(&mut reader).await?;
    if force_gzip || (data.len() >= 2 && data[0] == 0x1f && data[1] == 0x8b) {
        let mut out = Vec::new();
        GzDecoder::new(Cursor::new(data))
            .read_to_end(&mut out)
            .map_err(Error::Io)?;
        Ok(out)
    } else {
        Ok(data)
    }
}

async fn run_cat(ctx: &CommandCtx, args: &[String], gzip: bool, pager: bool) -> CommandResult {
    if args.is_empty() {
        // In a pipeline, `cat` without operands prints its stdin context.
        if let Some(stdin) = ctx.pipe_stdin() {
            let mut all = match stdin.read_all() {
                Ok(data) => data,
                Err(e) => return fail(ctx, &Error::Io(e)),
            };
            if gzip || (all.len() >= 2 && all[0] == 0x1f && all[1] == 0x8b) {
                let mut out = Vec::new();
                if let Err(e) = GzDecoder::new(Cursor::new(all)).read_to_end(&mut out) {
                    return fail(ctx, &Error::Io(e));
                }
                all = out;
            }
            if let Err(e) = ctx.stdout().write_bytes(&all) {
                return fail(ctx, &Error::Io(e));
            }
            return CommandResult::ok();
        }
        return fail_msg(ctx, 2, "cat: missing file operand");
    }
    let session = match current_session(ctx) {
        Ok(s) => s,
        Err(e) => return fail(ctx, &e),
    };
    let mut all = Vec::new();
    for path in args {
        match read_remote(&session, path, gzip).await {
            Ok(mut data) => all.append(&mut data),
            Err(e) => return fail(ctx, &e),
        }
    }
    if pager && ctx.interactive() && std::io::stdout().is_terminal() {
        if let Ok(mut child) = tokio::process::Command::new("more")
            .stdin(std::process::Stdio::piped())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(&all).await;
                drop(stdin);
            }
            let _ = child.wait().await;
            return CommandResult::ok();
        }
    }
    if let Err(e) = ctx.stdout().write_bytes(&all) {
        return fail(ctx, &Error::Io(e));
    }
    CommandResult::ok()
}

macro_rules! cat_cmd {
    ($name:ident, $cmd:literal, $gzip:expr, $pager:expr, $help:literal) => {
        pub struct $name;

        #[async_trait]
        impl Command for $name {
            fn name(&self) -> &'static str {
                $cmd
            }

            fn help(&self) -> &'static str {
                $help
            }

            async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
                run_cat(ctx, args, $gzip, $pager).await
            }
        }
    };
}

cat_cmd!(
    Cat,
    "cat",
    false,
    false,
    "cat <file>... - print remote files (auto-decompresses gzip)"
);
cat_cmd!(
    Zcat,
    "zcat",
    true,
    false,
    "zcat <file>... - print gzip-compressed remote files"
);
cat_cmd!(
    More,
    "more",
    false,
    true,
    "more <file>... - print remote files through a pager"
);
cat_cmd!(
    Zmore,
    "zmore",
    true,
    true,
    "zmore <file>... - page through gzip-compressed remote files"
);

/// Recursively compute sizes for `du`.
struct DuCollector<'a> {
    ctx: &'a CommandCtx,
    session: &'a RemoteSession,
    exclude: Vec<String>,
    all: bool,
    separate_dirs: bool,
    max_depth: Option<usize>,
    count_files: bool,
    out: Vec<(String, u64)>,
}

impl<'a> DuCollector<'a> {
    /// Returns `(total_bytes, file_count)` for `path`.
    async fn walk(&mut self, path: &str, display: &str, depth: usize) -> Result<(u64, u64)> {
        if self
            .exclude
            .iter()
            .any(|p| glob_match(p, path) || glob_match(p, &basename(path)))
        {
            return Ok((0, 0));
        }
        let entry = self.session.fs.stat(path).await?;
        let mut total = if entry.kind == EntryKind::Dir {
            0
        } else {
            entry.size.unwrap_or(0)
        };
        let mut file_count = if entry.kind == EntryKind::Dir { 0 } else { 1 };
        let emit = self.all || entry.kind == EntryKind::Dir;
        let within_depth = self.max_depth.is_none_or(|max| depth <= max);
        if entry.kind == EntryKind::Dir && within_depth {
            let children = list_dir(self.ctx, self.session, Some(path), false).await?;
            for child in children {
                let (child_total, child_files) =
                    Box::pin(self.walk(&child.path, &child.path, depth + 1)).await?;
                file_count += child_files;
                if !self.separate_dirs || child.kind != EntryKind::Dir {
                    total += child_total;
                }
            }
        }
        if emit && within_depth {
            let value = if self.count_files { file_count } else { total };
            self.out.push((display.to_string(), value));
        }
        Ok((total, file_count))
    }
}

pub struct Du;

#[async_trait]
impl Command for Du {
    fn name(&self) -> &'static str {
        "du"
    }

    fn help(&self) -> &'static str {
        "du [-a -b -c -d N -F -h -s -S --exclude=PAT] [dir...] - summarize remote disk usage"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let mut all = false;
        let mut bytes = false;
        let mut total = false;
        let mut max_depth: Option<usize> = None;
        let mut files = false;
        let mut human = false;
        let mut si = false;
        let mut summarize = false;
        let mut separate_dirs = false;
        let mut block_size: Option<u64> = None;
        let mut exclude = Vec::new();
        let mut dirs = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let arg = args[i].as_str();
            match arg {
                "--si" | "-H" => {
                    human = true;
                    si = true;
                }
                "--exclude" => {
                    i += 1;
                    match args.get(i) {
                        Some(p) => exclude.push(p.clone()),
                        None => return fail_msg(ctx, 2, "du: missing --exclude pattern"),
                    }
                }
                "--max-depth" | "-d" => {
                    i += 1;
                    match args.get(i).and_then(|v| v.parse::<usize>().ok()) {
                        Some(n) => max_depth = Some(n),
                        None => return fail_msg(ctx, 2, "du: invalid depth"),
                    }
                }
                "--block-size" => {
                    i += 1;
                    match args.get(i).and_then(|v| v.parse::<u64>().ok()) {
                        Some(n) if n > 0 => block_size = Some(n),
                        _ => return fail_msg(ctx, 2, "du: invalid block size"),
                    }
                }
                other if other.starts_with("--exclude=") => {
                    exclude.push(other.trim_start_matches("--exclude=").to_string());
                }
                other if other.starts_with("--max-depth=") => {
                    match other.trim_start_matches("--max-depth=").parse::<usize>() {
                        Ok(n) => max_depth = Some(n),
                        Err(_) => return fail_msg(ctx, 2, "du: invalid depth"),
                    }
                }
                other if other.starts_with('-') && other.len() > 1 => {
                    for c in other[1..].chars() {
                        match c {
                            'a' => all = true,
                            'b' => bytes = true,
                            'c' => total = true,
                            'F' => files = true,
                            'h' => human = true,
                            's' => summarize = true,
                            'S' => separate_dirs = true,
                            'k' => block_size = Some(1024),
                            'm' => block_size = Some(1024 * 1024),
                            _ => return fail_msg(ctx, 2, format!("du: unknown option '-{c}'")),
                        }
                    }
                }
                _ => dirs.push(arg.to_string()),
            }
            i += 1;
        }
        if summarize {
            max_depth = Some(0);
        }
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        let cwd = session.cwd.read().await.clone();
        if dirs.is_empty() {
            dirs.push(".".to_string());
        }
        let mut collector = DuCollector {
            ctx,
            session: &session,
            exclude,
            all,
            separate_dirs,
            max_depth,
            count_files: files,
            out: Vec::new(),
        };
        let mut grand_total = 0u64;
        for dir in &dirs {
            let display = remote_path(&cwd, dir);
            match Box::pin(collector.walk(dir, &display, 0)).await {
                Ok((n, _)) => grand_total += n,
                Err(e) => return fail(ctx, &e),
            }
        }
        collector.out.sort_by(|a, b| a.0.cmp(&b.0));
        collector.out.dedup_by(|a, b| a.0 == b.0);
        let mut lines = Vec::new();
        for (path, value) in &collector.out {
            let shown = if human {
                human_size(*value, si)
            } else if let Some(bs) = block_size.filter(|_| !bytes) {
                (value.div_ceil(bs)).to_string()
            } else {
                value.to_string()
            };
            lines.push(format!("{shown}\t{path}"));
        }
        if total {
            let shown = if human {
                human_size(grand_total, si)
            } else {
                grand_total.to_string()
            };
            lines.push(format!("total\t{shown}"));
        }
        ok_text(lines.join("\n"))
    }
}

pub struct Find;

#[async_trait]
impl Command for Find {
    fn name(&self) -> &'static str {
        "find"
    }

    fn help(&self) -> &'static str {
        "find [-d N] [-l] [dir...] - recursively list remote paths"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let (opts, dirs) = match ListOpts::from_args(args, &[], false, true) {
            Ok(v) => v,
            Err(e) => return fail(ctx, &e),
        };
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        let cwd = session.cwd.read().await.clone();
        let targets = if dirs.is_empty() {
            vec![".".to_string()]
        } else {
            dirs
        };
        let mut found: Vec<Entry> = Vec::new();
        let mut seen = BTreeSet::new();
        for dir in targets {
            let root = remote_path(&cwd, &dir);
            let mut stack = vec![(dir.clone(), root.clone(), 0usize)];
            while let Some((target, display, depth)) = stack.pop() {
                if !seen.insert(display.clone()) {
                    continue;
                }
                let mut entry = match session.fs.stat(&target).await {
                    Ok(e) => e,
                    Err(e) => return fail(ctx, &e),
                };
                if entry.path != display {
                    entry.path = display.clone();
                }
                found.push(entry.clone());
                if entry.kind != EntryKind::Dir {
                    continue;
                }
                // lftp `find -d N` counts directory levels: 0/1 = root only,
                // 2 = root + immediate children, 3 = one more level, etc.
                let depth_limit = opts.max_depth.map(|n| n.saturating_sub(1));
                if depth_limit.is_some_and(|max| depth >= max) {
                    continue;
                }
                let children = match list_dir(ctx, &session, Some(&target), false).await {
                    Ok(c) => c,
                    Err(e) => return fail(ctx, &e),
                };
                for child in children {
                    stack.push((child.path.clone(), child.path, depth + 1));
                }
            }
        }
        found.sort_by(|a, b| a.path.cmp(&b.path));
        found.dedup_by(|a, b| a.path == b.path);
        let style = time_style_for(ctx, &opts);
        let mut out = if opts.long {
            format_entries(&found, &opts, &style)
        } else {
            let mut s = String::new();
            for e in &found {
                s.push_str(&e.path);
                s.push('\n');
            }
            s
        };
        if out.ends_with('\n') {
            out.pop();
        }
        ok_text(out)
    }
}

pub struct Size;

#[async_trait]
impl Command for Size {
    fn name(&self) -> &'static str {
        "size"
    }

    fn help(&self) -> &'static str {
        "size <path>... - print remote file sizes in bytes"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        if args.is_empty() {
            return fail_msg(ctx, 2, "size: missing file operand");
        }
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        let mut lines = Vec::new();
        for path in args {
            match session.fs.size(path).await {
                Ok(n) => lines.push(format!("{n} {path}")),
                Err(e) => return fail(ctx, &e),
            }
        }
        ok_text(lines.join("\n"))
    }
}

pub struct Mdtm;

#[async_trait]
impl Command for Mdtm {
    fn name(&self) -> &'static str {
        "mdtm"
    }

    fn help(&self) -> &'static str {
        "mdtm <path>... - print remote file modification time (UTC)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        if args.is_empty() {
            return fail_msg(ctx, 2, "mdtm: missing file operand");
        }
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        let mut lines = Vec::new();
        for path in args {
            match session.fs.mdtm(path).await {
                Ok(Some(dt)) => lines.push(format!("{} {}", dt.format("%Y-%m-%d %H:%M:%S"), path)),
                Ok(None) => lines.push(format!("not supported {path}")),
                Err(e) => return fail(ctx, &e),
            }
        }
        ok_text(lines.join("\n"))
    }
}

pub struct Cache;

#[async_trait]
impl Command for Cache {
    fn name(&self) -> &'static str {
        "cache"
    }

    fn help(&self) -> &'static str {
        "cache [stat|on|off|flush|size|expire [N]] - inspect or control the listing cache"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let sub = args.first().map(String::as_str).unwrap_or("stat");
        match sub {
            "stat" => {
                let cache = ctx
                    .runtime
                    .inner
                    .list_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let shared = ctx.settings();
                let settings = shared.read().unwrap_or_else(|e| e.into_inner());
                ok_text(format!(
                    "cache: {} entries, {} bytes cached, limit {} bytes, expire {}s",
                    cache.len(),
                    cache.byte_size(),
                    settings.int("cache:size"),
                    settings.int("cache:expire")
                ))
            }
            "on" | "off" => {
                let value = if sub == "on" { "yes" } else { "no" };
                let shared = ctx.settings();
                let mut s = shared.write().unwrap_or_else(|e| e.into_inner());
                match s.set_str("cache:enable", value) {
                    Ok(()) => CommandResult::ok(),
                    Err(e) => fail(ctx, &e),
                }
            }
            "flush" => {
                flush_cache(ctx);
                CommandResult::ok()
            }
            "size" => {
                if let Some(val) = args.get(1) {
                    let shared = ctx.settings();
                    let mut s = shared.write().unwrap_or_else(|e| e.into_inner());
                    match s.set_str("cache:size", val) {
                        Ok(()) => CommandResult::ok(),
                        Err(e) => fail(ctx, &e),
                    }
                } else {
                    let shared = ctx.settings();
                    let settings = shared.read().unwrap_or_else(|e| e.into_inner());
                    ok_text(settings.int("cache:size").to_string())
                }
            }
            "expire" => {
                if let Some(val) = args.get(1) {
                    let shared = ctx.settings();
                    let mut s = shared.write().unwrap_or_else(|e| e.into_inner());
                    match s.set_str("cache:expire", val) {
                        Ok(()) => CommandResult::ok(),
                        Err(e) => fail(ctx, &e),
                    }
                } else {
                    let shared = ctx.settings();
                    let settings = shared.read().unwrap_or_else(|e| e.into_inner());
                    ok_text(settings.int("cache:expire").to_string())
                }
            }
            _ => fail_msg(ctx, 2, format!("cache: unknown subcommand '{sub}'")),
        }
    }
}

fn validate_raw_command(cmd: &str) -> Result<()> {
    if cmd.contains('\r') || cmd.contains('\n') {
        return Err(Error::Command(
            "raw command must not contain CR or LF".into(),
        ));
    }
    Ok(())
}

pub struct Quote;

#[async_trait]
impl Command for Quote {
    fn name(&self) -> &'static str {
        "quote"
    }

    fn help(&self) -> &'static str {
        "quote <cmd...> - send a raw protocol command"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        if args.is_empty() {
            return fail_msg(ctx, 2, "quote: missing command");
        }
        let cmd = args.join(" ");
        if let Err(e) = validate_raw_command(&cmd) {
            return fail(ctx, &e);
        }
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        if !session.fs.caps().raw_command {
            return fail(ctx, &Error::Unsupported(format!("quote '{cmd}'")));
        }
        tracing::debug!("QUOTE {}", redact_secrets(&cmd));
        match session.fs.raw_command(&cmd).await {
            Ok(resp) => ok_text(redact_secrets(&resp)),
            Err(e) => fail(ctx, &e),
        }
    }
}

pub struct Site;

#[async_trait]
impl Command for Site {
    fn name(&self) -> &'static str {
        "site"
    }

    fn help(&self) -> &'static str {
        "site <cmd...> - send a raw SITE command"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        if args.is_empty() {
            return fail_msg(ctx, 2, "site: missing command");
        }
        let cmd = format!("SITE {}", args.join(" "));
        if let Err(e) = validate_raw_command(&cmd) {
            return fail(ctx, &e);
        }
        let session = match current_session(ctx) {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        if !session.fs.caps().raw_command {
            return fail(
                ctx,
                &Error::Unsupported(format!("site '{}'", args.join(" "))),
            );
        }
        tracing::debug!("{}", redact_secrets(&cmd));
        match session.fs.raw_command(&cmd).await {
            Ok(resp) => ok_text(redact_secrets(&resp)),
            Err(e) => fail(ctx, &e),
        }
    }
}

pub struct Debug;

#[async_trait]
impl Command for Debug {
    fn name(&self) -> &'static str {
        "debug"
    }

    fn help(&self) -> &'static str {
        "debug [0..3|off] - set protocol debug level (sensitive data is redacted)"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let shared = ctx.settings();
        if args.is_empty() {
            let level = shared
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .int("cmd:debug");
            return ok_text(level.to_string());
        }
        let level = match args[0].as_str() {
            "off" => 0,
            other => match other.parse::<u8>() {
                Ok(n) if n <= 3 => n,
                _ => return fail_msg(ctx, 2, format!("debug: invalid level '{}'", args[0])),
            },
        };
        {
            let mut s = shared.write().unwrap_or_else(|e| e.into_inner());
            if let Err(e) = s.set_str("cmd:debug", &level.to_string()) {
                return fail(ctx, &e);
            }
        }
        set_debug_level(level);
        tracing::debug!("debug level set to {level}");
        CommandResult::ok()
    }
}

// ---------------------------------------------------------------------------
// Bookmarks (T9.4)
// ---------------------------------------------------------------------------

pub struct Bookmark;

#[async_trait]
impl Command for Bookmark {
    fn name(&self) -> &'static str {
        "bookmark"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["bmk"]
    }

    fn help(&self) -> &'static str {
        "bookmark [add <name> [loc]|del <name>|list|edit <name> [loc]|import <file>] - manage bookmarks"
    }

    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult {
        let sub = args.first().map(String::as_str).unwrap_or("list");
        let mut store = match BookmarkStore::load() {
            Ok(s) => s,
            Err(e) => return fail(ctx, &e),
        };
        let save_passwords = ctx
            .settings()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .bool("bmk:save-passwords");
        match sub {
            "list" => {
                let lines: Vec<String> = store
                    .list()
                    .iter()
                    .map(|(name, url)| format!("{name}\t{}", redact_secrets(url)))
                    .collect();
                if lines.is_empty() {
                    ok_text("no bookmarks")
                } else {
                    ok_text(lines.join("\n"))
                }
            }
            "add" => {
                let Some(name) = args.get(1) else {
                    return fail_msg(ctx, 2, "bookmark add: missing name");
                };
                let loc = match args.get(2) {
                    Some(l) => normalize_location(l),
                    None => match current_session(ctx) {
                        Ok(s) => format_connection_url(&s.url),
                        Err(_) => {
                            return fail_msg(
                                ctx,
                                2,
                                "bookmark add: missing location and no open session",
                            );
                        }
                    },
                };
                if let Err(e) = store.set(name, &loc) {
                    return fail(ctx, &e);
                }
                if let Err(e) = store.save(save_passwords) {
                    return fail(ctx, &e);
                }
                CommandResult::ok()
            }
            "del" | "delete" => {
                let Some(name) = args.get(1) else {
                    return fail_msg(ctx, 2, "bookmark del: missing name");
                };
                if let Err(e) = store.remove(name) {
                    return fail(ctx, &e);
                }
                if let Err(e) = store.save(save_passwords) {
                    return fail(ctx, &e);
                }
                CommandResult::ok()
            }
            "edit" => {
                let Some(name) = args.get(1) else {
                    return fail_msg(ctx, 2, "bookmark edit: missing name");
                };
                if store.get(name).is_none() {
                    return fail(ctx, &Error::Path(format!("bookmark '{name}' not found")));
                }
                if let Some(loc) = args.get(2) {
                    if let Err(e) = store.set(name, normalize_location(loc)) {
                        return fail(ctx, &e);
                    }
                    if let Err(e) = store.save(save_passwords) {
                        return fail(ctx, &e);
                    }
                    return CommandResult::ok();
                }
                let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_string());
                let status = tokio::process::Command::new(editor)
                    .arg(store.path())
                    .status()
                    .await;
                match status {
                    Ok(s) if s.success() => CommandResult::ok(),
                    Ok(_) => CommandResult::code(1),
                    Err(e) => fail(ctx, &Error::Command(format!("bookmark edit: {e}"))),
                }
            }
            "import" => {
                let Some(file) = args.get(1) else {
                    return fail_msg(ctx, 2, "bookmark import: missing file");
                };
                let path = expand_tilde(file);
                match store.import_from(&path) {
                    Ok(n) => {
                        if let Err(e) = store.save(save_passwords) {
                            return fail(ctx, &e);
                        }
                        ok_text(format!("imported {n} bookmark(s)"))
                    }
                    Err(e) => fail(ctx, &e),
                }
            }
            _ => fail_msg(ctx, 2, format!("bookmark: unknown subcommand '{sub}'")),
        }
    }
}
