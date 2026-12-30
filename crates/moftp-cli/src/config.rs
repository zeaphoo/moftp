//! Configuration loading, bookmarks, interactive authentication and debug
//! logging (WBS T9.1, T9.4, T11.3).
//!
//! All paths honour `XDG_CONFIG_HOME` / `XDG_DATA_HOME` so tests can isolate
//! their state. `MOFTP_SYSTEM_RC` is only an override hook for the system rc
//! file (default `/etc/moftp.conf`) used by integration tests.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use async_trait::async_trait;
use moftp_core::error::{Error, Result};
use moftp_core::path::expand_tilde;
use moftp_core::settings::Settings;
use moftp_core::types::{ConnectionUrl, Protocol};
use moftp_sftp::auth::InteractiveAuth;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::{Context, Filter};
use tracing_subscriber::prelude::*;
use tracing_subscriber::reload;
use tracing_subscriber::EnvFilter;

use crate::cli::format_connection_url;
use crate::commands::Runtime;

/// Home directory with `HOME` fallback.
pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_default()
}

pub fn xdg_config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"))
}

pub fn xdg_data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local/share"))
}

pub fn config_dir() -> PathBuf {
    xdg_config_home().join("moftp")
}

pub fn data_dir() -> PathBuf {
    xdg_data_home().join("moftp")
}

/// System rc file; `MOFTP_SYSTEM_RC` allows integration tests to isolate it.
pub fn system_rc_path() -> PathBuf {
    std::env::var_os("MOFTP_SYSTEM_RC")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/moftp.conf"))
}

/// Ordered rc file paths (SPEC §7): system, user home, XDG config.
pub fn rc_paths() -> Vec<PathBuf> {
    vec![
        system_rc_path(),
        home_dir().join(".moftrc"),
        config_dir().join("rc"),
    ]
}

pub fn bookmarks_path() -> PathBuf {
    data_dir().join("bookmarks")
}

pub fn history_path() -> PathBuf {
    data_dir().join("history")
}

/// Load all existing rc files in order and execute their script contents.
/// Missing files are skipped; script errors are reported to stderr but never
/// abort startup.
pub async fn load_rc(rt: &Runtime) {
    for path in rc_paths() {
        let Ok(text) = tokio::fs::read_to_string(&path).await else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let _ = rt.run_script(&text).await;
    }
}

// ---------------------------------------------------------------------------
// Bookmarks (T9.4)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct BookmarkStore {
    path: PathBuf,
    entries: BTreeMap<String, String>,
}

impl BookmarkStore {
    /// Load the bookmark file at the default XDG data path.
    pub fn load() -> Result<Self> {
        Self::from_path(bookmarks_path())
    }

    pub fn from_path(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let mut store = Self {
            path,
            entries: BTreeMap::new(),
        };
        match std::fs::read_to_string(&store.path) {
            Ok(text) => {
                for line in text.lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    let Some((name, loc)) = split_entry(line) else {
                        continue;
                    };
                    store.entries.insert(name.to_string(), loc.to_string());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::Io(e)),
        }
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries.get(name).map(String::as_str)
    }

    pub fn list(&self) -> Vec<(String, String)> {
        self.entries
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn set(&mut self, name: &str, loc: impl Into<String>) -> Result<()> {
        validate_name(name)?;
        self.entries.insert(name.to_string(), loc.into());
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> Result<String> {
        self.entries
            .remove(name)
            .ok_or_else(|| Error::Path(format!("bookmark '{name}' not found")))
    }

    /// Persist entries as `name\turl` lines, atomically replacing the file.
    /// Passwords are removed unless `save_passwords` is true.
    pub fn save(&self, save_passwords: bool) -> Result<()> {
        self.save_to(&self.path, save_passwords)
    }

    pub fn save_to(&self, path: &Path, save_passwords: bool) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(Error::Io)?;
        }
        let mut text = String::new();
        for (name, loc) in &self.entries {
            let loc = if save_passwords {
                loc.clone()
            } else {
                strip_password(loc)
            };
            let _ = writeln!(&mut text, "{name}\t{loc}");
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text).map_err(Error::Io)?;
        std::fs::rename(&tmp, path).map_err(Error::Io)
    }

