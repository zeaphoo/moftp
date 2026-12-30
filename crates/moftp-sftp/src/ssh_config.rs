//! OpenSSH `~/.ssh/config` subset parser and effective-config resolution (B2).
//!
//! Supported directives (case-insensitive, `Keyword Value` or `Keyword=Value`):
//! `Host`, `HostName`, `User`, `Port`, `IdentityFile`, `IdentitiesOnly`,
//! `PreferredAuthentications`, `PubkeyAuthentication`, `PasswordAuthentication`,
//! `Include`, `UserKnownHostsFile`, `StrictHostKeyChecking`.
//!
//! `Match` blocks and unknown directives are skipped without error. For
//! single-valued options the first obtained value wins (OpenSSH semantics);
//! `IdentityFile` entries accumulate in order. `Host` patterns support `*`,
//! `?`, multiple patterns and `!` negation.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use globset::Glob;
use moftp_core::types::ConnectionUrl;

use crate::auth::AuthConfig;
use crate::known_hosts::wildcard_match;

const MAX_INCLUDE_DEPTH: usize = 8;

/// Token expansion context (`%d`, `%h`, `%r`, `%u`, `%%`).
#[derive(Debug, Clone, Copy, Default)]
pub struct TokenContext<'a> {
    pub home: &'a str,
    pub local_user: &'a str,
    pub remote_user: &'a str,
    pub host: &'a str,
}

/// Expand OpenSSH `ssh_config` tokens and leading `~` in a path/argument.
pub fn expand_tokens(value: &str, ctx: &TokenContext<'_>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('%') => {
                chars.next();
                out.push('%');
            }
            Some('d') => {
                chars.next();
                out.push_str(ctx.home);
            }
            Some('h') => {
                chars.next();
                out.push_str(ctx.host);
            }
            Some('u') => {
                chars.next();
                out.push_str(ctx.local_user);
            }
            Some('r') => {
                chars.next();
                out.push_str(ctx.remote_user);
            }
            _ => out.push('%'),
        }
    }
    if let Some(rest) = out.strip_prefix("~/") {
        if !ctx.home.is_empty() {
            return format!("{}/{}", ctx.home.trim_end_matches('/'), rest);
        }
    } else if out == "~" && !ctx.home.is_empty() {
        return ctx.home.to_string();
    }
    out
}

/// Expand tokens/tilde and resolve relative paths against `base_dir`.
pub fn expand_path(raw: &str, base_dir: &Path, ctx: &TokenContext<'_>) -> PathBuf {
    let expanded = expand_tokens(raw, ctx);
    let path = PathBuf::from(expanded);
    if path.is_absolute() {
        return path;
    }
    if path.starts_with("~") {
        return path;
    }
    base_dir.join(path)
}

/// Parse a boolean directive (`yes|no|true|false|1|0`).
fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "yes" | "true" | "on" | "1" => Some(true),
        "no" | "false" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// Options collected from all matching `Host` (and global) blocks.
#[derive(Debug, Clone, Default)]
pub struct HostOptions {
    /// `None` for global options (before any `Host`/`Match` directive).
    pub patterns: Option<Vec<String>>,
    pub host_name: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_files: Vec<PathBuf>,
    pub identities_only: Option<bool>,
    pub preferred_authentications: Option<Vec<String>>,
    pub pubkey_authentication: Option<bool>,
    pub password_authentication: Option<bool>,
    pub user_known_hosts_file: Vec<PathBuf>,
    pub strict_host_key_checking: Option<String>,
}

