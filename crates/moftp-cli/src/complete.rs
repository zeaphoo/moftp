//! Asynchronous tab completion for the interactive REPL (WBS T9.3).
//!
//! Completes command names (including aliases and unique prefix
//! abbreviations), user aliases, bookmark names, `set` variables, local paths
//! (including `lcd`-relative paths and `~`), and remote paths fetched through
//! the current session's `RemoteFs::list` with a short-TTL cache.
//!
//! Remote listing is bounded by [`REMOTE_COMPLETION_TIMEOUT`] and runs through
//! a `tokio::runtime::Handle` so a slow/unreachable server degrades to an empty
//! candidate list instead of freezing line editing.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use moftp_core::path::join_remote;
use moftp_core::types::Entry;
use moftp_transfer::session::Session;
use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::validate::{ValidationContext, ValidationResult, Validator};
use rustyline::{Context, Helper, Result as RlResult};

use crate::commands::Runtime;
use crate::config::{home_dir, BookmarkStore};

/// Lifetime of cached remote directory listings used for completion.
pub const REMOTE_COMPLETION_TTL: Duration = Duration::from_secs(5);
/// Maximum time spent waiting for a remote `list()` during completion.
pub const REMOTE_COMPLETION_TIMEOUT: Duration = Duration::from_millis(250);

/// One cached `list()` response with its insertion timestamp.
#[derive(Clone, Debug)]
struct RemoteCacheEntry {
    entries: Vec<Entry>,
    inserted: Instant,
}

/// Short-TTL remote listing cache, shared with [`Runtime`] and flushed by
/// `cache flush`.
#[derive(Debug, Default)]
pub struct CompletionCache {
    map: HashMap<String, RemoteCacheEntry>,
}

impl CompletionCache {
    /// Return cached entries if younger than [`REMOTE_COMPLETION_TTL`].
    pub fn get(&self, key: &str) -> Option<Vec<Entry>> {
        let entry = self.map.get(key)?;
        if entry.inserted.elapsed() >= REMOTE_COMPLETION_TTL {
            return None;
        }
        Some(entry.entries.clone())
    }

    pub fn insert(&mut self, key: &str, entries: Vec<Entry>) {
        self.map.insert(
            key.to_string(),
            RemoteCacheEntry {
                entries,
                inserted: Instant::now(),
            },
        );
    }

