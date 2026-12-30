//! Bidirectional incremental mirror (WBS T6.1–T6.5, SPEC §5.7–§5.9).
//!
//! The module is split into option parsing ([`parse_mirror_args`]), bilateral
//! scanning ([`scan`]), ordered filtering ([`filter`]), difference planning
//! ([`plan`]) and execution ([`exec`]). `--dry-run` and `--script` render their
//! commands from the exact same [`TransferPlan`] used by execution.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use moftp_core::error::{Error, Result};
use moftp_core::local::LocalFs;
use moftp_core::path::{basename, expand_tilde, join_remote, normalize_remote};
use moftp_core::types::{ConnectionUrl, Protocol};
use moftp_core::DynFs;
use tokio_util::sync::CancellationToken;

use crate::ops::common::{link_cancel, settings_read, CancelLink};
use crate::session::{Session, SessionManager};

pub mod exec;
pub mod filter;
pub mod plan;
pub mod scan;

pub use exec::execute;
pub use filter::{apply_filters, is_excluded, FilterKind, FilterMatch, FilterMatcher, FilterRule};
pub use plan::{build_plan, PlanDir, PlanSymlink, PlanTransfer, TransferPlan};
pub use scan::{scan_side, DirNode, ScanResult, ScanTree, Side};

// ---------------------------------------------------------------------------
// Public option / result types (PLAN §2 + T6.1)
// ---------------------------------------------------------------------------

/// Directory recursion policy (`--recursion=MODE`, `-r`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RecursionMode {
    /// Unlimited recursion (default, `--recursion=always`).
    #[default]
    Infinite,
    /// Descend only into directories missing at the target (`--recursion=missing`).
    Missing,
    /// Descend only into directories older than at the target (`--recursion=newer`).
    Newer,
    /// Do not descend into subdirectories (`-r`, `--recursion=never`).
    None,
    /// Stop after `n` directory levels.
    Depth(usize),
}

impl RecursionMode {
    pub fn is_conditional(self) -> bool {
        matches!(self, Self::Missing | Self::Newer)
    }

    pub fn max_depth(self) -> Option<usize> {
        match self {
            Self::None => Some(0),
            Self::Depth(n) => Some(n),
            _ => None,
        }
    }
}

/// Time cutoff for `--newer-than` / `--older-than`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cutoff {
    /// Explicit UTC timestamp.
    Timestamp(DateTime<Utc>),
    /// Local file whose modification time is used.
    File(PathBuf),
}

impl Cutoff {
    /// Resolve the cutoff to a UTC timestamp (truncated to seconds for comparison).
    pub fn resolve(&self) -> Result<DateTime<Utc>> {
        match self {
            Self::Timestamp(t) => Ok(*t),
            Self::File(path) => {
                let meta = std::fs::metadata(path).map_err(|e| {
                    Error::Command(format!("cannot stat cutoff file {}: {e}", path.display()))
                })?;
                let modified = meta.modified().map_err(|e| {
                    Error::Command(format!(
                        "cannot read mtime of cutoff file {}: {e}",
                        path.display()
                    ))
                })?;
                let dur = modified
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|e| Error::Command(format!("invalid cutoff file mtime: {e}")))?;
                DateTime::<Utc>::from_timestamp(dur.as_secs() as i64, 0)
                    .ok_or_else(|| Error::Command("cutoff file mtime out of range".into()))
            }
        }
    }
}

/// Full option set for `mirror` (PLAN §2).
#[derive(Clone, Debug)]
pub struct MirrorOpts {
    pub reverse: bool,
    pub delete: bool,
    pub delete_excluded: bool,
    pub delete_first: bool,
    pub continue_: bool,
    pub only_newer: bool,
    pub only_missing: bool,
    pub only_existing: bool,
    pub ignore_time: bool,
    pub ignore_size: bool,
    pub transfer_all: bool,
    pub upload_older: bool,
    pub recursion: RecursionMode,
    pub no_empty_dirs: bool,
    pub no_symlinks: bool,
    pub dereference: bool,
    pub no_perms: bool,
    pub allow_chown: bool,
    pub allow_suid: bool,
    pub no_umask: bool,
    pub filters: Vec<FilterRule>,
    pub parallel: usize,
    pub pget_n: Option<usize>,
    pub newer_than: Option<Cutoff>,
    pub older_than: Option<Cutoff>,
    pub size_range: Option<(Option<u64>, Option<u64>)>,
    pub dry_run: bool,
    /// `None`: no script mode; `Some(None)`: print to stdout (`--script=-`);
    /// `Some(Some(path))`: write commands to `path`.
    pub script: Option<Option<PathBuf>>,
    pub log: Option<PathBuf>,
    pub verbose: u8,
    pub max_errors: Option<usize>,
    /// Command recorded/invoked when the mirror changes anything.
    pub on_change: Option<String>,
    pub loop_: bool,
    pub remove_source_files: bool,
    pub remove_source_dirs: bool,
    pub scan_all_first: bool,
    pub depth_first: bool,
    pub cancel: CancellationToken,
}

