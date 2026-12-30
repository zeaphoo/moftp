//! SSH `known_hosts` parsing and server host key verification (SPEC.md §5.3).
//!
//! Supports plain and hashed (`|1|salt|hash`) host patterns, `[host]:port`
//! entries, comma-separated host lists, `*` / `?` wildcards, `@revoked`
//! markers, and `ssh-ed25519` / `ecdsa-sha2-*` / `ssh-rsa` / `rsa-sha2-*`
//! key types.

use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use data_encoding::BASE64_MIME;
use hmac::{Hmac, KeyInit, Mac};
use russh::keys::ssh_key::{self, PublicKey};
use russh::keys::PublicKeyBase64;
use sha1::Sha1;

/// Default location of the user's known_hosts file.
pub fn default_known_hosts_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".ssh").join("known_hosts"))
}

/// Result of checking a server's host key against a `known_hosts` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyVerdict {
    /// An entry for this host matches the server key.
    Trusted,
    /// No entry for this host (or no known_hosts file).
    Unknown,
    /// Entries exist for this host, but none matches the server key.
    Mismatch,
    /// The server key is explicitly marked `@revoked`.
    Revoked,
}

impl fmt::Display for HostKeyVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Trusted => "trusted",
            Self::Unknown => "unknown host",
            Self::Mismatch => "host key mismatch",
            Self::Revoked => "revoked host key",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    None,
    Revoked,
    CertAuthority,
}

#[derive(Debug, Clone)]
pub struct KnownHostsEntry {
    pub line: usize,
    pub patterns: Vec<String>,
    pub marker: Marker,
    pub key: PublicKey,
}

#[derive(Debug, Default, Clone)]
pub struct KnownHosts {
    entries: Vec<KnownHostsEntry>,
    warnings: Vec<String>,
}

impl KnownHosts {
    /// Parse a `known_hosts` file from text. Malformed lines are skipped with
    /// a warning instead of aborting the whole file.
    pub fn parse(text: &str) -> Self {
        let mut entries = Vec::new();
        let mut warnings = Vec::new();
        for (idx, raw) in text.lines().enumerate() {
            let line_no = idx + 1;
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            match parse_line(line_no, line) {
                Ok(Some(entry)) => entries.push(entry),
                Ok(None) => {}
                Err(reason) => warnings.push(format!("known_hosts:{line_no}: {reason}")),
            }
        }
        Self { entries, warnings }
    }