    /// Merge `name\turl` lines from another bookmark file; returns count added.
    pub fn import_from(&mut self, path: &Path) -> Result<usize> {
        let text = std::fs::read_to_string(path).map_err(Error::Io)?;
        let mut count = 0;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((name, loc)) = split_entry(line) {
                validate_name(name)?;
                self.entries.insert(name.to_string(), loc.to_string());
                count += 1;
            }
        }
        Ok(count)
    }
}

fn split_entry(line: &str) -> Option<(&str, &str)> {
    match line.split_once('\t') {
        Some((name, loc)) => Some((name.trim(), loc.trim())),
        None => {
            let mut parts = line.splitn(2, char::is_whitespace);
            Some((parts.next()?.trim(), parts.next()?.trim()))
        }
    }
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() || name.chars().any(char::is_whitespace) {
        return Err(Error::Command(format!(
            "invalid bookmark name '{name}' (must be non-empty without whitespace)"
        )));
    }
    Ok(())
}

/// Remove the password component of a URL string, leaving other forms intact.
pub fn strip_password(raw: &str) -> String {
    if let Ok(mut url) = ConnectionUrl::parse_with_default(raw, Protocol::Ftp) {
        if url.password.is_some() {
            url.password = None;
            return format_connection_url(&url);
        }
    }
    raw.to_string()
}

/// Resolve a `bm:<name>[/path]` or `bmk:<name>[/path]` reference into a URL.
/// Returns `Ok(None)` when `spec` does not use the bookmark scheme.
pub fn resolve_bm_scheme(spec: &str, store: &BookmarkStore) -> Result<Option<String>> {
    let Some(rest) = spec
        .strip_prefix("bm:")
        .or_else(|| spec.strip_prefix("bmk:"))
    else {
        return Ok(None);
    };
    let (name, subpath) = match rest.split_once('/') {
        Some((n, p)) => (n, Some(format!("/{p}"))),
        None => (rest, None),
    };
    let base = store
        .get(name)
        .ok_or_else(|| Error::Path(format!("bookmark '{name}' not found")))?;
    Ok(Some(append_url_path(base, subpath.as_deref())))
}

/// Append a remote subpath to the path component of a bookmark URL.
pub fn append_url_path(base: &str, subpath: Option<&str>) -> String {
    let mut url = match ConnectionUrl::parse_with_default(base, Protocol::Ftp) {
        Ok(u) => u,
        Err(_) => return base.to_string(),
    };
    if let Some(sub) = subpath {
        url.path = match url.path {
            Some(p) if p.len() > 1 => Some(format!("{}{}", p.trim_end_matches('/'), sub)),
            _ => Some(sub.to_string()),
        };
    }
    format_connection_url(&url)
}

/// Resolve an `open` target: `bm:` URL first, then a plain bookmark name,
/// otherwise the literal site specification.
pub fn resolve_open_target(spec: &str, store: &BookmarkStore) -> Result<String> {
    if let Some(resolved) = resolve_bm_scheme(spec, store)? {
        return Ok(resolved);
    }
    if let Some(base) = store.get(spec) {
        return Ok(base.to_string());
    }
    Ok(spec.to_string())
}

/// Normalize a user-supplied bookmark location (tilde expansion only).
pub fn normalize_location(loc: &str) -> String {
    expand_tilde(loc).to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// Interactive password callback (no direct stdin reads in commands)
// ---------------------------------------------------------------------------

/// SFTP interactive authentication callback backed by rustyline.
#[derive(Debug, Clone, Copy, Default)]
pub struct InteractivePassword;

#[async_trait]
impl InteractiveAuth for InteractivePassword {
    async fn password(&self, host: &str, user: &str) -> Option<String> {
        prompt_password(&format!("Password for {user}@{host}: "))
    }

    async fn key_passphrase(&self, path: &Path) -> Option<String> {
        prompt_password(&format!("Passphrase for {}: ", path.display()))
    }

    async fn confirm_host_key(&self, _host: &str, _port: u16, _fingerprint: &str) -> bool {
        false
    }
}

/// Prompt through rustyline only when attached to a terminal; never reads the
/// script stdin stream, so `-c`/`-f` cannot be hijacked by a password prompt.
pub fn prompt_password(prompt: &str) -> Option<String> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return None;
    }
    let mut editor = rustyline::DefaultEditor::new().ok()?;
    let line = editor.readline(prompt).ok()?;
    if line.is_empty() {
        None
    } else {
        Some(line)
    }
}

