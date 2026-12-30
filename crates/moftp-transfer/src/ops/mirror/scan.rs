//! Bilateral scanning abstraction and recursive directory tree builder
//! (WBS T6.2, SPEC §5.7 / §8).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use moftp_core::error::{Error, Result};
use moftp_core::path::{dirname, expand_tilde, join_remote, normalize_remote};
use moftp_core::types::{Caps, Entry, EntryKind, Protocol};
use moftp_core::DynFs;
use tokio_util::sync::CancellationToken;

use super::{MirrorOpts, RecursionMode};

/// A node in the scanned directory tree.
#[derive(Clone, Debug, Default)]
pub struct DirNode {
    /// Directory path relative to the mirror root (`""` for the root).
    pub path: String,
    /// Entries as returned by the backend `list` call.
    pub entries: Vec<Entry>,
    /// Resolved target when this node is a dereferenced symbolic link to a dir.
    pub symlink_target: Option<String>,
    /// Listing error (if the backend refused to list this directory).
    pub error: Option<String>,
}

/// Flattened view of one side of a mirror.
#[derive(Clone, Debug, Default)]
pub struct ScanTree {
    pub root: DirNode,
    /// Keyed by relative path (e.g. `sub/a.txt`, `sub`); `Entry.path` keeps
    /// the full backend path.
    pub dirs: BTreeMap<String, DirNode>,
    pub entries: BTreeMap<String, Entry>,
}

impl ScanTree {
    pub fn get(&self, rel: &str) -> Option<&Entry> {
        self.entries.get(rel)
    }

    pub fn has_dir(&self, rel: &str) -> bool {
        self.get(rel).is_some_and(|e| e.kind == EntryKind::Dir)
            || (rel.is_empty() && self.dirs.contains_key(""))
    }

    /// Relative path of `entry` inside directory `dir_rel`.
    pub fn entry_rel(dir_rel: &str, name: &str) -> String {
        if dir_rel.is_empty() {
            name.to_string()
        } else {
            format!("{dir_rel}/{name}")
        }
    }
}

/// Scan result carrying collected errors (bounded by `--max-errors`).
#[derive(Clone, Debug, Default)]
pub struct ScanResult {
    pub tree: ScanTree,
    pub errors: Vec<String>,
    /// Directories skipped because listing failed with `--skip-noaccess`.
    pub skipped_noaccess: Vec<String>,
}

/// One side of a mirror: a `DynFs` rooted at `root`, with optional directory
/// listing cache honoring `cache:enable`.
#[derive(Clone)]
pub struct Side {
    pub fs: DynFs,
    /// Absolute path in `fs`'s path namespace.
    pub root: String,
    /// Origin session (URL, auth context).
    pub session: Arc<crate::session::Session>,
    /// Local working directory used by scoped `get`/`put` transfers.
    pub lcwd: PathBuf,
    cache_enable: bool,
    cache: Arc<Mutex<HashMap<String, Vec<Entry>>>>,
}