    pub fn flush(&mut self) {
        self.map.clear();
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Common aliases accepted by `set` in addition to canonical variable names.
const SET_ALIASES: &[&str] = &[
    "prompt",
    "interactive",
    "default-protocol",
    "debug",
    "ftp:timeout",
    "sftp:timeout",
    "xfer:rate-limit",
    "ftp:use-epsv",
    "mirror:parallel-transfer-count",
];

const LOCAL_COMMANDS: &[&str] = &["lcd", "source", "put", "mput", "reput", "local", "!"];
const REMOTE_COMMANDS: &[&str] = &[
    "cd", "cdup", "ls", "rels", "cls", "nlist", "renlist", "get", "get1", "reget", "pget", "mget",
    "cat", "zcat", "more", "zmore", "du", "find", "size", "mdtm", "rm", "mrm", "mv", "mmv",
    "mkdir", "rmdir", "chmod", "chown", "ln", "mirror", "upload",
];

/// rustyline helper providing context-sensitive completions for moftp.
pub struct MoftpCompleter {
    runtime: Runtime,
    handle: Option<tokio::runtime::Handle>,
}

impl MoftpCompleter {
    pub fn new(runtime: Runtime) -> Self {
        Self {
            runtime,
            handle: tokio::runtime::Handle::try_current().ok(),
        }
    }

    /// Attach an explicit Tokio handle (used by the blocking REPL thread).
    pub fn with_handle(runtime: Runtime, handle: tokio::runtime::Handle) -> Self {
        Self {
            runtime,
            handle: Some(handle),
        }
    }

    /// Compute `(word_start, candidates)` for a synchronous line-editing
    /// context. Also used directly by unit tests.
    pub fn complete_line(&self, line: &str, pos: usize) -> (usize, Vec<Pair>) {
        let pos = pos.min(line.len());
        let (start, prefix, quote) = extract_word(line, pos);
        let words = tokenize_prefix(&line[..start]);
        let cmd = words.first().map(String::as_str).unwrap_or("");
        let arg_index = words.len();
        let mut out = Vec::new();

        if arg_index == 0 {
            self.complete_commands(&prefix, quote, &mut out);
        } else {
            match cmd {
                "alias" => {
                    if arg_index == 1 {
                        self.complete_aliases(&prefix, quote, &mut out);
                    } else {
                        self.complete_commands(&prefix, quote, &mut out);
                    }
                }
                "unalias" => self.complete_aliases(&prefix, quote, &mut out),
                "command" if arg_index == 1 => self.complete_commands(&prefix, quote, &mut out),
                "set" | "unset" => self.complete_variables(&prefix, quote, &mut out),
                "bookmark" => self.complete_bookmark(&words, &prefix, quote, &mut out),
                "open" => {
                    self.complete_bookmarks_for_open(&prefix, quote, &mut out);
                    if prefix.starts_with("file://") || prefix.starts_with('/') {
                        self.complete_local(&prefix, quote, false, &mut out);
                    }
                }
                "lcd" => self.complete_local(&prefix, quote, true, &mut out),
                _ if LOCAL_COMMANDS.contains(&cmd) => {
                    self.complete_local(&prefix, quote, false, &mut out);
                }
                _ if prefix.starts_with("~/") || prefix == "~" => {
                    self.complete_local(&prefix, quote, false, &mut out);
                }
                _ if is_remote_command(cmd) || prefix.starts_with('/') => {
                    self.complete_remote(&prefix, quote, &mut out);
                }
                _ => {}
            }
        }

        out.sort_by(|a, b| a.display.cmp(&b.display));
        out.dedup_by(|a, b| a.replacement == b.replacement);
        (start, out)
    }

    fn complete_commands(&self, prefix: &str, quote: Option<char>, out: &mut Vec<Pair>) {
        let registry = self.runtime.registry();
        let mut names = registry.names();
        names.extend(registry.command_aliases().into_iter().map(|(a, _)| a));
        let alias_map = self.runtime.aliases();
        names.extend(
            alias_map
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .keys()
                .cloned(),
        );
        // Unique prefix abbreviations resolve to their canonical command name.
        if let Ok(cmd) = registry.lookup(prefix) {
            names.push(cmd.name().to_string());
        }
        for name in names {
            if name.starts_with(prefix) {
                push_pair(out, &name, &name, prefix, quote);
            }
        }
    }

    fn complete_aliases(&self, prefix: &str, quote: Option<char>, out: &mut Vec<Pair>) {
        let map = self.runtime.aliases();
        let aliases = map.read().unwrap_or_else(|e| e.into_inner());
        for name in aliases.keys() {
            if name.starts_with(prefix) {
                push_pair(out, name, name, prefix, quote);
            }
        }
    }

    fn complete_variables(&self, prefix: &str, quote: Option<char>, out: &mut Vec<Pair>) {
        let settings = self.settings_snapshot();
        let mut names: Vec<String> = settings
            .entries()
            .map(|(k, _)| k.clone())
            .chain(SET_ALIASES.iter().map(|s| (*s).to_string()))
            .collect();
        names.sort();
        names.dedup();
        for name in names {
            if name.starts_with(prefix) {
                push_pair(out, &name, &name, prefix, quote);
            }
        }
    }

    fn complete_bookmark(
        &self,
        words: &[String],
        prefix: &str,
        quote: Option<char>,
        out: &mut Vec<Pair>,
    ) {
        let sub = words.get(1).map(String::as_str).unwrap_or("");
        match sub {
            "add" => {}
            "del" | "delete" | "edit" | "list" => {
                for (name, _) in BookmarkStore::load().map(|s| s.list()).unwrap_or_default() {
                    if name.starts_with(prefix) {
                        push_pair(out, &name, &name, prefix, quote);
                    }
                }
            }
            _ => {
                for sub in ["add", "del", "edit", "import", "list"] {
                    if sub.starts_with(prefix) {
                        push_pair(out, sub, sub, prefix, quote);
                    }
                }
            }
        }
    }

    fn complete_bookmarks_for_open(&self, prefix: &str, quote: Option<char>, out: &mut Vec<Pair>) {
        let store = match BookmarkStore::load() {
            Ok(s) => s,
            Err(_) => return,
        };
        let (scheme, name_prefix) = if let Some(rest) = prefix.strip_prefix("bm:") {
            ("bm:", rest)
        } else if let Some(rest) = prefix.strip_prefix("bmk:") {
            ("bmk:", rest)
        } else {
            ("", prefix)
        };
        for (name, _) in store.list() {
            if name.starts_with(name_prefix) {
                let full = format!("{scheme}{name}");
                push_pair(out, &full, &full, prefix, quote);
            }
        }
    }

    /// Complete local paths relative to the session's `lcd` (or `~`).
    fn complete_local(
        &self,
        prefix: &str,
        quote: Option<char>,
        dirs_only: bool,
        out: &mut Vec<Pair>,
    ) {
        let base = match self.runtime.sessions().current() {
            Ok(session) => session
                .lcwd
                .try_read()
                .map(|g| g.clone())
                .unwrap_or_else(|_| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))),
            Err(_) => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };
        let (typed_dir, name_prefix, expanded_dir) = split_local_path(prefix, &base);
        let Ok(entries) = std::fs::read_dir(&expanded_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(&name_prefix) {
                continue;
            }
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            if dirs_only && !is_dir {
                continue;
            }
            let display = if is_dir {
                format!("{name}/")
            } else {
                name.clone()
            };
            let replacement = format!("{typed_dir}{display}");
            push_pair(out, &display, &replacement, prefix, quote);
        }
    }