// ---------------------------------------------------------------------------
// Debug logging & redaction (T10.4, T11.3)
// ---------------------------------------------------------------------------

static DEBUG_HANDLE: OnceLock<reload::Handle<EnvFilter, tracing_subscriber::Registry>> =
    OnceLock::new();

#[derive(Default)]
struct FileLogState {
    enabled: bool,
    path: Option<PathBuf>,
    level: u8,
    file: Option<File>,
}

static LOG_STATE: OnceLock<Mutex<FileLogState>> = OnceLock::new();

fn log_state() -> &'static Mutex<FileLogState> {
    LOG_STATE.get_or_init(|| Mutex::new(FileLogState::default()))
}

/// Synchronize the file log appender with `log:enabled` / `log:file` /
/// `log:level` (WBS T11.3). Log files are opened in append mode and closed
/// whenever logging is disabled or the path changes.
pub fn sync_file_logging(settings: &Settings) {
    let enabled = settings.bool("log:enabled");
    let path = settings.string("log:file");
    let path = if path.trim().is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    };
    let level = settings.int("log:level").clamp(0, 9) as u8;
    let mut state = log_state().lock().unwrap_or_else(|e| e.into_inner());
    let changed = state.path != path;
    state.enabled = enabled;
    state.level = level;
    state.path = path.clone();
    if !enabled || level == 0 || path.is_none() {
        state.file = None;
        return;
    }
    if changed || state.file.is_none() {
        if let Some(p) = path {
            if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
                let _ = std::fs::create_dir_all(parent);
            }
            state.file = OpenOptions::new().create(true).append(true).open(&p).ok();
        }
    }
}

/// Current file-log path, if enabled and open (useful for tests).
pub fn active_log_file() -> Option<PathBuf> {
    let state = log_state().lock().unwrap_or_else(|e| e.into_inner());
    if state.enabled && state.level > 0 {
        state.path.clone()
    } else {
        None
    }
}

/// Redact password-bearing protocol lines (including private key blocks) so
/// that neither stderr debug output nor file logs leak credentials.
pub fn redact_log_line(line: &str, in_key_block: &mut bool) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.contains("-----BEGIN") && trimmed.contains("PRIVATE KEY-----") {
        *in_key_block = true;
        return Some("*** PRIVATE KEY REDACTED ***\n".into());
    }
    if *in_key_block {
        if trimmed.contains("-----END") && trimmed.contains("PRIVATE KEY-----") {
            *in_key_block = false;
        }
        return None;
    }
    Some(redact_secrets(line))
}

/// Redact a whole text block line by line, including multi-line key material.
pub fn redact_secrets_multiline(text: &str) -> String {
    let mut in_key_block = false;
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        if let Some(redacted) = redact_log_line(line, &mut in_key_block) {
            out.push_str(&redacted);
        }
    }
    out
}

/// Writer that redacts every complete line before forwarding to `W`.
struct RedactingWriter<W: Write> {
    inner: W,
    pending: Vec<u8>,
    in_key_block: bool,
}

impl<W: Write> RedactingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            pending: Vec::new(),
            in_key_block: false,
        }
    }
}

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(buf);
        while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=pos).collect();
            let text = String::from_utf8_lossy(&line);
            if let Some(redacted) = redact_log_line(&text, &mut self.in_key_block) {
                self.inner.write_all(redacted.as_bytes())?;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            let text = String::from_utf8_lossy(&line);
            if let Some(redacted) = redact_log_line(&text, &mut self.in_key_block) {
                self.inner.write_all(redacted.as_bytes())?;
            }
        }
        self.inner.flush()
    }
}

#[derive(Clone, Copy, Debug)]
struct RedactingStderr;

impl<'a> MakeWriter<'a> for RedactingStderr {
    type Writer = RedactingWriter<io::Stderr>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter::new(io::stderr())
    }
}

#[derive(Clone, Copy, Debug)]
struct FileLogWriter;

