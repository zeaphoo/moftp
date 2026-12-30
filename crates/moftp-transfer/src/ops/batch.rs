//! Batch transfers `mget` / `mput`: glob expansion, `-d`, `-P N`, `-c`, `-O`
//! (T5.1).

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use globset::{GlobBuilder, GlobMatcher};
use moftp_core::error::{Error, Result};
use moftp_core::path::{basename, dirname, has_glob, join_remote, normalize_remote};
use moftp_core::DynFs;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::ops::common::{elapsed_since, link_cancel, settings_read, TransferStats};
use crate::ops::{BatchOpts, GetOpts, PutOpts};
use crate::session::SessionManager;

const MAX_DEPTH: usize = 32;

struct RemoteMatch {
    path: String,
    rel_dir: String,
}

struct LocalMatch {
    path: PathBuf,
    rel_dir: PathBuf,
}

/// `mget PATTERN...` (SPEC §5.1 / T5.1).
pub async fn mget(
    manager: &Arc<SessionManager>,
    patterns: &[String],
    opts: BatchOpts,
) -> Result<TransferStats> {
    let start = Instant::now();
    let session = manager.current()?;
    manager.sync_rate_limiter();
    let cancel = manager.cancel_token().child_token();
    let _link = link_cancel(opts.cancel.clone(), cancel.clone());
    if cancel.is_cancelled() {
        return Err(Error::Aborted);
    }
    let cwd = session.cwd.read().await.clone();
    let mut matches: Vec<RemoteMatch> = Vec::new();
    for pat in patterns {
        expand_remote(&session.fs, &cwd, pat, &mut matches).await?;
        if cancel.is_cancelled() {
            return Err(Error::Aborted);
        }
    }
    matches.sort_by(|a, b| a.path.cmp(&b.path));
    matches.dedup_by(|a, b| a.path == b.path);
    if matches.is_empty() {
        return Err(Error::Path("No such file".into()));
    }

    let dest = match &opts.base {
        Some(d) => moftp_core::path::expand_tilde(&d.to_string_lossy()),
        None => {
            let configured =
                settings_read(&manager.settings()).string("xfer:destination-directory");
            if configured.is_empty() {
                session.lcwd.read().await.clone()
            } else {
                moftp_core::path::expand_tilde(&configured)
            }
        }
    };

    let mut jobs = Vec::new();
    for m in matches {
        let name = basename(&m.path);
        let target = if opts.keep_dirs {
            safe_local_join(&dest, &m.rel_dir, &name)?
        } else {
            dest.join(&name)
        };
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(Error::Io)?;
        }
        jobs.push((
            m.path.clone(),
            GetOpts {
                output: Some(target),
                continue_: opts.continue_,
                remove_source: opts.remove_source,
                erase_target: opts.erase_target,
                ascii: opts.ascii,
                cancel: cancel.clone(),
                ..Default::default()
            },
        ));
    }

    let parallel = effective_parallel(manager, opts.parallel);
    let bytes =
        run_parallel(
            &Arc::clone(manager),
            jobs,
            parallel,
            &cancel,
            |manager, remote, gopts| async move {
                crate::ops::single::get(&manager, &remote, gopts).await
            },
        )
        .await?;
    Ok(TransferStats {
        bytes,
        total: None,
        elapsed: elapsed_since(start),
    })
}