impl HostOptions {
    /// Merge another matching block into `self`; first obtained value wins.
    /// List-valued options (`IdentityFile`, `UserKnownHostsFile`) accumulate.
    pub fn merge_from(&mut self, other: &HostOptions) {
        if self.host_name.is_none() {
            self.host_name = other.host_name.clone();
        }
        if self.user.is_none() {
            self.user = other.user.clone();
        }
        if self.port.is_none() {
            self.port = other.port;
        }
        if self.identities_only.is_none() {
            self.identities_only = other.identities_only;
        }
        if self.preferred_authentications.is_none() {
            self.preferred_authentications = other.preferred_authentications.clone();
        }
        if self.pubkey_authentication.is_none() {
            self.pubkey_authentication = other.pubkey_authentication;
        }
        if self.password_authentication.is_none() {
            self.password_authentication = other.password_authentication;
        }
        if self.strict_host_key_checking.is_none() {
            self.strict_host_key_checking = other.strict_host_key_checking.clone();
        }
        for path in &other.identity_files {
            if !self.identity_files.contains(path) {
                self.identity_files.push(path.clone());
            }
        }
        for path in &other.user_known_hosts_file {
            if !self.user_known_hosts_file.contains(path) {
                self.user_known_hosts_file.push(path.clone());
            }
        }
    }
}

/// Parsed SSH client configuration.
#[derive(Debug, Clone, Default)]
pub struct SshConfig {
    blocks: Vec<HostOptions>,
}