impl<'a> MakeWriter<'a> for FileLogWriter {
    type Writer = RedactingWriter<FileLogSink>;

    fn make_writer(&'a self) -> Self::Writer {
        let state = log_state().lock().unwrap_or_else(|e| e.into_inner());
        let file = if state.enabled && state.level > 0 {
            state
                .file
                .as_ref()
                .and_then(|f| f.try_clone().ok())
                .or_else(|| {
                    state
                        .path
                        .as_ref()
                        .and_then(|p| OpenOptions::new().create(true).append(true).open(p).ok())
                })
        } else {
            None
        };
        RedactingWriter::new(FileLogSink { file })
    }
}

struct FileLogSink {
    file: Option<File>,
}

impl Write for FileLogSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.file {
            Some(f) => f.write(buf),
            None => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.file {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct FileLevelFilter;

fn level_rank(level: &tracing::Level) -> u8 {
    match *level {
        tracing::Level::ERROR => 1,
        tracing::Level::WARN => 3,
        tracing::Level::INFO => 5,
        tracing::Level::DEBUG => 7,
        tracing::Level::TRACE => 9,
    }
}

impl<S> Filter<S> for FileLevelFilter {
    fn enabled(&self, meta: &tracing::Metadata<'_>, _cx: &Context<'_, S>) -> bool {
        let state = log_state().lock().unwrap_or_else(|e| e.into_inner());
        state.enabled && state.level > 0 && level_rank(meta.level()) <= state.level
    }
}

/// Install (once) a stderr + optional file tracing subscriber whose level can
/// be changed via [`set_debug_level`].
pub fn set_debug_level(level: u8) {
    let filter = match level {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let env = EnvFilter::try_new(filter).unwrap_or_else(|_| EnvFilter::new("warn"));
    if let Some(handle) = DEBUG_HANDLE.get() {
        let _ = handle.reload(env);
        return;
    }
    let (layer, handle) = reload::Layer::new(env);
    let subscriber = tracing_subscriber::registry()
        .with(layer)
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(RedactingStderr)
                .with_target(false)
                .without_time(),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(FileLogWriter)
                .with_target(false)
                .with_ansi(false)
                .with_filter(FileLevelFilter),
        );
    let _ = tracing_subscriber::util::SubscriberInitExt::try_init(subscriber);
    let _ = DEBUG_HANDLE.set(handle);
}

/// Redact passwords in protocol/log lines before printing them.
/// Masks `PASS <secret>`, `password=<secret>`, `user:pass@host` and
/// `--password <secret>`.
pub fn redact_secrets(line: &str) -> String {
    const MASK: &str = "***";
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Mask `PASS ...` (FTP) and `--password ...` / `password=...`.
        let rest = &line[i..];
        let lower = rest.to_ascii_lowercase();
        let pass_key = if lower.starts_with("pass ") || lower.starts_with("pass\t") {
            Some(5)
        } else if lower.starts_with("--password ") {
            Some(11)
        } else if lower.starts_with("password=") {
            Some(9)
        } else if lower.starts_with("password: ") {
            Some(10)
        } else {
            None
        };
        if let Some(skip) = pass_key {
            out.push_str(&rest[..skip]);
            out.push_str(MASK);
            let mut j = skip;
            while j < rest.len() && !rest.as_bytes()[j].is_ascii_whitespace() {
                j += 1;
            }
            i += j;
            continue;
        }
        // Mask `user:secret@` inside URLs or userinfo, never the scheme colon.
        if let Some(at) = rest.find('@') {
            let auth_start = rest.find("://").map(|p| p + 3).unwrap_or(0);
            if let Some(colon) = rest[auth_start..at].rfind(':') {
                let colon = auth_start + colon;
                let prefix = &rest[..=colon];
                if !prefix.contains(char::is_whitespace) && colon + 1 < at {
                    out.push_str(prefix);
                    out.push_str(MASK);
                    out.push('@');
                    i += at + 1;
                    continue;
                }
            }
        }
        let ch = rest.chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Human-readable size formatting (1024 base, or 1000 for `--si`).
pub fn human_size(bytes: u64, si: bool) -> String {
    let base = if si { 1000.0 } else { 1024.0 };
    let suffixes = ["K", "M", "G", "T", "P", "E"];
    let mut value = bytes as f64;
    for suffix in suffixes {
        if value < base {
            return format!("{bytes}");
        }
        value /= base;
        if value < 10.0 {
            return format!("{value:.1}{suffix}");
        }
    }
    format!("{value:.1}E")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_protocol_lines() {
        assert_eq!(redact_secrets("PASS supersecret"), "PASS ***");
        assert_eq!(
            redact_secrets("230 Login successful"),
            "230 Login successful"
        );
        assert_eq!(
            redact_secrets("open ftp://alice:s3cr3t@host:21/dir"),
            "open ftp://alice:***@host:21/dir"
        );
        assert_eq!(
            redact_secrets("password=hunter2 extra"),
            "password=*** extra"
        );
        assert_eq!(redact_secrets("--password secret123"), "--password ***");
        assert_eq!(
            redact_secrets("opening ftp://alice:secret@host:21/dir"),
            "opening ftp://alice:***@host:21/dir"
        );
        assert_eq!(
            redact_secrets("opening sftp://alice@host:22/dir"),
            "opening sftp://alice@host:22/dir"
        );
    }

    #[test]
    fn bookmark_store_roundtrip_and_password_stripping() {
        let dir = std::env::temp_dir().join(format!("moftp-cfg-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("bookmarks");
        let mut store = BookmarkStore::from_path(&file).unwrap();
        store
            .set("site", "sftp://alice:secret@127.0.0.1:2222/home/alice")
            .unwrap();
        store.set("local", "file:///tmp/tree").unwrap();
        store.save(false).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains("secret"));
        assert!(text.contains("site\tsftp://alice@127.0.0.1:2222/home/alice"));
        let reloaded = BookmarkStore::from_path(&file).unwrap();
        assert_eq!(reloaded.list().len(), 2);
        assert_eq!(
            resolve_open_target("site", &reloaded).unwrap(),
            "sftp://alice@127.0.0.1:2222/home/alice"
        );
        assert_eq!(
            resolve_bm_scheme("bm:site/sub/dir", &reloaded)
                .unwrap()
                .unwrap(),
            "sftp://alice@127.0.0.1:2222/home/alice/sub/dir"
        );
        assert!(resolve_bm_scheme("bm:nosuch", &reloaded).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn human_size_formatting() {
        assert_eq!(human_size(512, false), "512");
        assert_eq!(human_size(3072, false), "3.0K");
        assert_eq!(human_size(1536, true), "1.5K");
    }

    #[test]
    fn redacts_password_and_private_key_lines() {
        let text = concat!(
            "open ftp://alice:topsecret@host/dir\n",
            "PASS s3cr3t\n",
            "-----BEGIN OPENSSH PRIVATE KEY-----\n",
            "b3BlbnNzaC1rZXktdjEAAAAABG5vbmU=\n",
            "-----END OPENSSH PRIVATE KEY-----\n",
            "done\n"
        );
        let redacted = redact_secrets_multiline(text);
        assert!(!redacted.contains("topsecret"));
        assert!(!redacted.contains("s3cr3t"));
        assert!(!redacted.contains("b3BlbnNzaC"));
        assert!(redacted.contains("PASS ***"));
        assert!(redacted.contains("PRIVATE KEY REDACTED"));
        assert!(redacted.contains("done"));
    }

    #[test]
    fn file_logging_appends_and_honors_settings() {
        let dir = std::env::temp_dir().join(format!("moftp-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("moftp.log");
        let mut s = Settings::default();
        s.set_str("log:enabled", "yes").unwrap();
        s.set_str("log:file", &file.display().to_string()).unwrap();
        sync_file_logging(&s);
        assert_eq!(active_log_file(), Some(file.clone()));
        set_debug_level(2);
        tracing::warn!("open ftp://alice:logsecret@example.com; PASS logpass");
        tracing::warn!("second line");
        s.set_str("log:enabled", "no").unwrap();
        sync_file_logging(&s);
        assert_eq!(active_log_file(), None);
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("PASS ***"), "{text}");
        assert!(text.contains("alice:***@example.com"), "{text}");
        assert!(!text.contains("logsecret"));
        assert!(!text.contains("logpass"));
        assert!(text.contains("second line"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