/// `mput PATTERN...` (T5.1).
pub async fn mput(
    manager: &Arc<SessionManager>,
    patterns: &[String],
    opts: BatchOpts,
) -> Result<TransferStats> {
    let start = Instant::now();
    let session = manager.current()?;
    manager.sync_rate_limiter();
    let cancel = manager.cancel_token().child_token();
    let _link = link_cancel(opts.cancel.clone(), cancel.clone());
    if cancel.is_cancelled() {
        return Err(Error::Aborted);
    }
    let cwd = session.cwd.read().await.clone();
    let lcwd = session.lcwd.read().await.clone();
    let mut matches: Vec<LocalMatch> = Vec::new();
    for pat in patterns {
        let expanded = moftp_core::path::expand_tilde(&Path::new(pat).to_string_lossy());
        let full = if expanded.is_absolute() {
            expanded
        } else {
            lcwd.join(expanded)
        };
        expand_local(&full, &lcwd, &mut matches)?;
        if cancel.is_cancelled() {
            return Err(Error::Aborted);
        }
    }
    matches.sort_by(|a, b| a.path.cmp(&b.path));
    matches.dedup_by(|a, b| a.path == b.path);
    if matches.is_empty() {
        return Err(Error::Path("No such file".into()));
    }

    let remote_base = opts.remote_base.as_deref().unwrap_or(&cwd);
    let mut jobs = Vec::new();
    for m in matches {
        let name = basename(&m.path.to_string_lossy());
        let target = if opts.keep_dirs {
            let dir = m.rel_dir.to_string_lossy().replace('\\', "/");
            let base = join_remote(remote_base, &dir);
            if !dir.is_empty() {
                session.fs.mkdir(&base, true).await?;
            }
            join_remote(&base, &name)
        } else {
            join_remote(remote_base, &name)
        };
        jobs.push((
            m.path.clone(),
            PutOpts {
                output: Some(target),
                continue_: opts.continue_,
                remove_source: opts.remove_source,
                erase_target: opts.erase_target,
                ascii: opts.ascii,
                cancel: cancel.clone(),
                ..Default::default()
            },
        ));
    }

    let parallel = effective_parallel(manager, opts.parallel);
    let bytes =
        run_parallel(
            &Arc::clone(manager),
            jobs,
            parallel,
            &cancel,
            |manager, local, popts| async move {
                crate::ops::single::put(&manager, &local, popts).await
            },
        )
        .await?;
    Ok(TransferStats {
        bytes,
        total: None,
        elapsed: elapsed_since(start),
    })
}

fn effective_parallel(manager: &SessionManager, requested: usize) -> usize {
    let n = if requested > 0 {
        requested
    } else {
        settings_read(&manager.settings())
            .int("xfer:parallel")
            .max(1) as usize
    };
    n.clamp(1, 256)
}

async fn run_parallel<T, C, Fut, F>(
    manager: &Arc<SessionManager>,
    jobs: Vec<(T, C)>,
    parallel: usize,
    cancel: &CancellationToken,
    op: F,
) -> Result<u64>
where
    T: Send + 'static,
    C: Send + 'static,
    Fut: std::future::Future<Output = Result<TransferStats>> + Send + 'static,
    F: Fn(Arc<SessionManager>, T, C) -> Fut + Send + Sync + 'static,
{
    let sem = Arc::new(Semaphore::new(parallel));
    let op = Arc::new(op);
    let mut set = JoinSet::new();
    for (idx, (payload, cfg)) in jobs.into_iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(Error::Aborted);
        }
        let permit: OwnedSemaphorePermit = Arc::clone(&sem)
            .acquire_owned()
            .await
            .map_err(|e| Error::Other(format!("semaphore closed: {e}")))?;
        let manager = Arc::clone(manager);
        let op = Arc::clone(&op);
        set.spawn(async move {
            let _permit = permit;
            let res = op(manager, payload, cfg).await;
            (idx, res)
        });
    }
    let mut results = Vec::with_capacity(set.len());
    while let Some(joined) = set.join_next().await {
        let (idx, res) = joined.map_err(|e| Error::Other(format!("batch task panicked: {e}")))?;
        results.push((idx, res));
    }
    results.sort_by_key(|(i, _)| *i);
    let mut total = 0u64;
    for (_, res) in results {
        total += res?.bytes;
    }
    Ok(total)
}

fn compile_pattern(pattern: &str) -> Result<Option<GlobMatcher>> {
    if !has_glob(pattern) {
        return Ok(None);
    }
    let matcher = GlobBuilder::new(pattern)
        .literal_separator(true)
        .case_insensitive(false)
        .build()?
        .compile_matcher();
    Ok(Some(matcher))
}

fn matches_pattern(matcher: Option<&GlobMatcher>, literal: &str, rel: &str) -> bool {
    match matcher {
        Some(m) => m.is_match(rel),
        None => rel == literal,
    }
}