impl Default for MirrorOpts {
    fn default() -> Self {
        Self {
            reverse: false,
            delete: false,
            delete_excluded: false,
            delete_first: false,
            continue_: false,
            only_newer: false,
            only_missing: false,
            only_existing: false,
            ignore_time: false,
            ignore_size: false,
            transfer_all: false,
            upload_older: false,
            recursion: RecursionMode::Infinite,
            no_empty_dirs: false,
            no_symlinks: false,
            dereference: false,
            no_perms: false,
            allow_chown: false,
            allow_suid: false,
            no_umask: false,
            filters: Vec::new(),
            parallel: 1,
            pget_n: None,
            newer_than: None,
            older_than: None,
            size_range: None,
            dry_run: false,
            script: None,
            log: None,
            verbose: 0,
            max_errors: None,
            on_change: None,
            loop_: false,
            remove_source_files: false,
            remove_source_dirs: false,
            scan_all_first: false,
            depth_first: false,
            cancel: CancellationToken::new(),
        }
    }
}

impl MirrorOpts {
    /// Reject mutually exclusive option combinations (SPEC §5.7).
    pub fn validate(&self) -> Result<()> {
        if self.only_newer && self.continue_ {
            return Err(Error::Command(
                "mirror: --only-newer (-n) is incompatible with --continue (-c)".into(),
            ));
        }
        if self.only_missing && self.only_existing {
            return Err(Error::Command(
                "mirror: --only-missing and --only-existing are mutually exclusive".into(),
            ));
        }
        if self.only_missing && self.transfer_all {
            return Err(Error::Command(
                "mirror: --only-missing and --transfer-all are mutually exclusive".into(),
            ));
        }
        if self.only_existing && self.transfer_all {
            return Err(Error::Command(
                "mirror: --only-existing and --transfer-all are mutually exclusive".into(),
            ));
        }
        if self.recursion.is_conditional()
            && (self.scan_all_first || self.depth_first || self.no_empty_dirs)
        {
            return Err(Error::Command(
                "mirror: --recursion=missing|newer conflicts with --scan-all-first, \
                 --depth-first and --no-empty-dirs"
                    .into(),
            ));
        }
        if self.dereference && self.no_symlinks {
            return Err(Error::Command(
                "mirror: -L/--dereference and --no-symlinks are mutually exclusive".into(),
            ));
        }
        Ok(())
    }

    /// True when commands must only be emitted, not executed.
    pub fn is_script_mode(&self) -> bool {
        self.dry_run || self.script.is_some()
    }
}

/// Outcome of a mirror run (including `--loop` iterations).
#[derive(Clone, Debug, Default)]
pub struct MirrorResult {
    pub plan: TransferPlan,
    pub transferred: usize,
    pub deleted: usize,
    pub created_dirs: usize,
    pub created_symlinks: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
    /// True when execution stopped early (`--max-errors` or cancellation).
    pub aborted: bool,
    /// Generated lftp-equivalent command lines (`--dry-run` / `--script`).
    pub script: Option<String>,
    /// Path `--script=FILE` was written to, if any.
    pub script_path: Option<PathBuf>,
    /// Commands recorded for `--on-change=CMD` (one per changed iteration).
    pub on_change_commands: Vec<String>,
    /// Path `--log=FILE` was appended to, if any.
    pub log_path: Option<PathBuf>,
    /// Number of mirror passes performed (always >= 1 on success).
    pub loops: usize,
}

impl MirrorResult {
    pub fn success(&self) -> bool {
        self.errors.is_empty() && !self.aborted
    }