    /// Load and parse a `known_hosts` file. A missing file yields an empty set.
    pub fn load(path: &Path) -> std::io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Self::parse(&text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub fn entries(&self) -> &[KnownHostsEntry] {
        &self.entries
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Classify `key` for `host:port`.
    pub fn verify(&self, host: &str, port: u16, key: &PublicKey) -> HostKeyVerdict {
        let target = host_port_key(host, port);
        let mut host_entries = 0usize;
        let mut revoked = false;
        let mut trusted = false;

        for entry in &self.entries {
            if !matches_host(&target, &entry.patterns) {
                continue;
            }
            if entry.marker == Marker::CertAuthority {
                // Authority lines apply to certificates, not raw host keys.
                continue;
            }
            host_entries += 1;
            let same_key = key.key_data() == entry.key.key_data();
            if same_key && entry.marker == Marker::Revoked {
                revoked = true;
            } else if same_key {
                trusted = true;
            }
        }

        if revoked {
            HostKeyVerdict::Revoked
        } else if trusted {
            HostKeyVerdict::Trusted
        } else if host_entries > 0 {
            HostKeyVerdict::Mismatch
        } else {
            HostKeyVerdict::Unknown
        }
    }
}

fn host_port_key(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    }
}

fn parse_line(line_no: usize, line: &str) -> Result<Option<KnownHostsEntry>, String> {
    let mut tokens = line.split_whitespace();
    let first = tokens.next().ok_or("empty line")?;
    let (marker, patterns_token) = if first.starts_with('@') {
        let marker = match first {
            "@revoked" => Marker::Revoked,
            "@cert-authority" => Marker::CertAuthority,
            other => return Err(format!("unknown marker '{other}'")),
        };
        (marker, tokens.next().ok_or("missing host pattern")?)
    } else {
        (Marker::None, first)
    };

    let key_type = tokens.next().ok_or("missing key type")?;
    let key_b64 = tokens.next().ok_or("missing key data")?;
    if !is_supported_key_type(key_type) {
        return Err(format!("unsupported key type '{key_type}'"));
    }

    let key = russh::keys::parse_public_key_base64(key_b64)
        .map_err(|e| format!("invalid public key: {e}"))?;
    let algorithm = key.algorithm();
    let actual_type = algorithm.as_str();
    let compatible = actual_type == key_type
        || (key.algorithm().is_rsa()
            && matches!(key_type, "ssh-rsa" | "rsa-sha2-256" | "rsa-sha2-512"));
    if !compatible {
        return Err(format!(
            "key type '{key_type}' does not match decoded '{actual_type}'"
        ));
    }

    let patterns = patterns_token.split(',').map(str::to_owned).collect();
    Ok(Some(KnownHostsEntry {
        line: line_no,
        patterns,
        marker,
        key,
    }))
}

fn is_supported_key_type(t: &str) -> bool {
    matches!(
        t,
        "ssh-ed25519"
            | "ecdsa-sha2-nistp256"
            | "ecdsa-sha2-nistp384"
            | "ecdsa-sha2-nistp521"
            | "ssh-rsa"
            | "rsa-sha2-256"
            | "rsa-sha2-512"
    )
}

fn matches_host(target: &str, patterns: &[String]) -> bool {
    let mut matched = false;
    for raw in patterns {
        let negated = raw.starts_with('!');
        let pattern = raw.strip_prefix('!').unwrap_or(raw);
        if pattern.starts_with("|1|") {
            if hashed_match(target, pattern) {
                if negated {
                    return false;
                }
                matched = true;
            }
            continue;
        }
        if wildcard_match(target, pattern) {
            if negated {
                return false;
            }
            matched = true;
        }
    }
    matched
}

fn hashed_match(target: &str, pattern: &str) -> bool {
    let mut parts = pattern.split('|').skip(2);
    let (Some(salt), Some(hash)) = (parts.next(), parts.next()) else {
        return false;
    };
    let Ok(salt) = BASE64_MIME.decode(salt.as_bytes()) else {
        return false;
    };
    let Ok(hash) = BASE64_MIME.decode(hash.as_bytes()) else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha1>::new_from_slice(&salt) else {
        return false;
    };
    mac.update(target.as_bytes());
    mac.verify_slice(&hash).is_ok()
}

/// Simple glob matcher for OpenSSH host patterns (`*` and `?`).
pub(crate) fn wildcard_match(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            mark = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Format a standard `known_hosts` line for `host:port` and `key`.
///
/// Port 22 uses the plain host name; non-22 ports use `[host]:port`.
pub fn format_known_hosts_line(host: &str, port: u16, key: &PublicKey) -> String {
    format!(
        "{} {} {}\n",
        host_port_key(host, port),
        key.algorithm().as_str(),
        key.public_key_base64()
    )
}

/// Lock the sidecar `<path>.lock` file and run `f` while holding the lock.
fn with_file_lock<T>(path: &Path, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    #[cfg(unix)]
    {
        use std::fs::OpenOptions;
        use std::os::unix::io::AsRawFd;
        let lock_path = PathBuf::from(format!("{}.lock", path.display()));
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);
        opts.mode(0o600);
        let lock_file = opts.open(&lock_path)?;
        let fd = lock_file.as_raw_fd();
        // SAFETY: `fd` is a valid, open file descriptor; flock only touches it.
        if unsafe { libc::flock(fd, libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let result = f();
        // SAFETY: unlock the same valid descriptor even if `f` failed.
        unsafe { libc::flock(fd, libc::LOCK_UN) };
        result
    }
    #[cfg(not(unix))]
    {
        f()
    }
}

fn set_known_hosts_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn open_append_600(path: &Path) -> io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let file = opts.open(path)?;
    set_known_hosts_permissions(path)?;
    Ok(file)
}

/// Append `host:port key` to `path` under a file lock if no entry exists yet.
///
/// Re-reads the file under the lock so concurrent writers never create duplicate
/// lines; existing mismatching or revoked keys are never overwritten. Creates
/// parent directories and sets permissions to `0600`.
///
/// Returns `Ok(true)` when a line was appended, `Ok(false)` when the key was
/// already trusted, and an error on mismatch/revocation or IO failure.
pub fn append_known_host(host: &str, port: u16, key: &PublicKey, path: &Path) -> io::Result<bool> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    with_file_lock(path, || {
        let known = KnownHosts::load(path)?;
        match known.verify(host, port, key) {
            HostKeyVerdict::Trusted => return Ok(false),
            HostKeyVerdict::Mismatch => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("host key mismatch for {}:{}", host, port),
                ))
            }
            HostKeyVerdict::Revoked => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("host key for {}:{} is revoked", host, port),
                ))
            }
            HostKeyVerdict::Unknown => {}
        }
        let existing = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let line = format_known_hosts_line(host, port, key);
        let mut file = open_append_600(path)?;
        if !existing.is_empty() && !existing.ends_with(b"\n") {
            file.write_all(b"\n")?;
        }
        file.write_all(line.as_bytes())?;
        file.flush()?;
        set_known_hosts_permissions(path)?;
        Ok(true)
    })
}

