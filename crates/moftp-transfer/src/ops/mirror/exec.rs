//! Mirror executor: parallel transfers, deletes, links, permissions,
//! `--on-change`, `--log`, `--dry-run` / `--script` and cancellation cleanup
//! (WBS T6.5, SPEC §5.7–§5.9).

use std::path::Path;
use std::sync::{Arc, Mutex};

use moftp_core::error::{Error, Result};
use moftp_core::path::dirname;
use moftp_core::types::EntryKind;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::ops::{GetOpts, PutOpts, TransferOps};
use crate::session::SessionManager;

use super::scan::{ScanTree, Side};
use super::{MirrorOpts, MirrorResult, OnChangeHandler, PlanTransfer, TransferPlan};

/// Mutable error accumulator shared across scan, plan and execution.
struct ErrorSink<'a> {
    errors: &'a mut Vec<String>,
    aborted: bool,
    op_cancel: CancellationToken,
    max_errors: Option<usize>,
}

impl ErrorSink<'_> {
    fn push(&mut self, e: Error) {
        self.errors.push(e.to_string());
        if self
            .max_errors
            .is_some_and(|limit| self.errors.len() >= limit)
        {
            self.aborted = true;
            self.op_cancel.cancel();
        }
    }

    fn reached_limit(&self) -> bool {
        self.max_errors
            .is_some_and(|limit| self.errors.len() >= limit)
    }
}

/// Execute `plan` (or render its equivalent lftp commands in script mode).
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    plan: &TransferPlan,
    source_tree: &ScanTree,
    target_tree: &ScanTree,
    source: &Side,
    target: &Side,
    manager: &Arc<SessionManager>,
    opts: &MirrorOpts,
    cancel: &CancellationToken,
    on_change: &Arc<Mutex<Option<Arc<dyn OnChangeHandler>>>>,
    errors: &mut Vec<String>,
) -> Result<MirrorResult> {
    let mut result = MirrorResult::default();
    let commands = render_commands(plan, target_tree, source, target, opts);
    let script_text = if commands.is_empty() {
        String::new()
    } else {
        format!("{}\n", commands.join("\n"))
    };

    if opts.is_script_mode() {
        result.script = Some(script_text.clone());
        write_mirror_output(&script_text, opts, &mut result).await?;
        result.errors = errors.clone();
        return Ok(result);
    }
    if let Some(log_path) = &opts.log {
        append_log(log_path, &script_text).await?;
        result.log_path = Some(log_path.clone());
    }

    let op_cancel = cancel.child_token();
    let mut sink = ErrorSink {
        errors,
        aborted: false,
        op_cancel: op_cancel.clone(),
        max_errors: opts.max_errors,
    };

    let do_deletes_first = opts.delete_first;
    if do_deletes_first {
        run_deletes(
            plan,
            target_tree,
            target,
            &op_cancel,
            &mut result,
            &mut sink,
        )
        .await;
    }

    // Create directories (parents first), handling file/dir type conflicts.
    for d in &plan.create_dirs {
        if op_cancel.is_cancelled() {
            break;
        }
        if let Some(existing) = target_tree.get(&d.path) {
            if existing.kind != EntryKind::Dir {
                if let Err(e) = target.remove(&d.path).await {
                    sink.push(e);
                    continue;
                }
            }
        }
        match target.mkdir(&d.path, true).await {
            Ok(()) => result.created_dirs += 1,
            Err(e) => sink.push(e),
        }
    }

    if op_cancel.is_cancelled() {
        cleanup_on_cancel(source, target).await;
        result.aborted = sink.aborted;
        result.errors = sink.errors.clone();
        return Ok(result);
    }

    run_transfers(
        plan,
        source,
        target,
        manager,
        opts,
        &op_cancel,
        &mut result,
        &mut sink,
    )
    .await;

    // Create symlinks (download mode only; plan never includes them for -R).
    for s in &plan.symlinks {
        if op_cancel.is_cancelled() {
            break;
        }
        if let Some(existing) = target_tree.get(&s.link) {
            let rr = if existing.kind == EntryKind::Dir {
                remove_dir_recursive(target, &s.link).await
            } else {
                target.remove(&s.link).await
            };
            if let Err(e) = rr {
                sink.push(e);
                continue;
            }
        }
        match target.symlink(&s.target, &s.link).await {
            Ok(()) => result.created_symlinks += 1,
            Err(e) => sink.push(e),
        }
    }

    if !do_deletes_first {
        run_deletes(
            plan,
            target_tree,
            target,
            &op_cancel,
            &mut result,
            &mut sink,
        )
        .await;
    }

    if opts.remove_source_dirs {
        remove_empty_source_dirs(source_tree, source, &op_cancel, &mut sink).await;
    }

    if op_cancel.is_cancelled() {
        cleanup_on_cancel(source, target).await;
        result.aborted = true;
        result.errors = sink.errors.clone();
        return Ok(result);
    }
    result.aborted = sink.aborted;

    if plan.changes() > 0 {
        if let Some(cmd) = &opts.on_change {
            result.on_change_commands.push(cmd.clone());
            let handler = on_change.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(handler) = handler {
                if let Err(e) = handler.on_change(cmd).await {
                    sink.push(e);
                    result.errors = sink.errors.clone();
                    return Ok(result);
                }
            }
        }
    }

    result.errors = sink.errors.clone();
    Ok(result)
}