    /// Total number of mutating actions actually performed (0 in script mode).
    pub fn changes(&self) -> usize {
        self.transferred + self.deleted + self.created_dirs + self.created_symlinks
    }
}

/// Async callback invoked by [`MirrorOps`] for `--on-change=CMD`.
#[async_trait]
pub trait OnChangeHandler: Send + Sync {
    async fn on_change(&self, cmd: &str) -> Result<()>;
}

/// Mirror facade bound to a [`SessionManager`].
#[derive(Clone)]
pub struct MirrorOps {
    manager: Arc<SessionManager>,
    on_change: Arc<Mutex<Option<Arc<dyn OnChangeHandler>>>>,
}

impl MirrorOps {
    pub fn new(manager: Arc<SessionManager>) -> Self {
        Self {
            manager,
            on_change: Arc::new(Mutex::new(None)),
        }
    }

    /// Install an optional handler for `--on-change=CMD`. The command is also
    /// always recorded in [`MirrorResult::on_change_commands`] so the CLI can
    /// execute it later even without a handler.
    pub fn set_on_change_handler(&self, handler: Arc<dyn OnChangeHandler>) {
        *self.on_change.lock().unwrap_or_else(|e| e.into_inner()) = Some(handler);
    }

    pub fn manager(&self) -> &Arc<SessionManager> {
        &self.manager
    }