    /// Complete remote paths via the current session with TTL caching.
    fn complete_remote(&self, prefix: &str, quote: Option<char>, out: &mut Vec<Pair>) {
        if !self.settings_snapshot().bool("cmd:remote-completion") {
            return;
        }
        let Ok(session) = self.runtime.sessions().current() else {
            return;
        };
        let (typed_dir, name_prefix, list_dir) = split_remote_path(prefix, &session);
        let key = format!("{}|{}", session.url.key(), list_dir);
        let entries = {
            let cache = self
                .runtime
                .inner
                .completion_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            cache.get(&key)
        };
        let entries = match entries {
            Some(e) => e,
            None => {
                let fetched = self.fetch_remote_entries(&session, &list_dir);
                if !fetched.is_empty() {
                    self.runtime
                        .inner
                        .completion_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(&key, fetched.clone());
                }
                fetched
            }
        };
        for entry in entries {
            if !entry.name.starts_with(&name_prefix) {
                continue;
            }
            let is_dir = entry.kind == moftp_core::types::EntryKind::Dir;
            let display = if is_dir {
                format!("{}/", entry.name)
            } else {
                entry.name.clone()
            };
            let replacement = format!("{typed_dir}{display}");
            push_pair(out, &display, &replacement, prefix, quote);
        }
    }

    /// Fetch `fs.list` with a bounded timeout; never panics on a runtime.
    fn fetch_remote_entries(&self, session: &Arc<Session>, dir: &str) -> Vec<Entry> {
        let session = Arc::clone(session);
        let dir = dir.to_string();
        let fut = async move {
            match tokio::time::timeout(REMOTE_COMPLETION_TIMEOUT, session.fs.list(Some(&dir))).await
            {
                Ok(Ok(entries)) => Some(entries),
                _ => None,
            }
        };
        let result = match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| handle.block_on(fut))
            }
            Ok(_) => {
                // Current-thread runtime: offload to a short-lived thread with
                // its own reactor so the editor is never frozen by a slow server.
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        let _ = tx.send(None);
                        return;
                    };
                    let _ = tx.send(rt.block_on(fut));
                });
                rx.recv_timeout(REMOTE_COMPLETION_TIMEOUT + Duration::from_millis(50))
                    .ok()
                    .flatten()
            }
            Err(_) => self.handle.as_ref().and_then(|h| h.block_on(fut)),
        };
        result.unwrap_or_default()
    }

    fn settings_snapshot(&self) -> moftp_core::settings::Settings {
        self.runtime
            .settings()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

fn is_remote_command(cmd: &str) -> bool {
    REMOTE_COMMANDS.contains(&cmd)
}

/// Find the word currently being edited, handling simple quotes and escapes.
fn extract_word(line: &str, pos: usize) -> (usize, String, Option<char>) {
    let mut start = 0usize;
    let mut quote = None;
    let mut chars = line.char_indices().peekable();
    while let Some((idx, c)) = chars.next() {
        if idx >= pos {
            break;
        }
        if c == '\\' && quote != Some('\'') {
            chars.next();
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            ' ' | '\t' | '\n' | '\r' | ';' | '|' | '&' | '(' | ')' => {
                start = idx + c.len_utf8();
            }
            _ => {}
        }
    }
    let raw = &line[start..pos];
    if let Some(q @ ('\'' | '"')) = raw.chars().next() {
        (
            start + q.len_utf8(),
            raw[q.len_utf8()..].to_string(),
            Some(q),
        )
    } else {
        (start, raw.to_string(), None)
    }
}

/// Tolerant tokenization of `line[..start]` for determining the command word.
fn tokenize_prefix(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quote = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && quote != Some('\'') {
            if let Some(next) = chars.next() {
                cur.push(next);
                in_word = true;
            }
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                in_word = true;
            }
            ' ' | '\t' | '\n' | '\r' => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            ';' | '|' | '&' | '(' | ')' => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
                // A new command begins after a separator.
                words.clear();
            }
            _ => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    words
}