/// Render plan actions as lftp-equivalent command lines.
pub fn render_commands(
    plan: &TransferPlan,
    target_tree: &ScanTree,
    source: &Side,
    target: &Side,
    opts: &MirrorOpts,
) -> Vec<String> {
    let mut lines = Vec::new();
    let render_deletes = |lines: &mut Vec<String>| {
        for rel in &plan.deletes {
            let is_dir = target_tree
                .get(rel)
                .is_some_and(|e| e.kind == EntryKind::Dir);
            let prefix = if is_dir { "rm -r" } else { "rm" };
            lines.push(format!("{prefix} {}", target.display_path(rel)));
        }
    };
    if opts.delete_first {
        render_deletes(&mut lines);
    }
    for d in &plan.create_dirs {
        lines.push(format!("mkdir -p {}", target.display_path(&d.path)));
    }
    for t in &plan.transfers {
        lines.push(render_transfer(t, source, target, opts));
    }
    for s in &plan.symlinks {
        lines.push(format!(
            "ln -s {} {}",
            s.target,
            target.display_path(&s.link)
        ));
    }
    if !opts.delete_first {
        render_deletes(&mut lines);
    }
    lines
}

/// Persist `--script=FILE` and `--log=FILE` for a rendered command sequence.
pub async fn write_mirror_output(
    script_text: &str,
    opts: &MirrorOpts,
    result: &mut MirrorResult,
) -> Result<()> {
    if let Some(log_path) = &opts.log {
        append_log(log_path, script_text).await?;
        result.log_path = Some(log_path.clone());
    }
    if let Some(Some(path)) = &opts.script {
        write_script(path, script_text).await?;
        result.script_path = Some(path.clone());
    }
    Ok(())
}

fn render_transfer(t: &PlanTransfer, source: &Side, target: &Side, opts: &MirrorOpts) -> String {
    let mut cmd = if opts.reverse { "put" } else { "get" }.to_string();
    if opts.continue_ {
        cmd.push_str(" -c");
    } else if opts.overwrite != Some(true) {
        cmd.push_str(" -e");
    }
    if opts.ascii {
        cmd.push_str(" -a");
    }
    if let Some(n) = opts.pget_n {
        if !opts.reverse {
            cmd.push_str(&format!(" --use-pget-n={n}"));
        }
    }
    let dir_display = target.display_path(&dirname(&t.target));
    let src_display = if opts.reverse {
        source.full(&t.source)
    } else {
        source.display_path(&t.source)
    };
    format!("{cmd} -O {dir_display} {src_display}")
}

/// A delete entry is a directory if any other delete entry starts with `rel/`.
fn plan_is_dir(rel: &str, deletes: &[String]) -> bool {
    let prefix = format!("{rel}/");
    deletes.iter().any(|d| d.starts_with(&prefix))
}

async fn write_script(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await.map_err(Error::Io)?;
    }
    let mut f = tokio::fs::File::create(path).await.map_err(Error::Io)?;
    f.write_all(text.as_bytes()).await.map_err(Error::Io)?;
    f.flush().await.map_err(Error::Io)
}

async fn append_log(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await.map_err(Error::Io)?;
    }
    let mut f = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
        .map_err(Error::Io)?;
    f.write_all(text.as_bytes()).await.map_err(Error::Io)?;
    f.flush().await.map_err(Error::Io)
}