    /// Run `mirror` between `source` and `target` (see SPEC §5.7 for defaults).
    pub async fn mirror(
        &self,
        source: Option<&str>,
        target: Option<&str>,
        opts: MirrorOpts,
    ) -> Result<MirrorResult> {
        opts.validate()?;
        let cancel = opts.cancel.clone();
        let root_cancel = self.manager.cancel_token().child_token();
        let _link: CancelLink = link_cancel(cancel.clone(), root_cancel.clone());
        if root_cancel.is_cancelled() {
            return Err(Error::Aborted);
        }

        let (source_side, target_side) =
            resolve_sides(&self.manager, source, target, opts.reverse).await?;
        if !source_side.is_local() && !target_side.is_local() {
            return Err(Error::Unsupported(
                "mirror between two non-local remote URLs requires FXP".into(),
            ));
        }
        let mut result = MirrorResult::default();
        let max_loops = if opts.loop_ { 1024 } else { 1 };
        let mut iter = 0usize;

        loop {
            if root_cancel.is_cancelled() {
                return Err(Error::Aborted);
            }
            iter += 1;
            source_side.invalidate_cache();
            target_side.invalidate_cache();

            // Create the target root directory if it does not yet exist
            // (lftp does this before scanning); in script mode only emit it.
            let root_exists = target_side.fs.stat(&target_side.root).await.is_ok();
            let mut root_to_create = false;
            if !root_exists {
                if opts.is_script_mode() {
                    root_to_create = true;
                } else {
                    target_side.mkdir("", true).await?;
                }
            }

            let tgt_scan = if root_to_create {
                scan::ScanResult::default()
            } else {
                scan_side(&target_side, None, &opts, false, &root_cancel).await
            };
            let src_scan = scan_side(
                &source_side,
                Some(&tgt_scan.tree),
                &opts,
                opts.dereference,
                &root_cancel,
            )
            .await;
            let mut scan_errors = tgt_scan.errors.clone();
            scan_errors.extend(src_scan.errors);

            let (mut plan, plan_errors) = build_plan(
                &src_scan.tree,
                &tgt_scan.tree,
                &source_side,
                &target_side,
                &opts,
                &root_cancel,
            );
            if root_to_create {
                plan.create_dirs.insert(
                    0,
                    plan::PlanDir {
                        path: String::new(),
                    },
                );
            }
            scan_errors.extend(plan_errors);

            let mut pass = execute(
                &plan,
                &src_scan.tree,
                &tgt_scan.tree,
                &source_side,
                &target_side,
                &self.manager,
                &opts,
                &root_cancel,
                &self.on_change,
                &mut scan_errors,
            )
            .await?;

            if root_cancel.is_cancelled() {
                return Err(Error::Aborted);
            }
            pass.plan = plan.clone();
            pass.skipped = plan.skipped;
            pass.loops = iter;
            result.loops = iter;
            result.transferred += pass.transferred;
            result.deleted += pass.deleted;
            result.created_dirs += pass.created_dirs;
            result.created_symlinks += pass.created_symlinks;
            result.skipped = pass.skipped;
            result.errors.extend(pass.errors.iter().cloned());
            result.aborted |= pass.aborted;
            result.script = pass.script.clone();
            result.script_path = pass.script_path.clone();
            result.log_path = pass.log_path.clone();
            let changes = pass.changes();
            result.on_change_commands.extend(pass.on_change_commands);
            result.plan = plan;

            if let Some(max) = opts.max_errors {
                if result.errors.len() >= max {
                    result.aborted = true;
                    break;
                }
            }
            if !opts.loop_ || !result.success() || changes == 0 || iter >= max_loops {
                break;
            }
        }
        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// T6.1 option parsing
// ---------------------------------------------------------------------------

/// Parse `mirror` command-line arguments in lftp form into
/// `(source, target, MirrorOpts)`, preserving filter rule order.
pub fn parse_mirror_args(args: &[String]) -> Result<(Option<String>, Option<String>, MirrorOpts)> {
    let mut opts = MirrorOpts::default();
    let mut positionals: Vec<String> = Vec::new();
    let mut i = 0usize;
    let mut end_of_opts = false;

    while i < args.len() {
        let arg = args[i].as_str();
        i += 1;
        if end_of_opts || !arg.starts_with('-') || arg == "-" {
            positionals.push(arg.to_string());
            if positionals.len() > 2 {
                return Err(Error::Command(
                    "mirror: too many positional arguments".into(),
                ));
            }
            continue;
        }
        if arg == "--" {
            end_of_opts = true;
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (long, None),
            };
            let val = |inline: Option<String>, i: &mut usize| -> Result<String> {
                match inline {
                    Some(v) => Ok(v),
                    None => {
                        let next = args.get(*i).ok_or_else(|| {
                            Error::Command(format!("mirror: --{name} requires an argument"))
                        })?;
                        *i += 1;
                        Ok(next.clone())
                    }
                }
            };
            match name {
                "reverse" => opts.reverse = true,
                "continue" => opts.continue_ = true,
                "delete" => opts.delete = true,
                "delete-excluded" => {
                    opts.delete = true;
                    opts.delete_excluded = true;
                }
                "delete-first" => opts.delete_first = true,
                "depth-first" => opts.depth_first = true,
                "scan-all-first" => opts.scan_all_first = true,
                "allow-suid" => opts.allow_suid = true,
                "allow-chown" => opts.allow_chown = true,
                "no-umask" => opts.no_umask = true,
                "ignore-time" => opts.ignore_time = true,
                "ignore-size" => opts.ignore_size = true,
                "only-missing" => opts.only_missing = true,
                "only-existing" => opts.only_existing = true,
                "only-newer" => opts.only_newer = true,
                "upload-older" => opts.upload_older = true,
                "transfer-all" => opts.transfer_all = true,
                "no-empty-dirs" => {
                    opts.no_empty_dirs = true;
                    opts.depth_first = true;
                }
                "no-recursion" => opts.recursion = RecursionMode::None,
                "no-symlinks" => opts.no_symlinks = true,
                "no-perms" => opts.no_perms = true,
                "dereference" => opts.dereference = true,
                "overwrite" | "no-overwrite" => {}
                "ascii" => {
                    opts.ignore_size = true;
                }
                "dry-run" | "just-print" => {
                    opts.dry_run = true;
                    opts.script = Some(None);
                }
                "loop" => opts.loop_ = true,
                "use-cache" => {}
                "Remove-source-files" => opts.remove_source_files = true,
                "Remove-source-dirs" | "Move" => {
                    opts.remove_source_dirs = true;
                    opts.remove_source_files = true;
                }
                "recursion" => {
                    let mode = val(inline, &mut i)?;
                    opts.recursion = parse_recursion_mode(&mode)?;
                }
                "include" | "exclude" | "include-glob" | "exclude-glob" => {
                    let pattern = val(inline, &mut i)?;
                    let kind = if name.starts_with("include") {
                        FilterKind::Include
                    } else {
                        FilterKind::Exclude
                    };
                    let matcher = if name.ends_with("glob") {
                        FilterMatcher::glob(&pattern)?
                    } else {
                        FilterMatcher::regex(&pattern)?
                    };
                    opts.filters.push(FilterRule::new(kind, matcher, pattern));
                }
                "include-rx-from" | "include-from" | "exclude-rx-from" | "exclude-from"
                | "include-glob-from" | "exclude-glob-from" => {
                    let file = val(inline, &mut i)?;
                    let kind = if name.starts_with("include") {
                        FilterKind::Include
                    } else {
                        FilterKind::Exclude
                    };
                    let mk = if name.contains("glob") {
                        filter::FromMatcherKind::Glob
                    } else {
                        filter::FromMatcherKind::Regex
                    };
                    opts.filters.extend(filter::load_rules_from_file_sync(
                        kind,
                        mk,
                        Path::new(&file),
                    )?);
                }
                "parallel" => {
                    let n = match inline {
                        Some(v) => parse_positive_usize(&v)?,
                        None => 5,
                    };
                    opts.parallel = n;
                }
                "use-pget" | "use-pget-n" => {
                    let n = match inline {
                        Some(v) => {
                            let s = v.strip_prefix("n=").unwrap_or(&v);
                            parse_positive_usize(s)?
                        }
                        None => 5,
                    };
                    opts.pget_n = Some(n.max(1));
                }
                "newer-than" => opts.newer_than = Some(parse_cutoff(&val(inline, &mut i)?)?),
                "older-than" => opts.older_than = Some(parse_cutoff(&val(inline, &mut i)?)?),
                "size-range" => opts.size_range = Some(parse_size_range(&val(inline, &mut i)?)?),
                "script" => {
                    opts.script = Some(match inline {
                        Some(v) if v == "-" => None,
                        Some(v) => Some(PathBuf::from(v)),
                        None => None,
                    });
                }
                "log" => opts.log = Some(PathBuf::from(val(inline, &mut i)?)),
                "verbose" => match inline {
                    Some(v) => {
                        opts.verbose = v.parse::<u8>().map_err(|_| {
                            Error::Command(format!("mirror: invalid verbose level '{v}'"))
                        })?
                    }
                    None => opts.verbose = opts.verbose.saturating_add(1),
                },
                "max-errors" => {
                    let n = val(inline, &mut i)?;
                    opts.max_errors = Some(n.parse::<usize>().map_err(|_| {
                        Error::Command(format!("mirror: invalid max-errors '{n}'"))
                    })?);
                }
                "on-change" => opts.on_change = Some(val(inline, &mut i)?),
                "file" | "directory" | "O" | "target-directory" | "skip-noaccess" => {
                    let _ = val(inline, &mut i)?;
                }
                _ => {
                    return Err(Error::Command(format!("mirror: unknown option '--{name}'")));
                }
            }
            continue;
        }

        // Short options (clusters like -Rc, -P3, -vvv, -iRX).
        let bytes = arg.as_bytes();
        let mut j = 1usize;
        while j < bytes.len() {
            let c = bytes[j] as char;
            j += 1;
            let rest = &arg[j..];
            let mut take_value = || -> Result<String> {
                if !rest.is_empty() {
                    let v = rest.to_string();
                    j = bytes.len();
                    Ok(v)
                } else {
                    let v = args.get(i).ok_or_else(|| {
                        Error::Command(format!("mirror: option '-{c}' requires an argument"))
                    })?;
                    i += 1;
                    Ok(v.clone())
                }
            };
            match c {
                'R' => opts.reverse = true,
                'c' => opts.continue_ = true,
                'e' => opts.delete = true,
                'n' => opts.only_newer = true,
                'r' => opts.recursion = RecursionMode::None,
                'p' => opts.no_perms = true,
                'L' => opts.dereference = true,
                'a' => {
                    opts.allow_chown = true;
                    opts.allow_suid = true;
                    opts.no_umask = true;
                }
                'v' => opts.verbose = opts.verbose.saturating_add(1),
                'P' => {
                    let n = if rest.is_empty() {
                        match args.get(i) {
                            Some(v) if v.bytes().all(|b| b.is_ascii_digit()) => {
                                i += 1;
                                parse_positive_usize(v)?
                            }
                            _ => 5,
                        }
                    } else {
                        parse_positive_usize(rest)?
                    };
                    j = bytes.len();
                    opts.parallel = n;
                }
                'i' | 'x' | 'I' | 'X' => {
                    let pattern = take_value()?;
                    let kind = if matches!(c, 'i' | 'I') {
                        FilterKind::Include
                    } else {
                        FilterKind::Exclude
                    };
                    let matcher = if matches!(c, 'i' | 'x') {
                        FilterMatcher::regex(&pattern)?
                    } else {
                        FilterMatcher::glob(&pattern)?
                    };
                    opts.filters.push(FilterRule::new(kind, matcher, pattern));
                }
                'N' => opts.newer_than = Some(parse_cutoff(&take_value()?)?),
                _ => return Err(Error::Command(format!("mirror: invalid option '-{c}'"))),
            }
        }
    }

    opts.validate()?;
    let source = positionals.first().cloned();
    let target = positionals.get(1).cloned();
    Ok((source, target, opts))
}

fn parse_positive_usize(s: &str) -> Result<usize> {
    s.parse::<usize>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| Error::Command(format!("mirror: invalid positive integer '{s}'")))
}