/// Verify a host key and, when `auto_confirm` is enabled and the host is
/// *unknown*, learn the key by appending it to `known_hosts`.
///
/// A mismatching or `@revoked` key is always rejected, even with
/// `auto_confirm` (prevents MITM overwrite of a legitimate entry).
pub fn verify_or_learn(
    host: &str,
    port: u16,
    key: &PublicKey,
    path: Option<&Path>,
    auto_confirm: bool,
) -> Result<HostKeyVerdict, String> {
    let path = match path
        .map(Path::to_path_buf)
        .or_else(default_known_hosts_path)
    {
        Some(p) => p,
        None => {
            if auto_confirm {
                tracing::warn!(
                    "accepting unverified SSH host key for {}:{} (no HOME for known_hosts)",
                    host,
                    port
                );
                return Ok(HostKeyVerdict::Trusted);
            }
            return Err("cannot locate ~/.ssh/known_hosts (set HOME or sftp:auto-confirm)".into());
        }
    };
    let known =
        KnownHosts::load(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    for warning in known.warnings() {
        tracing::warn!("{warning}");
    }
    let verdict = known.verify(host, port, key);
    let fingerprint = key.fingerprint(ssh_key::HashAlg::Sha256);
    match verdict {
        HostKeyVerdict::Trusted => Ok(verdict),
        HostKeyVerdict::Revoked => Err(format!(
            "SSH host key for {}:{} is @revoked in {} ({fingerprint})",
            host,
            port,
            path.display()
        )),
        HostKeyVerdict::Mismatch => Err(format!(
            "SSH host key mismatch for {}:{} in {} ({fingerprint}); \
             refusing connection (remove the stale entry; sftp:auto-confirm cannot override a changed key)",
            host,
            port,
            path.display()
        )),
        HostKeyVerdict::Unknown => {
            if !auto_confirm {
                return Err(format!(
                    "SSH host key for {}:{} is not in {} ({fingerprint}); \
                     refusing connection (add it to known_hosts or set sftp:auto-confirm)",
                    host,
                    port,
                    path.display()
                ));
            }
            tracing::warn!(
                "accepting and recording unknown SSH host key for {}:{} ({fingerprint}) in {}",
                host,
                port,
                path.display()
            );
            append_known_host(host, port, key, &path).map_err(|e| {
                format!("cannot record SSH host key in {}: {e}", path.display())
            })?;
            Ok(HostKeyVerdict::Trusted)
        }
    }
}

/// Verify a server's host key according to SPEC.md §5.3 (B3: auto-confirm learns).
///
/// `path` overrides the default `~/.ssh/known_hosts`. When `auto_confirm` is
/// true (or `ssl:verify-certificate=false` in Settings, handled by the caller),
/// an *unknown* key is accepted and appended to `known_hosts`; a mismatching
/// or revoked key is rejected.
pub fn check_host_key(
    host: &str,
    port: u16,
    key: &PublicKey,
    path: Option<&Path>,
    auto_confirm: bool,
) -> Result<HostKeyVerdict, String> {
    verify_or_learn(host, port, key, path, auto_confirm)
}

#[cfg(test)]
mod tests {
    use super::*;
    const TEST_KEYS: [&str; 4] = [
        "-----BEGIN OPENSSH PRIVATE KEY-----\n\
         b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
         QyNTUxOQAAACDXTlPCyyHrj5skY+8Umyko9Jt9rHDxx4WSwMBF539I/gAAAKBffWyVX31s\n\
         lQAAAAtzc2gtZWQyNTUxOQAAACDXTlPCyyHrj5skY+8Umyko9Jt9rHDxx4WSwMBF539I/g\n\
         AAAECQa0DPVXbfrjKzmK6siNyYsDqe20ZojlENzoRnlE03RtdOU8LLIeuPmyRj7xSbKSj0\n\
         m32scPHHhZLAwEXnf0j+AAAAFnVidW50dUB1YnVudHUtQTUyMEktQUMBAgMEBQYH\n\
         -----END OPENSSH PRIVATE KEY-----\n",
        "-----BEGIN OPENSSH PRIVATE KEY-----\n\
         b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
         QyNTUxOQAAACB99iD3W6V/MIlBC9Cm/8flshlNrmp+syDTbtS5Zrzn2AAAAKA0XtQnNF7U\n\
         JwAAAAtzc2gtZWQyNTUxOQAAACB99iD3W6V/MIlBC9Cm/8flshlNrmp+syDTbtS5Zrzn2A\n\
         AAAEAsDvv09ozrUnOIeH9YMMSX+dY28dPMWhNPqXYxZUKwNH32IPdbpX8wiUEL0Kb/x+Wy\n\
         GU2uan6zINNu1LlmvOfYAAAAFnVidW50dUB1YnVudHUtQTUyMEktQUMBAgMEBQYH\n\
         -----END OPENSSH PRIVATE KEY-----\n",
        "-----BEGIN OPENSSH PRIVATE KEY-----\n\
         b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
         QyNTUxOQAAACCumrW8Ag9pardwdnrYcN7uHj6+nyUmJ9t/IP9BPf1/HwAAAKA9iu4NPYru\n\
         DQAAAAtzc2gtZWQyNTUxOQAAACCumrW8Ag9pardwdnrYcN7uHj6+nyUmJ9t/IP9BPf1/Hw\n\
         AAAEDii5YuUEVhc/RF/2yjvyKn/f9PRqic3VLqp2s5TnutGK6atbwCD2lqt3B2ethw3u4e\n\
         Pr6fJSYn238g/0E9/X8fAAAAFnVidW50dUB1YnVudHUtQTUyMEktQUMBAgMEBQYH\n\
         -----END OPENSSH PRIVATE KEY-----\n",
        "-----BEGIN OPENSSH PRIVATE KEY-----\n\
         b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
         QyNTUxOQAAACBsh+cEy1svUGvMBvjhvqjpgCjuYQWFsto0L1BVISwM2gAAAKDCDkbnwg5G\n\
         5wAAAAtzc2gtZWQyNTUxOQAAACBsh+cEy1svUGvMBvjhvqjpgCjuYQWFsto0L1BVISwM2g\n\
         AAAEAl4O1hMq/miR5sC6bRXJBc/ih+JbD9bR6aulIZnLWzRmyH5wTLWy9Qa8wG+OG+qOmA\n\
         KO5hBYWy2jQvUFUhLAzaAAAAFnVidW50dUB1YnVudHUtQTUyMEktQUMBAgMEBQYH\n\
         -----END OPENSSH PRIVATE KEY-----\n",
    ];

    fn key_from_seed(seed: u8) -> PublicKey {
        let key = russh::keys::decode_secret_key(TEST_KEYS[seed as usize], None).unwrap();
        key.public_key().clone()
    }

    fn key_type_and_b64(key: &PublicKey) -> (String, String) {
        use russh::keys::PublicKeyBase64;
        (
            key.algorithm().as_str().to_string(),
            key.public_key_base64(),
        )
    }

    fn key_blob(key: &PublicKey) -> String {
        let (typ, b64) = key_type_and_b64(key);
        format!("{typ} {b64}")
    }

    fn known_hosts_line(hosts: &str, key: &PublicKey) -> String {
        format!("{hosts} {} comment", key_blob(key))
    }

    #[test]
    fn parse_plain_and_bracketed_entries() {
        let k1 = key_from_seed(0);
        let k2 = key_from_seed(1);
        let text = format!(
            "# comment\n\n{}\n{}\n",
            known_hosts_line("example.com,*.local,[127.0.0.1]:2222", &k1),
            known_hosts_line("[::1]:2200", &k2)
        );
        let kh = KnownHosts::parse(&text);
        assert!(kh.warnings().is_empty(), "{:?}", kh.warnings());
        assert_eq!(kh.entries().len(), 2);
        assert_eq!(kh.verify("example.com", 22, &k1), HostKeyVerdict::Trusted);
        assert_eq!(kh.verify("foo.local", 22, &k1), HostKeyVerdict::Trusted);
        assert_eq!(kh.verify("127.0.0.1", 2222, &k1), HostKeyVerdict::Trusted);
        assert_eq!(kh.verify("127.0.0.1", 22, &k1), HostKeyVerdict::Unknown);
        assert_eq!(kh.verify("::1", 2200, &k2), HostKeyVerdict::Trusted);
        assert_eq!(kh.verify("example.com", 22, &k2), HostKeyVerdict::Mismatch);
    }

    #[test]
    fn mismatch_is_rejected_with_clear_error() {
        let k1 = key_from_seed(0);
        let k2 = key_from_seed(1);
        let dir = std::env::temp_dir().join(format!(
            "moftp-kh-mismatch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("known_hosts");
        std::fs::write(&path, known_hosts_line("127.0.0.1", &k1) + "\n").unwrap();

        let err = check_host_key("127.0.0.1", 22, &k2, Some(&path), false).unwrap_err();
        assert!(err.contains("mismatch"), "{err}");
        assert!(err.contains("sftp:auto-confirm"), "{err}");
        // B3: auto-confirm must NOT override a mismatching host key (MITM guard).
        let err_auto = check_host_key("127.0.0.1", 22, &k2, Some(&path), true).unwrap_err();
        assert!(err_auto.contains("mismatch"), "{err_auto}");
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, known_hosts_line("127.0.0.1", &k1) + "\n");
        assert_eq!(
            check_host_key("127.0.0.1", 22, &k1, Some(&path), false).unwrap(),
            HostKeyVerdict::Trusted
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_confirm_learns_and_persists_known_hosts() {
        let k = key_from_seed(1);
        let dir = temp_dir("learn");
        let path = dir.join("nested").join("known_hosts");
        assert!(check_host_key("127.0.0.1", 2222, &k, Some(&path), false)
            .unwrap_err()
            .contains("not in"));
        assert!(!path.exists());
        assert_eq!(
            check_host_key("127.0.0.1", 2222, &k, Some(&path), true).unwrap(),
            HostKeyVerdict::Trusted
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format_known_hosts_line("127.0.0.1", 2222, &k)
        );
        assert_eq!(
            check_host_key("127.0.0.1", 2222, &k, Some(&path), false).unwrap(),
            HostKeyVerdict::Trusted
        );
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "known_hosts must be 0600, got {mode:04o}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_line_uses_bracketed_non_22_port() {
        let k = key_from_seed(0);
        let (typ, b64) = key_type_and_b64(&k);
        assert_eq!(
            format_known_hosts_line("server.example", 22, &k),
            format!("server.example {typ} {b64}\n")
        );
        assert_eq!(
            format_known_hosts_line("server.example", 22001, &k),
            format!("[server.example]:22001 {typ} {b64}\n")
        );
        assert_eq!(
            format_known_hosts_line("::1", 2222, &k),
            format!("[::1]:2222 {typ} {b64}\n")
        );
        let kh = KnownHosts::parse(&format_known_hosts_line("server.example", 22001, &k));
        assert_eq!(
            kh.verify("server.example", 22001, &k),
            HostKeyVerdict::Trusted
        );
        assert_eq!(kh.verify("server.example", 22, &k), HostKeyVerdict::Unknown);
    }

    #[test]
    fn concurrent_auto_confirm_writes_only_one_line() {
        use std::sync::{Arc, Barrier};
        let k = key_from_seed(2);
        let dir = temp_dir("concurrent");
        let path = Arc::new(dir.join("known_hosts"));
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let path = Arc::clone(&path);
            let barrier = Arc::clone(&barrier);
            let key = k.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                check_host_key("127.0.0.1", 22001, &key, Some(&path), true)
            }));
        }
        for h in handles {
            assert_eq!(h.join().unwrap().unwrap(), HostKeyVerdict::Trusted);
        }
        let text = std::fs::read_to_string(path.as_ref()).unwrap();
        assert_eq!(text.lines().count(), 1, "duplicate lines: {text:?}");
        assert_eq!(text, format_known_hosts_line("127.0.0.1", 22001, &k));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path.as_ref())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_does_not_add_newline_to_missing_trailing_newline() {
        let k1 = key_from_seed(0);
        let k2 = key_from_seed(1);
        let dir = temp_dir("no-trailing-nl");
        let path = dir.join("known_hosts");
        std::fs::write(
            &path,
            format_known_hosts_line("other.example", 22, &k1).trim_end(),
        )
        .unwrap();
        assert!(append_known_host("127.0.0.1", 2222, &k2, &path).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            format!(
                "{}\n{}\n",
                format_known_hosts_line("other.example", 22, &k1).trim_end(),
                format_known_hosts_line("127.0.0.1", 2222, &k2).trim_end()
            )
        );
        assert!(!append_known_host("127.0.0.1", 2222, &k2, &path).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "moftp-kh-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn revoked_and_cert_authority_markers() {
        let k1 = key_from_seed(0);
        let blob = key_blob(&k1);
        let text =
            format!("@cert-authority *.example.com {blob}\n@revoked bad.example.com {blob}\n");
        let kh = KnownHosts::parse(&text);
        assert_eq!(kh.entries().len(), 2);
        assert_eq!(
            kh.verify("bad.example.com", 22, &k1),
            HostKeyVerdict::Revoked
        );
        assert_eq!(
            kh.verify("other.example.com", 22, &k1),
            HostKeyVerdict::Unknown
        );
    }

    #[test]
    fn hashed_host_pattern_matches() {
        let k = key_from_seed(2);
        let salt = b"salt1234";
        let mut mac = Hmac::<Sha1>::new_from_slice(salt).unwrap();
        mac.update(b"[127.0.0.1]:2222");
        let hash = BASE64_MIME.encode(&mac.finalize().into_bytes());
        let encoded_salt = BASE64_MIME.encode(salt);
        let hash = hash.trim_end_matches(['\r', '\n']);
        let encoded_salt = encoded_salt.trim_end_matches(['\r', '\n']);
        let text = format!("|1|{encoded_salt}|{hash} {}\n", key_blob(&k));
        let kh = KnownHosts::parse(&text);
        assert!(kh.warnings().is_empty(), "{:?}", kh.warnings());
        assert_eq!(kh.verify("127.0.0.1", 2222, &k), HostKeyVerdict::Trusted);
        assert_eq!(kh.verify("127.0.0.1", 22, &k), HostKeyVerdict::Unknown);
    }

    #[test]
    fn malformed_lines_do_not_abort_parsing() {
        let k = key_from_seed(3);
        let text = format!(
            "garbage line\nunknown-algo AAAA {}\n{}\n",
            key_type_and_b64(&k).1,
            known_hosts_line("ok.example", &k)
        );
        let kh = KnownHosts::parse(&text);
        assert_eq!(kh.warnings().len(), 2);
        assert_eq!(kh.verify("ok.example", 22, &k), HostKeyVerdict::Trusted);
    }
}
