//! Difference planner (WBS T6.4, SPEC §5.9).
//!
//! Produces a [`TransferPlan`] shared by execution and `--dry-run` / `--script`.

use std::collections::{BTreeSet, HashSet};

use chrono::{DateTime, Utc};
use moftp_core::types::{Entry, EntryKind};
use tokio_util::sync::CancellationToken;

use super::filter::{apply_filters, is_excluded, FilterMatch};
use super::scan::{mtime_secs, ScanTree, Side};
use super::MirrorOpts;

/// A directory to create on the target side (relative path).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanDir {
    pub path: String,
}

/// A file transfer (paths are relative to each side's mirror root).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanTransfer {
    pub source: String,
    pub target: String,
    pub size: Option<u64>,
    pub resume: bool,
    /// Source permission bits (including type bits), if known.
    pub perms: Option<u32>,
}

/// A symbolic link to create on the target side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanSymlink {
    /// Raw link target stored on the source side.
    pub target: String,
    /// Relative path of the link on the target side.
    pub link: String,
}

/// Complete set of actions required to turn `target` into a mirror of `source`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransferPlan {
    pub create_dirs: Vec<PlanDir>,
    pub transfers: Vec<PlanTransfer>,
    pub deletes: Vec<String>,
    pub symlinks: Vec<PlanSymlink>,
    /// Number of source entries considered but intentionally not copied.
    pub skipped: usize,
}

impl TransferPlan {
    pub fn is_empty(&self) -> bool {
        self.create_dirs.is_empty()
            && self.transfers.is_empty()
            && self.deletes.is_empty()
            && self.symlinks.is_empty()
    }

    pub fn changes(&self) -> usize {
        self.create_dirs.len() + self.transfers.len() + self.deletes.len() + self.symlinks.len()
    }
}

/// True when `rel` is allowed by `--file` / `--directory` selections.
fn selection_included(opts: &MirrorOpts, rel: &str, is_dir: bool) -> bool {
    opts.selection_rules.is_empty()
        || apply_filters(&opts.selection_rules, rel, is_dir) == FilterMatch::Include
}

fn depth(rel: &str) -> usize {
    if rel.is_empty() {
        0
    } else {
        rel.bytes().filter(|&b| b == b'/').count() + 1
    }
}

fn ancestors(rel: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for part in rel.split('/') {
        if part.is_empty() {
            continue;
        }
        if !cur.is_empty() {
            cur.push('/');
        }
        cur.push_str(part);
        if cur != rel {
            out.push(cur.clone());
        }
    }
    out
}