fn push_pair(
    out: &mut Vec<Pair>,
    display: &str,
    replacement: &str,
    prefix: &str,
    quote: Option<char>,
) {
    if !replacement.starts_with(prefix) {
        return;
    }
    let replacement = match quote {
        Some(q) => format!("{replacement}{q}"),
        None if display.contains(char::is_whitespace) => format!("'{replacement}'"),
        None => replacement.to_string(),
    };
    out.push(Pair {
        display: display.to_string(),
        replacement,
    });
}

/// Split a local path into `(typed_dir, name_prefix, directory_to_read)`.
/// `~` expands to the home directory while keeping `~` in the replacement.
fn split_local_path(prefix: &str, lcwd: &Path) -> (String, String, PathBuf) {
    let (typed_dir, name_prefix) = match prefix.rfind('/') {
        Some(idx) => (prefix[..=idx].to_string(), prefix[idx + 1..].to_string()),
        None => (String::new(), prefix.to_string()),
    };
    let expanded_dir = if let Some(rest) = typed_dir.strip_prefix("~/") {
        home_dir().join(rest)
    } else if typed_dir == "~" {
        home_dir()
    } else if typed_dir.starts_with('/') {
        PathBuf::from(&typed_dir)
    } else {
        lcwd.join(&typed_dir)
    };
    (typed_dir, name_prefix, expanded_dir)
}

/// Split a remote path into `(typed_dir, name_prefix, directory_to_list)`.
fn split_remote_path(prefix: &str, session: &Arc<Session>) -> (String, String, String) {
    let (typed_dir, name_prefix) = match prefix.rfind('/') {
        Some(idx) => (prefix[..=idx].to_string(), prefix[idx + 1..].to_string()),
        None => (String::new(), prefix.to_string()),
    };
    let cwd = session
        .cwd
        .try_read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "/".to_string());
    let base = if prefix.starts_with('/') {
        "/"
    } else if let Some(rest) = prefix.strip_prefix("~/") {
        rest
    } else {
        &cwd
    };
    let list_dir = if typed_dir.is_empty() {
        base.to_string()
    } else {
        join_remote(base, &typed_dir)
    };
    (typed_dir, name_prefix, list_dir)
}

impl Completer for MoftpCompleter {
    type Candidate = Pair;

    fn complete(&self, line: &str, pos: usize, _ctx: &Context<'_>) -> RlResult<(usize, Vec<Pair>)> {
        Ok(self.complete_line(line, pos))
    }
}

impl Hinter for MoftpCompleter {
    type Hint = String;

    fn hint(&self, _line: &str, _pos: usize, _ctx: &Context<'_>) -> Option<Self::Hint> {
        None
    }
}

impl Highlighter for MoftpCompleter {
    fn highlight<'l>(&self, line: &'l str, _pos: usize) -> Cow<'l, str> {
        Cow::Borrowed(line)
    }
}

impl Validator for MoftpCompleter {
    fn validate(&self, _ctx: &mut ValidationContext<'_>) -> RlResult<ValidationResult> {
        Ok(ValidationResult::Valid(None))
    }
}

impl Helper for MoftpCompleter {}