fn parse_recursion_mode(mode: &str) -> Result<RecursionMode> {
    let m = mode.trim().to_ascii_lowercase();
    match m.as_str() {
        "always" | "infinite" | "yes" | "true" | "" => Ok(RecursionMode::Infinite),
        "never" | "none" | "no" | "false" => Ok(RecursionMode::None),
        "missing" => Ok(RecursionMode::Missing),
        "newer" => Ok(RecursionMode::Newer),
        _ => {
            if let Some(n) = m.strip_prefix("depth=") {
                return Ok(RecursionMode::Depth(parse_positive_usize(n)?));
            }
            if m.bytes().all(|b| b.is_ascii_digit()) {
                return Ok(RecursionMode::Depth(parse_positive_usize(&m)?));
            }
            Err(Error::Command(format!(
                "mirror: invalid recursion mode '{mode}' (expected always, never, missing, newer)"
            )))
        }
    }
}

fn parse_size_suffix(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let (digits, mult) = if let Some(d) = s.strip_suffix("kib") {
        (d, 1024u64)
    } else if let Some(d) = s.strip_suffix("mib") {
        (d, 1024u64.pow(2))
    } else if let Some(d) = s.strip_suffix("gib") {
        (d, 1024u64.pow(3))
    } else if let Some(d) = s.strip_suffix("kb") {
        (d, 1000u64)
    } else if let Some(d) = s.strip_suffix("mb") {
        (d, 1000u64.pow(2))
    } else if let Some(d) = s.strip_suffix("gb") {
        (d, 1000u64.pow(3))
    } else if let Some(d) = s.strip_suffix('k') {
        (d, 1024u64)
    } else if let Some(d) = s.strip_suffix('m') {
        (d, 1024u64.pow(2))
    } else if let Some(d) = s.strip_suffix('g') {
        (d, 1024u64.pow(3))
    } else if let Some(d) = s.strip_suffix('b') {
        (d, 1u64)
    } else {
        (s.as_str(), 1u64)
    };
    digits.parse::<u64>().ok().map(|n| n.saturating_mul(mult))
}