impl SshConfig {
    /// Load `${HOME}/.ssh/config`, or the file named by `SSH_CONFIG`.
    /// A missing/unreadable file yields an empty config rather than an error.
    pub fn load_default() -> Self {
        let path = std::env::var_os("SSH_CONFIG")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|home| PathBuf::from(home).join(".ssh").join("config"))
            });
        let Some(path) = path else {
            return Self::default();
        };
        match Self::load(&path) {
            Ok(cfg) => cfg,
            Err(e) => {
                tracing::warn!("cannot read SSH config {}: {e}", path.display());
                Self::default()
            }
        }
    }

    /// Load a config file and recursively process `Include` directives.
    pub fn load(path: &Path) -> std::io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let mut visited = HashSet::new();
        Ok(Self::parse_inner(&text, base_dir, 0, &mut visited))
    }

    /// Parse config text without processing `Include` directives.
    pub fn parse(text: &str, base_dir: &Path) -> Self {
        let mut visited = HashSet::new();
        Self::parse_inner(text, base_dir, 0, &mut visited)
    }

    fn parse_inner(
        text: &str,
        base_dir: &Path,
        depth: usize,
        visited: &mut HashSet<PathBuf>,
    ) -> Self {
        let mut blocks: Vec<HostOptions> = Vec::new();
        let mut current: Option<usize> = None;
        let mut seen_section = false;
        let home = home_dir();
        let home_s = home.to_string_lossy().into_owned();
        let include_ctx = TokenContext {
            home: &home_s,
            ..Default::default()
        };

        for line in logical_lines(text) {
            let tokens = tokenize(&line);
            if tokens.is_empty() {
                continue;
            }
            let keyword = tokens[0].to_ascii_lowercase();
            let args = &tokens[1..];
            match keyword.as_str() {
                "host" => {
                    if args.is_empty() {
                        current = None;
                        continue;
                    }
                    blocks.push(HostOptions {
                        patterns: Some(args.to_vec()),
                        ..Default::default()
                    });
                    current = Some(blocks.len() - 1);
                    seen_section = true;
                }
                "match" => {
                    // Conditional blocks are intentionally ignored (B2 subset).
                    current = None;
                    seen_section = true;
                }
                "include" => {
                    if depth >= MAX_INCLUDE_DEPTH || args.is_empty() {
                        continue;
                    }
                    for pattern in args {
                        for included in expand_include(pattern, base_dir, &include_ctx) {
                            let key = included.canonicalize().unwrap_or_else(|_| included.clone());
                            if !visited.insert(key) {
                                continue;
                            }
                            let Ok(content) = std::fs::read_to_string(&included) else {
                                continue;
                            };
                            let inc_dir = included.parent().unwrap_or(base_dir);
                            let parsed = Self::parse_inner(&content, inc_dir, depth + 1, visited);
                            blocks.extend(parsed.blocks);
                            current = None;
                        }
                    }
                }
                _ => {
                    if current.is_none() && !seen_section {
                        // Global directives before any Host/Match block.
                        if matches!(
                            keyword.as_str(),
                            "hostname"
                                | "user"
                                | "port"
                                | "identityfile"
                                | "identitiesonly"
                                | "preferredauthentications"
                                | "pubkeyauthentication"
                                | "passwordauthentication"
                                | "userknownhostsfile"
                                | "stricthostkeychecking"
                        ) {
                            blocks.insert(0, HostOptions::default());
                            current = Some(0);
                        }
                    }
                    if let Some(idx) = current {
                        apply_directive(&mut blocks[idx], &keyword, args);
                    }
                }
            }
        }
        Self { blocks }
    }

    /// Effective options for `host`, merging all matching blocks in order.
    pub fn resolve(&self, host: &str) -> HostOptions {
        let mut out = HostOptions::default();
        for block in &self.blocks {
            if matches_host(host, block.patterns.as_deref()) {
                out.merge_from(block);
            }
        }
        out
    }

    /// Resolve the effective connection target and auth hints for `url`.
    ///
    /// Explicit URL / CLI `user` and `port` always take precedence over
    /// `ssh_config`; `auth.known_hosts` (embedder / `MOFTP_KNOWN_HOSTS`)
    /// takes precedence over `UserKnownHostsFile`.
    pub fn effective_for(&self, url: &ConnectionUrl, auth: &AuthConfig) -> EffectiveSsh {
        let local_user = std::env::var("USER")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("LOGNAME").ok().filter(|s| !s.is_empty()))
            .unwrap_or_default();
        let home = std::env::var("HOME").unwrap_or_default();

        let mut opts = self.resolve(&url.host);
        let host_alias = opts
            .host_name
            .as_deref()
            .map(|s| {
                expand_tokens(
                    s,
                    &TokenContext {
                        home: &home,
                        local_user: &local_user,
                        remote_user: url.user.as_deref().unwrap_or(&local_user),
                        host: &url.host,
                    },
                )
            })
            .unwrap_or_else(|| url.host.clone());
        // Also apply blocks matching the resolved HostName alias.
        if host_alias != url.host {
            let alias_opts = self.resolve(&host_alias);
            opts.merge_from(&alias_opts);
        }
        let connect_host = opts
            .host_name
            .as_deref()
            .map(|s| {
                expand_tokens(
                    s,
                    &TokenContext {
                        home: &home,
                        local_user: &local_user,
                        remote_user: url.user.as_deref().unwrap_or(&local_user),
                        host: &url.host,
                    },
                )
            })
            .unwrap_or_else(|| url.host.clone());
        let remote_user = url
            .user
            .clone()
            .or_else(|| opts.user.clone())
            .unwrap_or_else(|| local_user.clone());
        let ctx = TokenContext {
            home: &home,
            local_user: &local_user,
            remote_user: &remote_user,
            host: &connect_host,
        };
        let cfg_dir = home_dir().join(".ssh");
        let identity_files = opts
            .identity_files
            .iter()
            .map(|p| expand_path(&p.to_string_lossy(), &cfg_dir, &ctx))
            .collect();
        let known_hosts = auth.known_hosts.clone().or_else(|| {
            opts.user_known_hosts_file
                .first()
                .map(|p| expand_path(&p.to_string_lossy(), &cfg_dir, &ctx))
        });
        let strict = opts.strict_host_key_checking.as_deref().unwrap_or("");
        let auto_confirm = matches!(strict, "no" | "off" | "accept-new");
        let connect_url = ConnectionUrl {
            protocol: url.protocol,
            user: url.user.clone().or_else(|| opts.user.clone()),
            password: url.password.clone(),
            host: connect_host,
            port: url.port.or(opts.port),
            path: url.path.clone(),
        };
        EffectiveSsh {
            connect_url,
            identity_files,
            identities_only: opts.identities_only.unwrap_or(false),
            known_hosts,
            auto_confirm,
            pubkey_authentication: opts.pubkey_authentication,
            password_authentication: opts.password_authentication,
            preferred_authentications: opts.preferred_authentications,
        }
    }
}