/// Convert rustyline interruptions into a cancellable REPL signal.
pub fn is_interrupted(err: &ReadlineError) -> bool {
    matches!(err, ReadlineError::Interrupted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::bookmarks_path;
    use crate::shell::Shell;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn test_runtime() -> (Runtime, Arc<Shell>) {
        let rt = Runtime::default_script();
        let shell = Shell::new(rt.clone());
        (rt, shell)
    }

    fn complete(rt: &Runtime, line: &str) -> Vec<String> {
        let completer = MoftpCompleter::new(rt.clone());
        let (_, pairs) = completer.complete_line(line, line.len());
        pairs.into_iter().map(|p| p.replacement).collect()
    }

    #[test]
    fn completes_commands_abbreviations_and_aliases() {
        let (rt, _shell) = test_runtime();
        let all = complete(&rt, "");
        assert!(all.contains(&"get".to_string()));
        assert!(all.contains(&"mirror".to_string()));
        assert!(all.contains(&"bye".to_string())); // command-level alias
        let abbrev = complete(&rt, "mir");
        assert_eq!(abbrev, vec!["mirror"]);
        assert!(complete(&rt, "command mi").contains(&"mirror".to_string()));

        rt.aliases()
            .write()
            .unwrap()
            .insert("ll".into(), vec!["ls".into(), "-l".into()]);
        assert!(complete(&rt, "ll").contains(&"ll".to_string()));
        assert!(complete(&rt, "unalias l").contains(&"ll".to_string()));
    }

    #[test]
    fn completes_set_variables_and_bookmarks() {
        let (rt, _shell) = test_runtime();
        assert!(complete(&rt, "set cmd:pro").contains(&"cmd:prompt".to_string()));
        assert!(complete(&rt, "set prom").contains(&"prompt".to_string()));
        assert!(complete(&rt, "unset cmd:show").contains(&"cmd:show-status".to_string()));

        let _guard = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_DATA_HOME", dir.path());
        let mut store = BookmarkStore::from_path(bookmarks_path()).unwrap();
        store.set("myftp", "ftp://example.com/dir").unwrap();
        store.save(false).unwrap();
        assert!(complete(&rt, "open my").contains(&"myftp".to_string()));
        assert!(complete(&rt, "open bm:my").contains(&"bm:myftp".to_string()));
        assert!(complete(&rt, "bookmark del my").contains(&"myftp".to_string()));
        assert!(complete(&rt, "bookmark ad").contains(&"add".to_string()));
        std::env::remove_var("XDG_DATA_HOME");
    }

    #[tokio::test]
    async fn completes_local_paths_including_lcd_relative() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub/inner")).unwrap();
        std::fs::write(dir.path().join("alpha.txt"), b"A").unwrap();

        let (rt, _shell) = test_runtime();
        let _ = rt
            .run_script(&format!(
                "open file://{}; lcd {}",
                dir.path().display(),
                dir.path().display()
            ))
            .await;
        assert!(complete(&rt, "lcd su").contains(&"sub/".to_string()));
        assert!(complete(&rt, "lcd sub/in").contains(&"sub/inner/".to_string()));
        assert!(complete(&rt, "source al").contains(&"alpha.txt".to_string()));
        assert!(!complete(&rt, "lcd al").contains(&"alpha.txt".to_string())); // dirs only
    }

    #[test]
    fn completes_tilde_local_path() {
        let _guard = ENV_LOCK.lock().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("notes.txt"), b"N").unwrap();
        std::env::set_var("HOME", home.path());
        let (rt, _shell) = test_runtime();
        assert!(complete(&rt, "source ~/no").contains(&"~/notes.txt".to_string()));
        std::env::remove_var("HOME");
    }

    #[tokio::test]
    async fn completes_remote_paths_via_localfs_with_cache_and_flush() {
        let remote = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(remote.path().join("sub/deep")).unwrap();
        std::fs::write(remote.path().join("alpha.txt"), b"A").unwrap();
        std::fs::write(remote.path().join("sub/b.txt"), b"B").unwrap();
        let (rt, _shell) = test_runtime();
        let _ = rt
            .run_script(&format!("open file://{}", remote.path().display()))
            .await;

        assert!(complete(&rt, "cd su").contains(&"sub/".to_string()));
        assert!(complete(&rt, "cd al").contains(&"alpha.txt".to_string()));
        let abs = format!("cd {}/su", remote.path().display());
        let abs_cands = complete(&rt, &abs);
        assert!(
            abs_cands.iter().any(|c| c.ends_with("/sub/")),
            "{abs_cands:?}"
        );
        let nested = complete(&rt, "get sub/");
        assert!(nested.contains(&"sub/b.txt".to_string()));
        assert!(nested.contains(&"sub/deep/".to_string()));

        // Cached listing survives a filesystem change until `cache flush`.
        std::fs::remove_file(remote.path().join("sub/b.txt")).unwrap();
        assert!(complete(&rt, "get sub/").contains(&"sub/b.txt".to_string()));
        let _ = rt.run_script("cache flush").await;
        assert!(rt.inner.completion_cache.lock().unwrap().is_empty());
        assert!(!complete(&rt, "get sub/").contains(&"sub/b.txt".to_string()));

        // `cmd:remote-completion` disables remote candidates.
        rt.settings()
            .write()
            .unwrap()
            .set_str("cmd:remote-completion", "no")
            .unwrap();
        assert!(complete(&rt, "cd su").is_empty());
    }

    #[test]
    fn completes_unquoted_words_and_search_position() {
        let (rt, _shell) = test_runtime();
        let line = "echo hi; mir";
        let (start, pairs) = MoftpCompleter::new(rt.clone()).complete_line(line, line.len());
        assert_eq!(&line[start..], "mir");
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].replacement, "mirror");
    }
}