#[allow(clippy::too_many_arguments)]
async fn run_transfers(
    plan: &TransferPlan,
    source: &Side,
    target: &Side,
    manager: &Arc<SessionManager>,
    opts: &MirrorOpts,
    cancel: &CancellationToken,
    result: &mut MirrorResult,
    sink: &mut ErrorSink<'_>,
) {
    if plan.transfers.is_empty() {
        return;
    }
    let capacity = opts.parallel.max(1);
    let sem = Arc::new(Semaphore::new(capacity));
    let ops = if opts.reverse {
        TransferOps::new(manager.scoped(target.transfer_session()))
    } else {
        TransferOps::new(manager.scoped(source.transfer_session()))
    };
    let mut set = JoinSet::new();
    let mut idx = 0usize;

    loop {
        if cancel.is_cancelled() || idx >= plan.transfers.len() {
            break;
        }
        let permit = match sem.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => break,
        };
        let t = plan.transfers[idx].clone();
        idx += 1;
        let ops = ops.clone();
        let source = source.clone();
        let target = target.clone();
        let cancel = cancel.clone();
        let reverse = opts.reverse;
        let continue_ = opts.continue_;
        let pget_n = opts.pget_n;
        let remove_source = opts.remove_source_files || opts.remove_source_dirs;
        // Without -c, mirror replaces target content; erasing also avoids
        // `get`/`put`'s partial-file resume short-circuit.
        let erase_target = !continue_ && opts.overwrite != Some(true);
        let overwrite_in_place = !continue_ && opts.overwrite == Some(true);
        let ascii = opts.ascii;
        let no_perms = opts.no_perms;
        let allow_suid = opts.allow_suid;
        let allow_chown = opts.allow_chown;

        set.spawn(async move {
            let _permit = permit;
            if cancel.is_cancelled() {
                return Err(Error::Aborted);
            }
            if reverse {
                let local = source.to_disk(&t.source);
                ops.put(
                    &local,
                    PutOpts {
                        output: Some(target.full(&t.target)),
                        continue_,
                        erase_target,
                        ascii,
                        remove_source,
                        cancel: cancel.clone(),
                        ..Default::default()
                    },
                )
                .await?;
                if allow_chown {
                    if let Ok(meta) = std::fs::metadata(&local) {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::MetadataExt;
                            let _ = target
                                .chown(&t.target, Some(meta.uid()), Some(meta.gid()))
                                .await;
                        }
                    }
                }
            } else {
                ops.get(
                    &source.full(&t.source),
                    GetOpts {
                        output: Some(target.to_disk(&t.target)),
                        continue_,
                        erase_target,
                        overwrite_in_place,
                        ascii,
                        pget_n,
                        remove_source,
                        cancel: cancel.clone(),
                        ..Default::default()
                    },
                )
                .await?;
            }
            if !no_perms {
                if let Some(mode) = t.perms {
                    let mode = if allow_suid {
                        mode & 0o7777
                    } else {
                        mode & 0o777
                    };
                    match target.chmod(&t.target, mode).await {
                        Ok(()) => {}
                        Err(Error::Unsupported(_)) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            Ok(())
        });
    }

    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Ok(())) => result.transferred += 1,
            Ok(Err(e)) => {
                if matches!(e, Error::Aborted) {
                    cancel.cancel();
                } else {
                    sink.push(e);
                }
            }
            Err(e) => sink.push(Error::Other(format!("mirror transfer task failed: {e}"))),
        }
    }
}

async fn run_deletes(
    plan: &TransferPlan,
    target_tree: &ScanTree,
    target: &Side,
    cancel: &CancellationToken,
    result: &mut MirrorResult,
    sink: &mut ErrorSink<'_>,
) {
    for rel in &plan.deletes {
        if cancel.is_cancelled() || sink.reached_limit() {
            break;
        }
        let is_dir = target_tree
            .get(rel)
            .is_some_and(|e| e.kind == EntryKind::Dir)
            || plan_is_dir(rel, &plan.deletes);
        let res = if is_dir {
            remove_dir_recursive(target, rel).await
        } else {
            target.remove(rel).await
        };
        match res {
            Ok(()) => result.deleted += 1,
            Err(e) => sink.push(e),
        }
    }
}

/// Remove a directory and its contents deepest-first.
pub async fn remove_dir_recursive(side: &Side, rel: &str) -> Result<()> {
    let entries = side.list_cached(rel).await?;
    for entry in entries {
        let child = super::scan::ScanTree::entry_rel(rel, &entry.name);
        if entry.kind == EntryKind::Dir {
            Box::pin(remove_dir_recursive(side, &child)).await?;
        } else {
            side.remove(&child).await?;
        }
    }
    side.rmdir(rel).await
}

async fn remove_empty_source_dirs(
    source_tree: &ScanTree,
    source: &Side,
    cancel: &CancellationToken,
    sink: &mut ErrorSink<'_>,
) {
    source.invalidate_cache();
    let mut dirs: Vec<String> = source_tree
        .dirs
        .keys()
        .filter(|p| !p.is_empty())
        .cloned()
        .collect();
    dirs.sort_by(|a, b| {
        b.bytes()
            .filter(|&c| c == b'/')
            .count()
            .cmp(&a.bytes().filter(|&c| c == b'/').count())
    });
    for rel in dirs {
        if cancel.is_cancelled() {
            break;
        }
        match source.list_cached(&rel).await {
            Ok(entries) if entries.is_empty() => match source.rmdir(&rel).await {
                Ok(()) => {}
                Err(Error::Path(_)) => {}
                Err(e) => sink.push(e),
            },
            Ok(_) => {}
            Err(Error::Path(_)) => {}
            Err(e) => sink.push(e),
        }
    }
}

/// Remove leftover `.moftp-tmp-*` / `.moftp-part-*` / pget status files
/// under either side's local root when cancellation occurs.
async fn cleanup_on_cancel(source: &Side, target: &Side) {
    for side in [source, target] {
        if !side.is_local() {
            continue;
        }
        let root = side.to_disk("");
        let _ = tokio::task::spawn_blocking(move || {
            for item in walkdir::WalkDir::new(&root).into_iter().flatten() {
                if !item.file_type().is_file() {
                    continue;
                }
                let name = item.file_name().to_string_lossy();
                if name.starts_with(".moftp-tmp-")
                    || name.starts_with(".moftp-part-")
                    || name.ends_with(".lftp-pget-status")
                {
                    let _ = std::fs::remove_file(item.path());
                }
            }
        })
        .await;
    }
}