/// Build the transfer plan from two scans. Returns `(plan, errors)`.
pub fn build_plan(
    source: &ScanTree,
    target: &ScanTree,
    source_side: &Side,
    _target_side: &Side,
    opts: &MirrorOpts,
    cancel: &CancellationToken,
) -> (TransferPlan, Vec<String>) {
    let mut plan = TransferPlan::default();
    let mut errors = Vec::new();
    if cancel.is_cancelled() {
        plan.skipped = source.entries.len();
        return (plan, errors);
    }

    let newer_than = match &opts.newer_than {
        Some(c) => match c.resolve() {
            Ok(t) => Some(t),
            Err(e) => {
                errors.push(e.to_string());
                None
            }
        },
        None => None,
    };
    let older_than = match &opts.older_than {
        Some(c) => match c.resolve() {
            Ok(t) => Some(t),
            Err(e) => {
                errors.push(e.to_string());
                None
            }
        },
        None => None,
    };

    // Ordered list of source entries, with directory descendants of excluded
    // directories dropped before any decision is made.
    let mut ordered: Vec<(String, &Entry)> = source
        .entries
        .iter()
        .map(|(rel, entry)| (rel.clone(), entry))
        .collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0));

    let mut kept: Vec<(String, &Entry)> = Vec::new();
    for (rel, entry) in ordered {
        let is_dir = entry.kind == EntryKind::Dir;
        if apply_filters(&opts.filters, &rel, is_dir) == FilterMatch::Exclude
            || !selection_included(opts, &rel, is_dir)
        {
            plan.skipped += 1;
            continue;
        }
        if entry.kind == EntryKind::Link
            && (opts.no_symlinks || (opts.reverse && !opts.dereference))
        {
            plan.skipped += 1;
            continue;
        }
        kept.push((rel, entry));
    }

    // Sort according to traversal policy. `create_dirs` are always emitted
    // parent-first in a separate pass below.
    if opts.depth_first {
        kept.sort_by(|a, b| depth(&b.0).cmp(&depth(&a.0)).then_with(|| a.0.cmp(&b.0)));
    } else {
        kept.sort_by(|a, b| depth(&a.0).cmp(&depth(&b.0)).then_with(|| a.0.cmp(&b.0)));
    }

    let mut needed_dirs: BTreeSet<String> = BTreeSet::new();
    let mut want_dirs: BTreeSet<String> = BTreeSet::new();

    for (rel, entry) in &kept {
        if cancel.is_cancelled() {
            break;
        }
        let is_dir = entry.kind == EntryKind::Dir;
        let t = target.get(rel);

        if is_dir {
            // -r / --recursion=never does not create subdirectory placeholders.
            if opts.recursion.max_depth() != Some(0) {
                want_dirs.insert(rel.clone());
            }
            continue;
        }

        if entry.kind == EntryKind::Link && !opts.dereference {
            // Download mode only: reverse symlinks were skipped above.
            let link_target = entry.link_target.clone().unwrap_or_default();
            let already_same = t.is_some_and(|te| {
                te.kind == EntryKind::Link
                    && te.link_target.as_deref() == Some(link_target.as_str())
            });
            if already_same {
                plan.skipped += 1;
            } else {
                plan.symlinks.push(PlanSymlink {
                    target: link_target,
                    link: rel.clone(),
                });
                for parent in ancestors(rel) {
                    needed_dirs.insert(parent);
                }
            }
            continue;
        }

        if should_transfer(entry, t, opts, newer_than, older_than) {
            plan.transfers.push(PlanTransfer {
                source: rel.clone(),
                target: rel.clone(),
                size: entry.size,
                resume: opts.continue_,
                perms: entry.perms,
            });
            for parent in ancestors(rel) {
                needed_dirs.insert(parent);
            }
        } else {
            plan.skipped += 1;
        }
    }

    // Directories to create: all ancestors of transfers/symlinks, plus empty
    // source dirs unless `--no-empty-dirs`.
    let mut dir_candidates = needed_dirs;
    if !opts.no_empty_dirs {
        dir_candidates.extend(want_dirs);
    }
    let mut create_dirs: Vec<PlanDir> = dir_candidates
        .into_iter()
        .filter(|rel| !target.has_dir(rel))
        .map(|path| PlanDir { path })
        .collect();
    create_dirs.sort_by(|a, b| {
        depth(&a.path)
            .cmp(&depth(&b.path))
            .then_with(|| a.path.cmp(&b.path))
    });
    plan.create_dirs = create_dirs;

    // Deletions on the target side (`--delete` / `--delete-excluded`).
    if opts.delete || opts.delete_excluded {
        let mut kept: HashSet<String> = HashSet::new();
        for (rel, t_entry) in &target.entries {
            let s_entry = source.get(rel);
            let t_is_dir = t_entry.kind == EntryKind::Dir;
            let s_excluded =
                s_entry.is_some_and(|e| is_excluded(&opts.filters, rel, e.kind == EntryKind::Dir));
            let t_excluded = is_excluded(&opts.filters, rel, t_is_dir);
            if !selection_included(opts, rel, t_is_dir) {
                kept.insert(rel.clone());
                for parent in ancestors(rel) {
                    kept.insert(parent);
                }
                continue;
            }
            if !opts.delete_excluded && (s_excluded || t_excluded) {
                kept.insert(rel.clone());
                for parent in ancestors(rel) {
                    kept.insert(parent);
                }
                continue;
            }
            let kind_matches = match (s_entry, t_entry.kind) {
                (Some(s), EntryKind::Dir) => s.kind == EntryKind::Dir,
                (Some(s), _) => s.kind != EntryKind::Dir,
                (None, _) => false,
            };
            if kind_matches && !s_excluded {
                kept.insert(rel.clone());
                for parent in ancestors(rel) {
                    kept.insert(parent);
                }
            }
        }
        // A directory with a source counterpart is kept even if empty.
        for (rel, entry) in &source.entries {
            if entry.kind == EntryKind::Dir
                && target.get(rel).is_some_and(|t| t.kind == EntryKind::Dir)
                && apply_filters(&opts.filters, rel, true) != FilterMatch::Exclude
                && selection_included(opts, rel, true)
            {
                kept.insert(rel.clone());
                for parent in ancestors(rel) {
                    kept.insert(parent);
                }
            }
        }

        let mut deletes: Vec<String> = target
            .entries
            .keys()
            .filter(|rel| !kept.contains(*rel))
            .cloned()
            .collect();
        // Keep only top-level deletions: `rm -r` on a directory removes its subtree.
        let deleted_set: std::collections::HashSet<String> = deletes.iter().cloned().collect();
        deletes.retain(|rel| {
            let mut prefix = String::new();
            for part in rel.split('/') {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
                if prefix != *rel && deleted_set.contains(&prefix) {
                    return false;
                }
            }
            true
        });
        if opts.delete_first {
            // Deepest first so directory removal succeeds bottom-up.
            deletes.sort_by(|a, b| depth(b).cmp(&depth(a)).then_with(|| b.cmp(a)));
        } else {
            deletes.sort();
        }
        if cancel.is_cancelled() {
            deletes.clear();
        }
        plan.deletes = deletes;
    }

    let _ = (source_side, newer_than, older_than);
    (plan, errors)
}