/// Parse `100K-1M`, `-500K` (upper bound) or `1M-` (lower bound).
pub fn parse_size_range(spec: &str) -> Result<(Option<u64>, Option<u64>)> {
    let spec = spec.trim();
    let (lo, hi) = match spec.split_once('-') {
        Some((lo, hi)) => (lo, hi),
        None => {
            return Err(Error::Command(format!(
                "mirror: invalid size range '{spec}' (expected MIN-MAX, -MAX or MIN-)"
            )))
        }
    };
    let parse_side = |s: &str| -> Result<Option<u64>> {
        if s.trim().is_empty() {
            Ok(None)
        } else {
            parse_size_suffix(s)
                .map(Some)
                .ok_or_else(|| Error::Command(format!("mirror: invalid size in range '{spec}'")))
        }
    };
    let lo = parse_side(lo)?;
    let hi = parse_side(hi)?;
    if lo.is_none() && hi.is_none() {
        return Err(Error::Command(format!("mirror: empty size range '{spec}'")));
    }
    if let (Some(a), Some(b)) = (lo, hi) {
        if a > b {
            return Err(Error::Command(format!(
                "mirror: size range lower bound exceeds upper bound '{spec}'"
            )));
        }
    }
    Ok((lo, hi))
}

/// Parse `now-7days`, `yesterday`, `week ago`, `YYYY-MM-DD`, file path, etc.
pub fn parse_cutoff(spec: &str) -> Result<Cutoff> {
    let trimmed = spec.trim();
    let path = Path::new(trimmed);
    if path.is_file() {
        return Ok(Cutoff::File(path.to_path_buf()));
    }
    let s = trimmed.to_ascii_lowercase();
    let now = Utc::now();
    if s == "now" {
        return Ok(Cutoff::Timestamp(now));
    }
    if s == "today" {
        let d = now.date_naive().and_hms_opt(0, 0, 0).unwrap();
        return Ok(Cutoff::Timestamp(Utc.from_utc_datetime(&d)));
    }
    if s == "yesterday" {
        let d = now
            .date_naive()
            .pred_opt()
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        return Ok(Cutoff::Timestamp(Utc.from_utc_datetime(&d)));
    }
    if let Some(rest) = s.strip_prefix("now-") {
        return Ok(Cutoff::Timestamp(shift(now, rest, -1)?));
    }
    if let Some(rest) = s.strip_prefix("now+") {
        return Ok(Cutoff::Timestamp(shift(now, rest, 1)?));
    }
    if let Some(rest) = s.strip_suffix(" ago") {
        let rest = rest.trim();
        if let Some(rest) = rest.strip_prefix("last ") {
            return Ok(Cutoff::Timestamp(shift(now, rest.trim(), -1)?));
        }
        return Ok(Cutoff::Timestamp(shift(now, rest, -1)?));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(Cutoff::Timestamp(dt.with_timezone(&Utc)));
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        return Ok(Cutoff::Timestamp(Utc.from_utc_datetime(&naive)));
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let naive = date.and_hms_opt(0, 0, 0).unwrap();
        return Ok(Cutoff::Timestamp(Utc.from_utc_datetime(&naive)));
    }
    Err(Error::Command(format!(
        "mirror: cannot parse time specification '{spec}'"
    )))
}