/// Longest directory prefix without glob metacharacters, plus the remaining pattern.
fn split_glob_prefix(path: &str) -> (String, String) {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut idx = 0;
    while idx < parts.len() && !has_glob(parts[idx]) {
        idx += 1;
    }
    let prefix = if path.starts_with('/') {
        format!("/{}", parts[..idx].join("/"))
    } else {
        parts[..idx].join("/")
    };
    let base = if prefix.is_empty() {
        ".".to_string()
    } else {
        prefix
    };
    let tail = parts[idx..].join("/");
    (base, tail)
}

fn strip_dir_prefix(path: &str, base: &str) -> String {
    let b = base.trim_end_matches('/');
    if b.is_empty() || b == "." {
        path.trim_start_matches('/').to_string()
    } else if let Some(rest) = path.strip_prefix(b) {
        rest.trim_start_matches('/').to_string()
    } else {
        path.trim_start_matches('/').to_string()
    }
}

async fn expand_remote(
    fs: &DynFs,
    cwd: &str,
    pattern: &str,
    out: &mut Vec<RemoteMatch>,
) -> Result<()> {
    let joined = join_remote(cwd, pattern);
    let (base, tail) = split_glob_prefix(&joined);
    let matcher = compile_pattern(&tail)?;
    let mut stack = vec![(base.clone(), 0usize)];
    let mut visited = std::collections::HashSet::new();
    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DEPTH || !visited.insert(dir.clone()) {
            continue;
        }
        let entries = match fs.list(Some(&dir)).await {
            Ok(e) => e,
            Err(Error::Path(_)) | Err(Error::Remote(_)) => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let rel = strip_dir_prefix(&entry.path, &base);
            let is_dir = entry.kind.is_dir();
            if is_dir {
                if has_glob(&tail) || tail.contains('/') {
                    stack.push((entry.path.clone(), depth + 1));
                }
            } else if matches_pattern(matcher.as_ref(), &tail, &rel) {
                let rel_dir = if let Some(rest) = entry.path.strip_prefix(cwd.trim_end_matches('/'))
                {
                    dirname(rest.trim_start_matches('/'))
                } else {
                    dirname(&entry.path).trim_start_matches('/').to_string()
                };
                out.push(RemoteMatch {
                    path: entry.path.clone(),
                    rel_dir,
                });
            }
        }
    }
    Ok(())
}

fn expand_local(pattern: &Path, root: &Path, out: &mut Vec<LocalMatch>) -> Result<()> {
    let pat_str = pattern.to_string_lossy().replace('\\', "/");
    let (base, tail) = split_glob_prefix(&pat_str);
    let matcher = compile_pattern(&tail)?;
    let base_path = PathBuf::from(&base);
    let follow_tail = has_glob(&tail) && (tail.contains('/') || tail.contains("**"));
    let builder =
        walkdir::WalkDir::new(&base_path).max_depth(if follow_tail { MAX_DEPTH } else { 1 });
    for entry in builder {
        let entry = entry.map_err(|e| Error::Path(format!("{}: {e}", base_path.display())))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(&base_path)
            .unwrap_or(entry.path())
            .to_string_lossy()
            .replace('\\', "/");
        if matches_pattern(matcher.as_ref(), &tail, &rel) {
            let rel_dir = entry
                .path()
                .parent()
                .and_then(|p| p.strip_prefix(root).ok())
                .unwrap_or_else(|| Path::new(""))
                .to_path_buf();
            out.push(LocalMatch {
                path: entry.path().to_path_buf(),
                rel_dir,
            });
        }
    }
    Ok(())
}

/// Join `rel_dir`/`name` onto `root`, rejecting `..` path traversal.
fn safe_local_join(root: &Path, rel_dir: &str, name: &str) -> Result<PathBuf> {
    let mut target = root.to_path_buf();
    for comp in Path::new(rel_dir).components() {
        match comp {
            Component::Normal(s) => target.push(s),
            Component::CurDir => {}
            _ => {
                return Err(Error::Path(format!(
                    "path escapes destination directory: {rel_dir}"
                )))
            }
        }
    }
    if name.contains('/') || name.contains('\\') || name == ".." || name == "." {
        return Err(Error::Path(format!("invalid file name: {name}")));
    }
    target.push(name);
    let _ = normalize_remote(&target.to_string_lossy());
    Ok(target)
}