/// Core SPEC §5.9 decision table for a single file entry.
fn should_transfer(
    s: &Entry,
    t: Option<&Entry>,
    opts: &MirrorOpts,
    newer_than: Option<DateTime<Utc>>,
    older_than: Option<DateTime<Utc>>,
) -> bool {
    // Source-side size / mtime cutoff filters.
    if let Some((min, max)) = opts.size_range {
        match s.size {
            Some(sz) => {
                if min.is_some_and(|lo| sz < lo) || max.is_some_and(|hi| sz > hi) {
                    return false;
                }
            }
            None => return false,
        }
    }
    if let Some(cut) = newer_than {
        match mtime_secs(s) {
            Some(m) if m > cut.timestamp() => {}
            _ => return false,
        }
    }
    if let Some(cut) = older_than {
        match mtime_secs(s) {
            Some(m) if m < cut.timestamp() => {}
            _ => return false,
        }
    }

    if opts.only_missing {
        return t.is_none();
    }
    if opts.only_existing && t.is_none() {
        return false;
    }
    if opts.transfer_all {
        return true;
    }
    if opts.only_newer {
        return match t {
            None => true,
            Some(t) => match (mtime_secs(s), mtime_secs(t)) {
                (Some(sm), Some(tm)) => sm > tm,
                _ => false,
            },
        };
    }

    // Reverse-upload protection: do not clobber a newer target unless asked.
    if opts.reverse && !opts.upload_older {
        if let Some(t) = t {
            if let (Some(sm), Some(tm)) = (mtime_secs(s), mtime_secs(t)) {
                if tm > sm {
                    return false;
                }
            }
        }
    }

    let Some(t) = t else {
        return true;
    };
    if t.kind == EntryKind::Dir {
        // Target has a directory where the source has a file.
        return true;
    }

    if opts.ignore_size && opts.ignore_time {
        return false;
    }
    if opts.ignore_size {
        // Ignore size; fall back to mtime comparison (lftp semantics).
        return match (mtime_secs(s), mtime_secs(t)) {
            (Some(sm), Some(tm)) => sm != tm,
            _ => false,
        };
    }
    // Default and --ignore-time: size comparison only (SPEC §5.9).
    match s.size {
        Some(ss) => t.size != Some(ss),
        None => true, // unknown size => cannot judge => transfer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::mirror::Cutoff;
    use chrono::TimeZone;
    use moftp_core::types::Entry;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn local_side() -> Side {
        let url = moftp_core::types::ConnectionUrl {
            protocol: moftp_core::types::Protocol::File,
            user: None,
            password: None,
            host: "localhost".into(),
            port: None,
            path: Some("/tmp".into()),
        };
        let fs: moftp_core::DynFs = Arc::new(moftp_core::local::LocalFs::new(url.clone()));
        let session = Arc::new(crate::session::Session::new(
            url,
            Arc::clone(&fs),
            "/tmp".into(),
            PathBuf::from("/tmp"),
        ));
        Side::new(fs, "/tmp", session, PathBuf::from("/tmp"), false)
    }

    fn entry(rel: &str, size: u64, secs: i64, kind: EntryKind) -> (String, Entry) {
        let mut e = Entry::new(moftp_core::path::basename(rel), format!("/src/{rel}"), kind);
        e.size = Some(size);
        e.modified = Utc.timestamp_opt(secs, 0).single();
        e.perms = Some(0o100644);
        (rel.to_string(), e)
    }

    fn tree(items: Vec<(String, Entry)>) -> ScanTree {
        let mut t = super::super::scan::tree_from_entries(items);
        super::super::scan::ensure_dir_nodes(&mut t);
        t
    }

    fn run(src: ScanTree, tgt: ScanTree, opts: MirrorOpts) -> TransferPlan {
        let l = local_side();
        build_plan(&src, &tgt, &l, &l, &opts, &CancellationToken::new()).0
    }

    const T0: i64 = 1_767_225_600; // 2026-01-01
    const T1: i64 = 1_780_329_600; // 2026-06-01

    #[test]
    fn default_size_diff_transfers_same_size_skips() {
        let src = tree(vec![
            entry("a.txt", 10, T0, EntryKind::File),
            entry("b.txt", 20, T0, EntryKind::File),
        ]);
        let tgt = tree(vec![
            entry("a.txt", 10, T0, EntryKind::File),
            entry("b.txt", 15, T1, EntryKind::File),
        ]);
        let plan = run(src, tgt, MirrorOpts::default());
        assert_eq!(plan.transfers.len(), 1);
        assert_eq!(plan.transfers[0].source, "b.txt");
        assert_eq!(plan.skipped, 1);
    }

    #[test]
    fn only_newer_and_only_missing_and_only_existing() {
        let src = tree(vec![
            entry("newer.txt", 99, T1, EntryKind::File),
            entry("older.txt", 99, T0, EntryKind::File),
            entry("missing.txt", 10, T1, EntryKind::File),
        ]);
        let tgt = tree(vec![
            entry("newer.txt", 10, T0, EntryKind::File),
            entry("older.txt", 10, T1, EntryKind::File),
        ]);

        let plan = run(
            src.clone(),
            tgt.clone(),
            MirrorOpts {
                only_newer: true,
                ..Default::default()
            },
        );
        let names: Vec<_> = plan.transfers.iter().map(|t| t.source.as_str()).collect();
        assert_eq!(names, vec!["missing.txt", "newer.txt"]);

        let plan = run(
            src.clone(),
            tgt.clone(),
            MirrorOpts {
                only_missing: true,
                ..Default::default()
            },
        );
        assert_eq!(plan.transfers.len(), 1);
        assert_eq!(plan.transfers[0].source, "missing.txt");

        let plan = run(
            src.clone(),
            tgt.clone(),
            MirrorOpts {
                only_existing: true,
                ..Default::default()
            },
        );
        let names: Vec<_> = plan.transfers.iter().map(|t| t.source.as_str()).collect();
        assert_eq!(names, vec!["newer.txt", "older.txt"]);

        let plan = run(
            src,
            tgt,
            MirrorOpts {
                transfer_all: true,
                ..Default::default()
            },
        );
        assert_eq!(plan.transfers.len(), 3);
    }

    #[test]
    fn reverse_protects_newer_target_unless_upload_older() {
        let src = tree(vec![entry("a.txt", 10, T0, EntryKind::File)]);
        let tgt = tree(vec![entry("a.txt", 20, T1, EntryKind::File)]);
        let plan = run(
            src.clone(),
            tgt.clone(),
            MirrorOpts {
                reverse: true,
                ..Default::default()
            },
        );
        assert!(plan.transfers.is_empty());
        let plan = run(
            src,
            tgt,
            MirrorOpts {
                reverse: true,
                upload_older: true,
                ..Default::default()
            },
        );
        assert_eq!(plan.transfers.len(), 1);
    }

    #[test]
    fn ignore_size_and_ignore_time() {
        let src = tree(vec![
            entry("same_size_diff_time.txt", 10, T1, EntryKind::File),
            entry("diff_size_same_time.txt", 20, T0, EntryKind::File),
        ]);
        let tgt = tree(vec![
            entry("same_size_diff_time.txt", 10, T0, EntryKind::File),
            entry("diff_size_same_time.txt", 10, T0, EntryKind::File),
        ]);
        let plan = run(
            src.clone(),
            tgt.clone(),
            MirrorOpts {
                ignore_time: true,
                ..Default::default()
            },
        );
        assert_eq!(plan.transfers.len(), 1);
        assert_eq!(plan.transfers[0].source, "diff_size_same_time.txt");

        let plan = run(
            src,
            tgt,
            MirrorOpts {
                ignore_size: true,
                ..Default::default()
            },
        );
        assert_eq!(plan.transfers.len(), 1);
        assert_eq!(plan.transfers[0].source, "same_size_diff_time.txt");
    }

    #[test]
    fn cutoffs_and_size_range() {
        let src = tree(vec![
            entry("small_old.bin", 100, T0, EntryKind::File),
            entry("mid_new.bin", 2048, T1, EntryKind::File),
            entry("big_new.bin", 4 * 1024 * 1024, T1, EntryKind::File),
        ]);
        let tgt = tree(vec![]);
        let plan = run(
            src.clone(),
            tgt.clone(),
            MirrorOpts {
                newer_than: Some(Cutoff::Timestamp(
                    Utc.timestamp_opt(T0 + 10, 0).single().unwrap(),
                )),
                ..Default::default()
            },
        );
        assert_eq!(plan.transfers.len(), 2);
        let plan = run(
            src.clone(),
            tgt.clone(),
            MirrorOpts {
                older_than: Some(Cutoff::Timestamp(
                    Utc.timestamp_opt(T0 + 10, 0).single().unwrap(),
                )),
                ..Default::default()
            },
        );
        assert_eq!(plan.transfers.len(), 1);
        assert_eq!(plan.transfers[0].source, "small_old.bin");

        let plan = run(
            src.clone(),
            tgt.clone(),
            MirrorOpts {
                size_range: Some((Some(1024), Some(1024 * 1024))),
                ..Default::default()
            },
        );
        assert_eq!(plan.transfers.len(), 1);
        assert_eq!(plan.transfers[0].source, "mid_new.bin");
        let plan = run(
            src,
            tgt,
            MirrorOpts {
                size_range: Some((None, Some(1024))),
                ..Default::default()
            },
        );
        assert_eq!(plan.transfers.len(), 1);
        assert_eq!(plan.transfers[0].source, "small_old.bin");
    }

    #[test]
    fn delete_delete_excluded_and_filters() {
        use super::super::filter::{FilterKind, FilterMatcher, FilterRule};
        let src = tree(vec![
            entry("keep.txt", 5, T0, EntryKind::File),
            entry("sub/keep.log", 5, T0, EntryKind::File),
        ]);
        let tgt = tree(vec![
            entry("keep.txt", 5, T0, EntryKind::File),
            entry("stale.txt", 5, T0, EntryKind::File),
            entry("sub/stale.log", 5, T0, EntryKind::File),
            entry("sub/keep.log", 5, T0, EntryKind::File),
        ]);
        let exclude = FilterRule::new(
            FilterKind::Exclude,
            FilterMatcher::glob("*.log").unwrap(),
            "*.log",
        );
        let plan = run(
            src.clone(),
            tgt.clone(),
            MirrorOpts {
                delete: true,
                filters: vec![exclude.clone()],
                ..Default::default()
            },
        );
        assert_eq!(plan.deletes, vec!["stale.txt"]);
        let plan = run(
            src,
            tgt,
            MirrorOpts {
                delete: true,
                delete_excluded: true,
                filters: vec![exclude],
                ..Default::default()
            },
        );
        // --delete-excluded also removes target files matching the exclude rule.
        assert_eq!(
            plan.deletes,
            vec!["stale.txt", "sub/keep.log", "sub/stale.log"]
        );
    }

    #[test]
    fn no_empty_dirs_and_create_dirs_order() {
        let src = tree(vec![
            entry("a", 0, T0, EntryKind::Dir),
            entry("a/b", 0, T0, EntryKind::Dir),
            entry("a/b/c.txt", 5, T0, EntryKind::File),
            entry("empty", 0, T0, EntryKind::Dir),
            entry("empty/x", 5, T0, EntryKind::Dir),
        ]);
        let tgt = tree(vec![]);
        let plan = run(src.clone(), tgt.clone(), MirrorOpts::default());
        assert_eq!(
            plan.create_dirs
                .iter()
                .map(|d| d.path.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "empty", "a/b", "empty/x"]
        );
        let plan = run(
            src,
            tgt,
            MirrorOpts {
                no_empty_dirs: true,
                ..Default::default()
            },
        );
        assert_eq!(
            plan.create_dirs
                .iter()
                .map(|d| d.path.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "a/b"]
        );
    }

    #[test]
    fn symlink_policies() {
        let mut link = Entry::new("link.txt", "/src/link.txt", EntryKind::Link);
        link.link_target = Some("README.txt".into());
        link.modified = Utc.timestamp_opt(T0, 0).single();
        let src = tree(vec![("link.txt".into(), link)]);
        let tgt = tree(vec![]);
        let plan = run(src.clone(), tgt.clone(), MirrorOpts::default());
        assert_eq!(plan.symlinks.len(), 1);
        assert_eq!(plan.symlinks[0].target, "README.txt");
        assert!(plan.transfers.is_empty());

        let plan = run(
            src.clone(),
            tgt.clone(),
            MirrorOpts {
                no_symlinks: true,
                ..Default::default()
            },
        );
        assert!(plan.symlinks.is_empty() && plan.transfers.is_empty());

        let plan = run(
            src,
            tgt,
            MirrorOpts {
                reverse: true,
                ..Default::default()
            },
        );
        assert!(plan.symlinks.is_empty() && plan.transfers.is_empty());
    }
}