fn shift(now: DateTime<Utc>, spec: &str, sign: i64) -> Result<DateTime<Utc>> {
    let spec = spec.trim();
    let idx = spec
        .find(|c: char| !c.is_ascii_digit() && c != '.' && c != ' ')
        .unwrap_or(spec.len());
    let (num_part, unit_part) = spec.split_at(idx);
    let num = num_part.trim().parse::<f64>().unwrap_or(1.0).max(0.0);
    let unit = unit_part.trim().trim_end_matches('s');
    let secs = match unit {
        "sec" | "second" | "s" => num,
        "min" | "minute" | "m" => num * 60.0,
        "hour" | "hr" | "h" => num * 3600.0,
        "day" | "d" => num * 86400.0,
        "week" | "w" => num * 7.0 * 86400.0,
        "month" => num * 30.0 * 86400.0,
        "year" | "y" => num * 365.0 * 86400.0,
        _ => {
            return Err(Error::Command(format!(
                "mirror: unknown time unit in '{spec}'"
            )))
        }
    };
    let delta = chrono::Duration::seconds((secs as i64).saturating_mul(sign));
    now.checked_add_signed(delta)
        .ok_or_else(|| Error::Command(format!("mirror: time overflow in '{spec}'")))
}

// ---------------------------------------------------------------------------
// Side resolution (source / target as paths or URLs)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Local,
    Remote,
}

impl Role {
    fn opposite(self) -> Self {
        match self {
            Self::Local => Self::Remote,
            Self::Remote => Self::Local,
        }
    }
}

fn url_to_disk_path(url: &ConnectionUrl) -> PathBuf {
    let p = url.path.as_deref().unwrap_or("/");
    expand_tilde(p)
}

fn normalize_disk_path(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let s = if s.starts_with("~") {
        expand_tilde(&s).to_string_lossy().replace('\\', "/")
    } else {
        s
    };
    if Path::new(&s).is_absolute() || s.starts_with('/') {
        normalize_remote(&s)
    } else {
        let abs = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(&s);
        normalize_remote(&abs.to_string_lossy().replace('\\', "/"))
    }
}

fn file_url_for_path(disk: &str) -> ConnectionUrl {
    ConnectionUrl {
        protocol: Protocol::File,
        user: None,
        password: None,
        host: "localhost".into(),
        port: None,
        path: Some(disk.to_string()),
    }
}