impl Side {
    pub fn new(
        fs: DynFs,
        root: impl Into<String>,
        session: Arc<crate::session::Session>,
        lcwd: PathBuf,
        cache_enable: bool,
    ) -> Self {
        Self {
            fs,
            root: normalize_remote(&root.into()),
            session,
            lcwd,
            cache_enable,
            cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn is_local(&self) -> bool {
        self.fs.protocol() == Protocol::File
    }

    pub fn caps(&self) -> Caps {
        self.fs.caps()
    }

    /// Full path in this side's namespace for a root-relative path.
    pub fn full(&self, rel: &str) -> String {
        if rel.is_empty() {
            self.root.clone()
        } else {
            join_remote(&self.root, rel)
        }
    }

    /// Root-relative path for a full path in this side's namespace.
    pub fn rel(&self, full: &str) -> String {
        let full = normalize_remote(full);
        let root = self.root.trim_end_matches('/');
        if root.is_empty() || root == "/" {
            return full.trim_start_matches('/').to_string();
        }
        if full == root {
            String::new()
        } else if let Some(rest) = full.strip_prefix(&format!("{root}/")) {
            rest.to_string()
        } else {
            full.trim_start_matches('/').to_string()
        }
    }

    /// lftp-style display path (used in `--dry-run` / `--script` / `--log`).
    pub fn display_path(&self, rel: &str) -> String {
        let full = self.full(rel);
        if self.is_local() {
            format!("file:{full}")
        } else {
            // `full` already carries the path; avoid duplicating url.path.
            let mut url = self.session.url.clone();
            url.path = None;
            let mut base = url.redacted();
            while base.ends_with('/') {
                base.pop();
            }
            format!("{base}{full}")
        }
    }

    pub fn display_full(&self) -> String {
        self.display_path("")
    }

    /// A session carrying this side's fs and root, used for scoped transfers.
    pub fn transfer_session(&self) -> Arc<crate::session::Session> {
        Arc::new(crate::session::Session::new(
            self.session.url.clone(),
            Arc::clone(&self.fs),
            self.root.clone(),
            self.lcwd.clone(),
        ))
    }

    pub fn set_cache_enable(&mut self, enable: bool) {
        self.cache_enable = enable;
    }

    pub fn invalidate_cache(&self) {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub async fn list_cached(&self, rel: &str) -> Result<Vec<Entry>> {
        let full = self.full(rel);
        if self.cache_enable {
            if let Some(hit) = self
                .cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&full)
                .cloned()
            {
                return Ok(hit);
            }
        }
        let entries = self.fs.list(Some(&full)).await?;
        if self.cache_enable {
            self.cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(full, entries.clone());
        }
        Ok(entries)
    }

    pub async fn stat(&self, rel: &str) -> Result<Entry> {
        self.fs.stat(&self.full(rel)).await
    }

    pub async fn mkdir(&self, rel: &str, parents: bool) -> Result<()> {
        let res = self.fs.mkdir(&self.full(rel), parents).await;
        self.invalidate_cache();
        res
    }

    pub async fn rmdir(&self, rel: &str) -> Result<()> {
        let res = self.fs.rmdir(&self.full(rel)).await;
        self.invalidate_cache();
        res
    }

    pub async fn remove(&self, rel: &str) -> Result<()> {
        let res = self.fs.remove(&self.full(rel)).await;
        self.invalidate_cache();
        res
    }

    pub async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let res = self.fs.rename(&self.full(from), &self.full(to)).await;
        self.invalidate_cache();
        res
    }

    pub async fn symlink(&self, target: &str, rel_link: &str) -> Result<()> {
        let res = self.fs.symlink(target, &self.full(rel_link)).await;
        self.invalidate_cache();
        res
    }

    pub async fn readlink(&self, rel: &str) -> Result<String> {
        self.fs.readlink(&self.full(rel)).await
    }

    pub async fn chmod(&self, rel: &str, mode: u32) -> Result<()> {
        self.fs.chmod(&self.full(rel), mode).await
    }

    pub async fn chown(&self, rel: &str, uid: Option<u32>, gid: Option<u32>) -> Result<()> {
        self.fs.chown(&self.full(rel), uid, gid).await
    }

    pub fn to_disk(&self, rel: &str) -> PathBuf {
        expand_tilde(&self.full(rel))
    }
}

/// Truncate a timestamp to whole seconds (SPEC §5.9: uniform second-level mtime).
pub fn mtime_secs(entry: &Entry) -> Option<i64> {
    entry.modified.map(|t| t.timestamp())
}

fn status_err(err: Error, path: &str) -> String {
    format!("{path}: {err}")
}

fn too_many_errors(errors: &[String], opts: &MirrorOpts) -> bool {
    opts.max_errors.is_some_and(|max| errors.len() >= max)
}

/// True when an error indicates missing read/list permission on the source.
pub fn is_noaccess_error(err: &Error) -> bool {
    let s = err.to_string().to_ascii_lowercase();
    s.contains("permission denied")
        || s.contains("access denied")
        || s.contains("eacces")
        || s.contains("no permission")
        || s.contains("not permitted")
        || s.contains("forbidden")
        || (s.contains("550") && !s.contains("not found") && !s.contains("no such file"))
}

/// Source entry has no read permission bits according to its `perms` fact.
fn has_read_access(entry: &Entry) -> bool {
    match entry.perms {
        Some(p) => (p & 0o444) != 0,
        None => true,
    }
}

/// Recursively scan one side. `other_tree` enables `--recursion=missing|newer`.
pub async fn scan_side(
    side: &Side,
    other_tree: Option<&ScanTree>,
    opts: &MirrorOpts,
    dereference: bool,
    cancel: &CancellationToken,
) -> ScanResult {
    let mut result = ScanResult::default();
    let mut chain: Vec<String> = Vec::new();
    let root_key = canonical_key(side, &side.root).await;
    chain.push(root_key);
    scan_dir(
        side,
        "",
        None,
        0,
        opts,
        other_tree,
        dereference,
        &mut chain,
        &mut result,
        cancel,
    )
    .await;
    result
}

#[allow(clippy::too_many_arguments)]
async fn scan_dir(
    side: &Side,
    rel: &str,
    list_override: Option<&str>,
    depth: usize,
    opts: &MirrorOpts,
    other_tree: Option<&ScanTree>,
    dereference: bool,
    chain: &mut Vec<String>,
    result: &mut ScanResult,
    cancel: &CancellationToken,
) {
    if cancel.is_cancelled() || too_many_errors(&result.errors, opts) {
        return;
    }
    let list_path = list_override.unwrap_or(rel);
    let listing = match side.list_cached(list_path).await {
        Ok(v) => v,
        Err(e) => {
            if opts.skip_noaccess && is_noaccess_error(&e) {
                let node = DirNode {
                    path: rel.to_string(),
                    entries: Vec::new(),
                    symlink_target: None,
                    error: None,
                };
                if rel.is_empty() {
                    result.tree.root = node.clone();
                }
                result.tree.dirs.insert(rel.to_string(), node);
                result.skipped_noaccess.push(rel.to_string());
                return;
            }
            let msg = status_err(e, &side.full(rel));
            let node = DirNode {
                path: rel.to_string(),
                entries: Vec::new(),
                symlink_target: None,
                error: Some(msg.clone()),
            };
            if rel.is_empty() {
                result.tree.root = node.clone();
            }
            result.tree.dirs.insert(rel.to_string(), node);
            result.errors.push(msg);
            return;
        }
    };

    let mut node = DirNode {
        path: rel.to_string(),
        entries: listing.clone(),
        symlink_target: None,
        error: None,
    };
    if let Some(target) = list_override {
        node.symlink_target = Some(target.to_string());
    }
    if rel.is_empty() {
        result.tree.root = node.clone();
    }
    result.tree.dirs.insert(rel.to_string(), node);

    for entry in listing {
        if cancel.is_cancelled() || too_many_errors(&result.errors, opts) {
            break;
        }
        let entry_rel = ScanTree::entry_rel(rel, &entry.name);
        if opts.skip_noaccess && !has_read_access(&entry) {
            continue;
        }
        if entry.kind == EntryKind::Link {
            if !dereference {
                result.tree.entries.insert(entry_rel, entry);
                continue;
            }
            match resolve_link(side, &entry, chain).await {
                Ok(resolved) => {
                    if chain.contains(&resolved.canonical) {
                        result
                            .errors
                            .push(format!("symlink loop: {} -> {}", entry.path, resolved.full));
                        continue;
                    }
                    if resolved.entry.kind == EntryKind::Dir {
                        let mut child = resolved.entry;
                        child.name = entry.name.clone();
                        child.path = entry.path.clone();
                        result.tree.entries.insert(entry_rel.clone(), child);
                        result
                            .tree
                            .dirs
                            .entry(entry_rel.clone())
                            .or_default()
                            .symlink_target = Some(resolved.full.clone());
                        chain.push(resolved.canonical.clone());
                        Box::pin(scan_dir(
                            side,
                            &entry_rel,
                            Some(&side.rel(&resolved.full)),
                            depth + 1,
                            opts,
                            other_tree,
                            dereference,
                            chain,
                            result,
                            cancel,
                        ))
                        .await;
                        chain.pop();
                    } else {
                        let mut child = resolved.entry;
                        child.name = entry.name.clone();
                        child.path = entry.path.clone();
                        result.tree.entries.insert(entry_rel, child);
                    }
                }
                Err(e) => {
                    if !(opts.skip_noaccess && is_noaccess_error(&e)) {
                        result.errors.push(status_err(e, &entry.path));
                    }
                }
            }
            continue;
        }

        let is_dir = entry.kind == EntryKind::Dir;
        result.tree.entries.insert(entry_rel.clone(), entry.clone());
        if !is_dir || !should_descend(&entry, &entry_rel, depth, opts, other_tree) {
            continue;
        }
        let canon = canonical_key(side, &entry.path).await;
        if chain.contains(&canon) {
            result
                .errors
                .push(format!("directory loop: {}", entry.path));
            continue;
        }
        chain.push(canon);
        Box::pin(scan_dir(
            side,
            &entry_rel,
            None,
            depth + 1,
            opts,
            other_tree,
            dereference,
            chain,
            result,
            cancel,
        ))
        .await;
        if result.skipped_noaccess.contains(&entry_rel) {
            result.tree.entries.remove(&entry_rel);
            result.tree.dirs.remove(&entry_rel);
        }
        chain.pop();
    }
}

fn should_descend(
    entry: &Entry,
    rel: &str,
    depth: usize,
    opts: &MirrorOpts,
    other_tree: Option<&ScanTree>,
) -> bool {
    match opts.recursion {
        RecursionMode::None => false,
        RecursionMode::Depth(max) => depth < max,
        RecursionMode::Infinite => true,
        RecursionMode::Missing => other_tree.is_some_and(|t| !t.has_dir(rel)),
        RecursionMode::Newer => match other_tree {
            None => true,
            Some(t) => match t.get(rel) {
                None => true,
                Some(target) => match (mtime_secs(entry), mtime_secs(target)) {
                    (Some(s), Some(d)) => s > d,
                    _ => true,
                },
            },
        },
    }
}

struct ResolvedLink {
    full: String,
    entry: Entry,
    canonical: String,
}

async fn resolve_link(side: &Side, entry: &Entry, chain: &[String]) -> Result<ResolvedLink> {
    let mut full = join_remote(
        &dirname(&entry.path),
        entry.link_target.as_deref().unwrap_or(""),
    );
    for _ in 0..8 {
        let canon = canonical_key(side, &full).await;
        if chain.contains(&canon) {
            return Err(Error::Path(format!("symlink loop: {}", entry.path)));
        }
        let stat = side.fs.stat(&full).await?;
        if stat.kind == EntryKind::Link {
            full = join_remote(
                &dirname(&stat.path),
                stat.link_target.as_deref().unwrap_or(""),
            );
            continue;
        }
        return Ok(ResolvedLink {
            full,
            entry: stat,
            canonical: canon,
        });
    }
    Err(Error::Path(format!(
        "too many symlink hops: {}",
        entry.path
    )))
}

async fn canonical_key(side: &Side, full: &str) -> String {
    if side.is_local() {
        let p = expand_tilde(full);
        if let Ok(canon) = tokio::fs::canonicalize(&p).await {
            return canon.to_string_lossy().replace('\\', "/");
        }
    }
    normalize_remote(full)
}

/// Build a `ScanTree` from an explicit listing (used by plan unit tests).
pub fn tree_from_entries(entries: impl IntoIterator<Item = (String, Entry)>) -> ScanTree {
    let mut tree = ScanTree::default();
    tree.dirs.insert(String::new(), DirNode::default());
    for (rel, entry) in entries {
        if entry.kind == EntryKind::Dir {
            tree.dirs
                .entry(rel.clone())
                .or_insert_with(|| DirNode {
                    path: rel.clone(),
                    ..Default::default()
                })
                .path = rel.clone();
        }
        tree.entries.insert(rel, entry);
    }
    tree
}

/// Ensure subtrees of directory entries are represented in `tree.dirs`.
pub fn ensure_dir_nodes(tree: &mut ScanTree) {
    let entries: Vec<(String, Entry)> = tree
        .entries
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (rel, entry) in entries {
        if entry.kind == EntryKind::Dir {
            tree.dirs.entry(rel.clone()).or_insert_with(|| DirNode {
                path: rel,
                ..Default::default()
            });
        }
    }
}