/// Resolved SSH connection settings derived from `ssh_config`.
#[derive(Debug, Clone)]
pub struct EffectiveSsh {
    pub connect_url: ConnectionUrl,
    pub identity_files: Vec<PathBuf>,
    pub identities_only: bool,
    pub known_hosts: Option<PathBuf>,
    pub auto_confirm: bool,
    pub pubkey_authentication: Option<bool>,
    pub password_authentication: Option<bool>,
    pub preferred_authentications: Option<Vec<String>>,
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn matches_host(host: &str, patterns: Option<&[String]>) -> bool {
    let Some(patterns) = patterns else {
        return true;
    };
    let mut positive = false;
    for raw in patterns {
        let negated = raw.starts_with('!');
        let pattern = raw.strip_prefix('!').unwrap_or(raw);
        if wildcard_match(host, pattern) {
            if negated {
                return false;
            }
            positive = true;
        }
    }
    positive
}

fn apply_directive(block: &mut HostOptions, keyword: &str, args: &[String]) {
    if args.is_empty() {
        return;
    }
    match keyword {
        "hostname" => {
            if block.host_name.is_none() {
                block.host_name = Some(args[0].clone());
            }
        }
        "user" => {
            if block.user.is_none() {
                block.user = Some(args[0].clone());
            }
        }
        "port" => {
            if block.port.is_none() {
                if let Ok(port) = args[0].parse::<u16>() {
                    if port > 0 {
                        block.port = Some(port);
                    }
                }
            }
        }
        "identityfile" => {
            for raw in args {
                if !block
                    .identity_files
                    .iter()
                    .any(|p| p.as_os_str() == raw.as_str())
                {
                    block.identity_files.push(PathBuf::from(raw));
                }
            }
        }
        "identitiesonly" => {
            if block.identities_only.is_none() {
                block.identities_only = parse_bool(&args[0]);
            }
        }
        "preferredauthentications" => {
            if block.preferred_authentications.is_none() {
                block.preferred_authentications = Some(
                    args.iter()
                        .flat_map(|a| a.split(','))
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect(),
                );
            }
        }
        "pubkeyauthentication" => {
            if block.pubkey_authentication.is_none() {
                block.pubkey_authentication = parse_bool(&args[0]);
            }
        }
        "passwordauthentication" => {
            if block.password_authentication.is_none() {
                block.password_authentication = parse_bool(&args[0]);
            }
        }
        "userknownhostsfile" => {
            for raw in args {
                if raw.eq_ignore_ascii_case("none") {
                    continue;
                }
                let path = PathBuf::from(raw);
                if !block.user_known_hosts_file.contains(&path) {
                    block.user_known_hosts_file.push(path);
                }
            }
        }
        "stricthostkeychecking" => {
            if block.strict_host_key_checking.is_none() {
                block.strict_host_key_checking = Some(args[0].to_ascii_lowercase());
            }
        }
        _ => {
            tracing::debug!("ignoring unknown SSH config directive '{keyword}'");
        }
    }
}

fn expand_include(pattern: &str, base_dir: &Path, ctx: &TokenContext<'_>) -> Vec<PathBuf> {
    let expanded = expand_path(pattern, base_dir, ctx);
    let text = expanded.to_string_lossy();
    if !text.contains('*') && !text.contains('?') && !text.contains('[') {
        return vec![expanded];
    }
    let Ok(glob) = Glob::new(&text) else {
        return Vec::new();
    };
    let matcher = glob.compile_matcher();
    let parent = expanded.parent().unwrap_or(base_dir);
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(parent) {
        for entry in rd.flatten() {
            let path = entry.path();
            if matcher.is_match(&path) || matcher.is_match(entry.file_name()) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn logical_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut pending = String::new();
    for raw in text.lines() {
        let trimmed = raw.trim_end_matches('\r');
        if let Some(prefix) = trimmed.strip_suffix('\\') {
            pending.push_str(prefix);
            pending.push(' ');
        } else {
            pending.push_str(trimmed);
            out.push(std::mem::take(&mut pending));
        }
    }
    if !pending.is_empty() {
        out.push(pending);
    }
    out
}

/// Tokenize a config line, honouring `=` separators, quotes and `#` comments.
fn tokenize(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has_token = false;
    let mut prev_ws = true;
    for ch in line.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
            prev_ws = false;
            continue;
        }
        match ch {
            '#' if prev_ws => break,
            '"' | '\'' => {
                quote = Some(ch);
                has_token = true;
                prev_ws = false;
            }
            '=' | ' ' | '\t' | '\r' => {
                if has_token {
                    tokens.push(std::mem::take(&mut cur));
                    has_token = false;
                }
                prev_ws = true;
            }
            _ => {
                cur.push(ch);
                has_token = true;
                prev_ws = false;
            }
        }
    }
    if has_token {
        tokens.push(cur);
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    use moftp_core::types::Protocol;

    fn url(spec: &str) -> ConnectionUrl {
        ConnectionUrl::parse_with_default(spec, Protocol::Sftp).unwrap()
    }

    fn dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "moftp-sshconfig-{name}-{}-{}",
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
    fn multiple_hosts_first_value_wins() {
        let cfg = SshConfig::parse(
            "Host *.example.com\n  User alice\n  Port 2222\n\
             Host foo.example.com\n  User bob\n  Port 2200\n  HostName real.example.net\n",
            Path::new("/tmp"),
        );
        let foo = cfg.resolve("foo.example.com");
        assert_eq!(foo.user.as_deref(), Some("alice"));
        assert_eq!(foo.port, Some(2222));
        assert_eq!(foo.host_name.as_deref(), Some("real.example.net"));
        let bar = cfg.resolve("bar.example.com");
        assert_eq!(bar.user.as_deref(), Some("alice"));
        assert_eq!(bar.host_name, None);
    }

    #[test]
    fn wildcard_and_negation() {
        let cfg = SshConfig::parse(
            "Host *.internal !bad.internal\n  User intranet\n\
             Host ????\n  User short\n",
            Path::new("/tmp"),
        );
        assert_eq!(
            cfg.resolve("web.internal").user.as_deref(),
            Some("intranet")
        );
        assert_eq!(cfg.resolve("bad.internal").user, None);
        assert_eq!(cfg.resolve("abcd").user.as_deref(), Some("short"));
        assert_eq!(cfg.resolve("abcde").user, None);
    }

    #[test]
    fn case_insensitive_keywords_equals_and_comments() {
        let cfg = SshConfig::parse(
            "# leading comment\nHOST = myhost # trailing comment\n\
             user=Carol\nIdentitiesOnly = YES\nPort=2222\n",
            Path::new("/tmp"),
        );
        let opts = cfg.resolve("myhost");
        assert_eq!(opts.user.as_deref(), Some("Carol"));
        assert_eq!(opts.port, Some(2222));
        assert_eq!(opts.identities_only, Some(true));
    }

    #[test]
    fn quoted_values_and_unknown_directives_and_match() {
        let cfg = SshConfig::parse(
            "Host \"quoted host\"\n  User \"alice smith\"\n  ForwardAgent yes\n  \
             SomeFutureKeyword whatever 42\n\
             Match host other\n  User ignored\n  Port 9999\n",
            Path::new("/tmp"),
        );
        let opts = cfg.resolve("quoted host");
        assert_eq!(opts.user.as_deref(), Some("alice smith"));
        assert_eq!(opts.port, None);
        assert_eq!(cfg.resolve("other").user, None);
    }

    #[test]
    fn include_glob_and_relative_paths() {
        let base = dir("include");
        let conf_d = base.join("conf.d");
        std::fs::create_dir_all(&conf_d).unwrap();
        std::fs::write(conf_d.join("a.conf"), "Host a\n  User from-a\n").unwrap();
        std::fs::write(conf_d.join("b.conf"), "Host b\n  User from-b\n").unwrap();
        std::fs::write(
            base.join("main"),
            "Include conf.d/*.conf\nHost main\n  User from-main\n",
        )
        .unwrap();
        let cfg = SshConfig::load(&base.join("main")).unwrap();
        assert_eq!(cfg.resolve("a").user.as_deref(), Some("from-a"));
        assert_eq!(cfg.resolve("b").user.as_deref(), Some("from-b"));
        assert_eq!(cfg.resolve("main").user.as_deref(), Some("from-main"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn include_cycle_does_not_hang() {
        let base = dir("cycle");
        std::fs::write(base.join("a"), "Include b\nHost a\n  User a\n").unwrap();
        std::fs::write(base.join("b"), "Include a\nHost b\n  User b\n").unwrap();
        let cfg = SshConfig::load(&base.join("a")).unwrap();
        assert_eq!(cfg.resolve("a").user.as_deref(), Some("a"));
        assert_eq!(cfg.resolve("b").user.as_deref(), Some("b"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn token_and_tilde_expansion() {
        let ctx = TokenContext {
            home: "/home/alice",
            local_user: "alice",
            remote_user: "bob",
            host: "server.example",
        };
        assert_eq!(
            expand_tokens("~/.ssh/id_%h_%r_%u_%d_%%", &ctx),
            "/home/alice/.ssh/id_server.example_bob_alice_/home/alice_%"
        );
        let path = expand_path("%d/keys/id_%h", Path::new("/unused"), &ctx);
        assert_eq!(path, PathBuf::from("/home/alice/keys/id_server.example"));
    }

    #[test]
    fn explicit_url_user_and_port_win_over_config() {
        let cfg = SshConfig::parse(
            "Host alias\n  HostName 127.0.0.1\n  User configuser\n  Port 2222\n",
            Path::new("/tmp"),
        );
        let auth = AuthConfig::default();
        let eff = cfg.effective_for(&url("sftp://alias"), &auth);
        assert_eq!(eff.connect_url.host, "127.0.0.1");
        assert_eq!(eff.connect_url.user.as_deref(), Some("configuser"));
        assert_eq!(eff.connect_url.port, Some(2222));

        let eff = cfg.effective_for(&url("sftp://urluser@alias:2200"), &auth);
        assert_eq!(eff.connect_url.user.as_deref(), Some("urluser"));
        assert_eq!(eff.connect_url.port, Some(2200));
    }

    #[test]
    fn identity_files_and_auth_flags() {
        let cfg = SshConfig::parse(
            "Host *.corp\n  IdentityFile ~/.ssh/id_%h\n  IdentityFile ~/.ssh/fallback\n\
             IdentitiesOnly yes\n  PubkeyAuthentication yes\n  PasswordAuthentication no\n\
             PreferredAuthentications publickey,keyboard-interactive\n\
             UserKnownHostsFile ~/.ssh/known_corp\n  StrictHostKeyChecking accept-new\n",
            Path::new("/tmp"),
        );
        let auth = AuthConfig::default();
        let eff = cfg.effective_for(&url("sftp://host.corp"), &auth);
        assert_eq!(eff.identity_files.len(), 2);
        assert!(
            eff.identity_files[0]
                .to_string_lossy()
                .ends_with("/.ssh/id_host.corp"),
            "{:?}",
            eff.identity_files
        );
        assert!(eff.identities_only);
        assert_eq!(eff.pubkey_authentication, Some(true));
        assert_eq!(eff.password_authentication, Some(false));
        assert_eq!(
            eff.preferred_authentications.as_deref(),
            Some(&["publickey".to_string(), "keyboard-interactive".to_string()][..])
        );
        assert!(eff
            .known_hosts
            .unwrap()
            .to_string_lossy()
            .ends_with("/.ssh/known_corp"));
        assert!(eff.auto_confirm);
    }

    #[test]
    fn known_hosts_env_override_beats_config_file() {
        let cfg = SshConfig::parse(
            "Host h\n  UserKnownHostsFile ~/.ssh/from_config\n",
            Path::new("/tmp"),
        );
        let auth = AuthConfig {
            known_hosts: Some(PathBuf::from("/tmp/from_env")),
            ..Default::default()
        };
        let eff = cfg.effective_for(&url("sftp://h"), &auth);
        assert_eq!(eff.known_hosts, Some(PathBuf::from("/tmp/from_env")));
        let eff = cfg.effective_for(&url("sftp://h"), &AuthConfig::default());
        assert!(eff
            .known_hosts
            .unwrap()
            .to_string_lossy()
            .ends_with("/.ssh/from_config"));
    }
}