fn local_side_from_disk(disk: &str, lcwd: PathBuf, cache_enable: bool) -> Side {
    let disk = normalize_disk_path(Path::new(disk));
    let url = file_url_for_path(&disk);
    let fs: DynFs = Arc::new(LocalFs::new(url.clone()));
    let session = Arc::new(Session::new(
        url,
        Arc::clone(&fs),
        disk.clone(),
        lcwd.clone(),
    ));
    Side::new(fs, disk, session, lcwd, cache_enable)
}

async fn resolve_one_side(
    manager: &Arc<SessionManager>,
    arg: Option<&str>,
    role: Role,
    current: &Arc<Session>,
    default_protocol: Protocol,
) -> Result<Side> {
    let lcwd = current.lcwd.read().await.clone();
    let cache_enable = settings_read(&manager.settings()).bool("cache:enable");
    let Some(arg) = arg else {
        return Ok(match role {
            Role::Local => {
                let disk = lcwd.to_string_lossy().into_owned();
                local_side_from_disk(&disk, lcwd.clone(), cache_enable)
            }
            Role::Remote => {
                let root = current.cwd.read().await.clone();
                Side::new(
                    Arc::clone(&current.fs),
                    root,
                    Arc::clone(current),
                    lcwd.clone(),
                    cache_enable,
                )
            }
        });
    };
    let is_url = arg.contains("://");
    if is_url {
        let url = ConnectionUrl::parse_with_default(arg, default_protocol)?;
        if url.protocol == Protocol::File {
            let disk = url_to_disk_path(&url).to_string_lossy().into_owned();
            return Ok(local_side_from_disk(&disk, lcwd.clone(), cache_enable));
        }
        let session = manager.connect_session(&url).await?;
        let root = match url.path.as_deref() {
            Some(p) if !p.is_empty() => normalize_remote(p),
            _ => session.cwd.read().await.clone(),
        };
        return Ok(Side::new(
            Arc::clone(&session.fs),
            root,
            session,
            lcwd.clone(),
            cache_enable,
        ));
    }

    match role {
        Role::Local => {
            let p = if arg.starts_with('~') {
                expand_tilde(arg)
            } else {
                let path = Path::new(arg);
                if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    lcwd.join(path)
                }
            };
            Ok(local_side_from_disk(
                &p.to_string_lossy(),
                lcwd.clone(),
                cache_enable,
            ))
        }
        Role::Remote => {
            let root = join_remote(&current.cwd.read().await, arg);
            Ok(Side::new(
                Arc::clone(&current.fs),
                root,
                Arc::clone(current),
                lcwd.clone(),
                cache_enable,
            ))
        }
    }
}

/// Derive base name of a source argument (for target omission / trailing slash).
fn source_basename(arg: &str) -> Option<String> {
    let path = if let Some((_, rest)) = arg.split_once("://") {
        let end = rest.find(['?', '#']).unwrap_or(rest.len());
        &rest[..end]
    } else {
        arg
    };
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        return None;
    }
    let name = basename(trimmed);
    if name.is_empty() || name == "." || name == ".." {
        None
    } else {
        Some(name)
    }
}

/// Resolve both sides of a mirror from CLI arguments (SPEC §5.7).
pub async fn resolve_sides(
    manager: &Arc<SessionManager>,
    source: Option<&str>,
    target: Option<&str>,
    reverse: bool,
) -> Result<(Side, Side)> {
    let current = manager.current()?;
    let default_protocol = {
        let shared = manager.settings();
        let s = settings_read(&shared);
        Protocol::from_str_opt(&s.string("cmd:default-protocol")).unwrap_or(Protocol::Ftp)
    };
    let src_role = if reverse { Role::Local } else { Role::Remote };
    let tgt_role = src_role.opposite();

    let src_base = source_basename(source.unwrap_or(""));
    let mut target_str = target.map(str::to_string);
    if let Some(t) = &mut target_str {
        if t.ends_with('/') && t != "/" {
            if let Some(name) = &src_base {
                t.push_str(name);
            }
        }
    } else if let Some(name) = src_base {
        // Omitted target: basename(source) relative to the opposite cwd.
        target_str = Some(name);
    }

    let source_side =
        resolve_one_side(manager, source, src_role, &current, default_protocol).await?;
    let target_side = resolve_one_side(
        manager,
        target_str.as_deref(),
        tgt_role,
        &current,
        default_protocol,
    )
    .await?;
    Ok((source_side, target_side))
}
