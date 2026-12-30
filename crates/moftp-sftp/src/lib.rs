//! SFTP backend built on `russh 0.66` and `russh-sftp 4` (WBS T3.1–T3.4).
//!
//! Authentication follows SPEC.md §5.3; host key verification uses
//! [`known_hosts`]; range IO and packet limits live in [`io`].

pub mod auth;
pub mod io;
pub mod known_hosts;
pub mod ssh_config;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use moftp_core::error::{Error, Result};
use moftp_core::fs::{BoxReader, RemoteFs};
use moftp_core::path::{basename, join_remote, normalize_remote};
use moftp_core::settings::Settings;
use moftp_core::types::{Caps, ConnectionUrl, Entry, EntryKind, Protocol};
use russh::client::{Config as RusshConfig, Handle};
use russh::keys::PublicKeyOrCertificate;
use russh_sftp::client::{error::Error as SftpError, SftpSession};
use russh_sftp::protocol::{FileAttributes, Status, StatusCode};
use tokio::sync::{RwLock, RwLockReadGuard};

use crate::auth::AuthConfig;
use crate::known_hosts::{append_known_host, KnownHosts};

struct Session {
    handle: Handle<SftpHandler>,
    sftp: Arc<SftpSession>,
}

/// russh client handler performing host key verification in `check_server_key`.
pub struct SftpHandler {
    host: String,
    port: u16,
    auth: AuthConfig,
    /// Captures the verification error so `connect` can return a descriptive `Error::Auth`.
    rejection: Arc<StdMutex<Option<String>>>,
}

impl SftpHandler {
    fn new(url: &ConnectionUrl, auth: &AuthConfig) -> (Self, Arc<StdMutex<Option<String>>>) {
        let rejection = Arc::new(StdMutex::new(None));
        let handler = Self {
            host: url.host.clone(),
            port: url.port_or_default(),
            auth: auth.clone(),
            rejection: rejection.clone(),
        };
        (handler, rejection)
    }

    async fn verify_key(
        &self,
        public: &russh::keys::PublicKey,
    ) -> std::result::Result<bool, String> {
        if self.auth.auto_confirm {
            return known_hosts::verify_or_learn(
                &self.host,
                self.port,
                public,
                self.auth.known_hosts.as_deref(),
                true,
            )
            .map(|_| true);
        }
        let path = match &self.auth.known_hosts {
            Some(p) => p.clone(),
            None => known_hosts::default_known_hosts_path().ok_or_else(|| {
                "cannot locate ~/.ssh/known_hosts (set HOME or sftp:auto-confirm)".to_string()
            })?,
        };
        let known =
            KnownHosts::load(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        for warning in known.warnings() {
            tracing::warn!("{warning}");
        }
        let fingerprint = auth::key_fingerprint(public);
        let verdict = known.verify(&self.host, self.port, public);
        match verdict {
            known_hosts::HostKeyVerdict::Trusted => Ok(true),
            known_hosts::HostKeyVerdict::Revoked => {
                known_hosts::verify_or_learn(&self.host, self.port, public, Some(&path), false)
                    .map(|_| true)
            }
            known_hosts::HostKeyVerdict::Mismatch => {
                known_hosts::verify_or_learn(&self.host, self.port, public, Some(&path), false)
                    .map(|_| true)
            }
            known_hosts::HostKeyVerdict::Unknown => {
                if let Some(interactive) = &self.auth.interactive {
                    if interactive
                        .confirm_host_key(&self.host, self.port, &fingerprint)
                        .await
                    {
                        tracing::warn!(
                            "user accepted unknown SSH host key for {}:{} ({fingerprint})",
                            self.host,
                            self.port
                        );
                        if let Err(e) = append_known_host(&self.host, self.port, public, &path) {
                            tracing::warn!("failed to record accepted host key: {e}");
                        }
                        return Ok(true);
                    }
                }
                known_hosts::verify_or_learn(&self.host, self.port, public, Some(&path), false)
                    .map(|_| true)
            }
        }
    }
}

impl russh::client::Handler for SftpHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        match self.verify_key(&server_public_key.public_key()).await {
            Ok(true) => Ok(true),
            Ok(false) => {
                *self.rejection.lock().unwrap() = Some("host key rejected".into());
                Ok(false)
            }
            Err(reason) => {
                *self.rejection.lock().unwrap() = Some(reason);
                Ok(false)
            }
        }
    }
}

/// SFTP implementation of [`RemoteFs`].
pub struct SftpBackend {
    url: ConnectionUrl,
    /// Target URL after `~/.ssh/config` (`HostName`, `Port`, `User`) resolution.
    effective_url: ConnectionUrl,
    settings: Settings,
    auth: AuthConfig,
    inner: Arc<RwLock<Option<Session>>>,
    cwd: StdMutex<String>,
    home: StdMutex<String>,
    caps: Caps,
    closed: AtomicBool,
}

impl std::fmt::Debug for SftpBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SftpBackend")
            .field("url", &self.url.redacted())
            .field("connected", &!self.closed.load(Ordering::Acquire))
            .finish()
    }
}

fn sftp_caps() -> Caps {
    Caps {
        mlsd: true,
        rest_download: true,
        rest_upload: true,
        append: true,
        size: true,
        mdtm: true,
        chmod: true,
        chown: true,
        symlink: true,
        utf8: true,
        tls: true,
        parallel: true,
        raw_command: false,
    }
}

impl SftpBackend {
    /// Connect using credentials from URL, `Settings` and environment.
    pub async fn connect(url: ConnectionUrl, settings: Settings) -> Result<Self> {
        let auth = AuthConfig::from_settings(&settings, &url);
        Self::connect_with_auth(url, settings, auth).await
    }

    /// Connect with explicit authentication configuration (identity, password,
    /// interactive callback, known_hosts path, auto-confirm).
    pub async fn connect_with_auth(
        url: ConnectionUrl,
        settings: Settings,
        mut auth: AuthConfig,
    ) -> Result<Self> {
        // Settings override switch for host key verification also applies when
        // an explicit AuthConfig was supplied by the caller.
        auth.auto_confirm |=
            settings.bool("sftp:auto-confirm") || !settings.bool("ssl:verify-certificate");
        // Apply ~/.ssh/config (SSH_CONFIG override) right before connecting.
        // Explicit URL / CLI user, port and AuthConfig.known_hosts win.
        let effective = ssh_config::SshConfig::load_default().effective_for(&url, &auth);
        auth.identity_files = effective.identity_files;
        auth.identities_only |= effective.identities_only;
        auth.pubkey_authentication = effective.pubkey_authentication;
        auth.password_authentication = effective.password_authentication;
        auth.preferred_authentications = effective.preferred_authentications;
        auth.known_hosts = effective.known_hosts;
        auth.auto_confirm |= effective.auto_confirm;
        let (handle, sftp, initial_cwd) =
            connect_session(&effective.connect_url, &auth, &settings).await?;
        let initial_cwd = normalize_remote(&initial_cwd);
        Ok(Self {
            url,
            effective_url: effective.connect_url,
            settings,
            auth,
            inner: Arc::new(RwLock::new(Some(Session {
                handle,
                sftp: Arc::new(sftp),
            }))),
            cwd: StdMutex::new(initial_cwd.clone()),
            home: StdMutex::new(initial_cwd),
            caps: sftp_caps(),
            closed: AtomicBool::new(false),
        })
    }

    fn resolve(&self, path: &str) -> String {
        let cwd = self.cwd.lock().unwrap().clone();
        let joined = join_remote(&cwd, path);
        if joined == "~" || joined.starts_with("~/") {
            let home = self.home.lock().unwrap().clone();
            return normalize_remote(&joined.replacen('~', home.trim_end_matches('/'), 1));
        }
        normalize_remote(&joined)
    }

    async fn session(&self) -> Result<RwLockReadGuard<'_, Option<Session>>> {
        let guard = self.inner.read().await;
        if guard.is_none() {
            return Err(Error::NotConnected(self.url.redacted()));
        }
        Ok(guard)
    }

    fn entry_from_attrs(
        name: String,
        path: String,
        attrs: &FileAttributes,
        link_target: Option<String>,
    ) -> Entry {
        let kind = EntryKind::from_mode(attrs.permissions.unwrap_or(0));
        let modified = attrs
            .mtime
            .and_then(|t| DateTime::from_timestamp(t as i64, 0));
        Entry {
            name,
            path,
            kind,
            size: attrs.size,
            modified,
            perms: attrs.permissions,
            link_target,
            raw: None,
        }
    }
}

async fn connect_session(
    url: &ConnectionUrl,
    auth: &AuthConfig,
    settings: &Settings,
) -> Result<(Handle<SftpHandler>, SftpSession, String)> {
    let (handler, rejection) = SftpHandler::new(url, auth);
    let russh_cfg = RusshConfig {
        nodelay: true,
        ..Default::default()
    };
    let addr = if url.host.contains(':') {
        format!("[{}]:{}", url.host, url.port_or_default())
    } else {
        format!("{}:{}", url.host, url.port_or_default())
    };
    let timeout = Duration::from_secs(settings.int("net:timeout").max(1) as u64);

    let mut handle = tokio::time::timeout(
        timeout,
        russh::client::connect(Arc::new(russh_cfg), addr, handler),
    )
    .await
    .map_err(|_| Error::Timeout)?
    .map_err(|e| classify_russh_error(e, &rejection))?;

    auth::authenticate(&mut handle, url, auth).await?;

    let channel = handle
        .channel_open_session()
        .await
        .map_err(|e| classify_russh_error(e, &rejection))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| classify_russh_error(e, &rejection))?;

    let sftp = SftpSession::new_with_config(channel.into_stream(), io::sftp_config(settings))
        .await
        .map_err(|e| io::map_sftp_error(e, "."))?;
    let home = sftp
        .canonicalize(".")
        .await
        .map_err(|e| io::map_sftp_error(e, "."))?
        .to_string();
    Ok((handle, sftp, home))
}

fn classify_russh_error(err: russh::Error, rejection: &StdMutex<Option<String>>) -> Error {
    if let Some(reason) = rejection.lock().unwrap().take() {
        return Error::Auth(reason);
    }
    let msg = err.to_string();
    if msg.contains("timed out") || msg.contains("Timeout") {
        Error::Timeout
    } else {
        Error::Connect(format!("SSH connection failed: {msg}"))
    }
}

fn classify_russh_op_error(err: russh::Error) -> Error {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("disconnect")
        || lower.contains("send error")
        || lower.contains("recv error")
        || lower.contains("closed")
        || lower.contains("channel")
    {
        Error::Connect(format!("SSH session lost: {msg}"))
    } else {
        Error::Remote(format!("SSH error: {msg}"))
    }
}

#[async_trait::async_trait]
impl RemoteFs for SftpBackend {
    fn url(&self) -> &ConnectionUrl {
        &self.url
    }

    fn caps(&self) -> Caps {
        self.caps.clone()
    }

    async fn pwd(&self) -> Result<String> {
        let guard = self.session().await?;
        let cur = self.cwd.lock().unwrap().clone();
        // SFTP has no server-side cwd request; canonicalize the client-tracked
        // cwd (initialized from canonicalize(".") on connect).
        match guard.as_ref().unwrap().sftp.canonicalize(&cur).await {
            Ok(s) => Ok(normalize_remote(&s.to_string())),
            Err(e) => {
                let err = io::map_sftp_error(e, &cur);
                if err.is_retryable() {
                    Err(err)
                } else {
                    Ok(cur)
                }
            }
        }
    }

    async fn cwd(&self, path: &str) -> Result<String> {
        let target = self.resolve(path);
        let guard = self.session().await?;
        let sftp = &guard.as_ref().unwrap().sftp;
        let attrs = sftp
            .metadata(&target)
            .await
            .map_err(|e| io::map_sftp_error(e, &target))?;
        if !attrs.is_dir() {
            return Err(Error::Path(format!("{path}: not a directory")));
        }
        let canonical = sftp
            .canonicalize(&target)
            .await
            .map_err(|e| io::map_sftp_error(e, &target))?
            .to_string();
        let canonical = normalize_remote(&canonical);
        *self.cwd.lock().unwrap() = canonical.clone();
        Ok(canonical)
    }

    async fn cdup(&self) -> Result<String> {
        let cur = self.pwd().await?;
        if cur == "/" {
            return Err(Error::Path("/".into()));
        }
        self.cwd(&format!("{cur}/..")).await
    }

    async fn list(&self, path: Option<&str>) -> Result<Vec<Entry>> {
        let dir = self.resolve(path.unwrap_or("."));
        let guard = self.session().await?;
        let sftp = &guard.as_ref().unwrap().sftp;
        let rd = sftp
            .read_dir(&dir)
            .await
            .map_err(|e| io::map_sftp_error(e, &dir))?;
        let mut entries = Vec::new();
        for de in rd {
            let name = de.file_name().to_string();
            if name == "." || name == ".." {
                continue;
            }
            let full = join_remote(&dir, &name);
            let attrs = match sftp.symlink_metadata(&full).await {
                Ok(a) => a,
                Err(_) => de.metadata(),
            };
            let kind = EntryKind::from_mode(attrs.permissions.unwrap_or(0));
            let link_target = if kind == EntryKind::Link {
                sftp.read_link(&full).await.ok().map(|s| s.to_string())
            } else {
                None
            };
            entries.push(Self::entry_from_attrs(name, full, &attrs, link_target));
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    async fn stat(&self, path: &str) -> Result<Entry> {
        let target = self.resolve(path);
        let guard = self.session().await?;
        let sftp = &guard.as_ref().unwrap().sftp;
        let attrs = sftp
            .symlink_metadata(&target)
            .await
            .map_err(|e| io::map_sftp_error(e, &target))?;
        let kind = EntryKind::from_mode(attrs.permissions.unwrap_or(0));
        let link_target = if kind == EntryKind::Link {
            sftp.read_link(&target).await.ok().map(|s| s.to_string())
        } else {
            None
        };
        Ok(Self::entry_from_attrs(
            basename(&target),
            target,
            &attrs,
            link_target,
        ))
    }

    async fn mkdir(&self, path: &str, parents: bool) -> Result<()> {
        let target = self.resolve(path);
        let guard = self.session().await?;
        let sftp = &guard.as_ref().unwrap().sftp;
        if !parents {
            return sftp
                .create_dir(&target)
                .await
                .map_err(|e| io::map_sftp_error(e, &target));
        }
        let mut current = String::from("/");
        for seg in target
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
        {
            current.push_str(seg);
            let part = current.clone();
            current.push('/');
            match sftp.metadata(&part).await {
                Ok(attrs) if attrs.is_dir() => continue,
                Ok(_) => {
                    return Err(Error::Path(format!(
                        "{part}: exists and is not a directory"
                    )))
                }
                Err(SftpError::Status(Status {
                    status_code: StatusCode::NoSuchFile,
                    ..
                })) => {
                    sftp.create_dir(&part)
                        .await
                        .map_err(|e| io::map_sftp_error(e, &part))?;
                }
                Err(e) => return Err(io::map_sftp_error(e, &part)),
            }
        }
        Ok(())
    }

    async fn rmdir(&self, path: &str) -> Result<()> {
        let target = self.resolve(path);
        let guard = self.session().await?;
        guard
            .as_ref()
            .unwrap()
            .sftp
            .remove_dir(&target)
            .await
            .map_err(|e| io::map_sftp_error(e, &target))
    }

    async fn remove(&self, path: &str) -> Result<()> {
        let target = self.resolve(path);
        let guard = self.session().await?;
        guard
            .as_ref()
            .unwrap()
            .sftp
            .remove_file(&target)
            .await
            .map_err(|e| io::map_sftp_error(e, &target))
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let src = self.resolve(from);
        let dst = self.resolve(to);
        let guard = self.session().await?;
        guard
            .as_ref()
            .unwrap()
            .sftp
            .rename(&src, &dst)
            .await
            .map_err(|e| io::map_sftp_error(e, &src))
    }

    async fn chmod(&self, path: &str, mode: u32) -> Result<()> {
        let target = self.resolve(path);
        let guard = self.session().await?;
        guard
            .as_ref()
            .unwrap()
            .sftp
            .set_metadata(
                &target,
                FileAttributes {
                    permissions: Some(mode & 0o7777),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| io::map_sftp_error(e, &target))
    }

    async fn chown(&self, path: &str, uid: Option<u32>, gid: Option<u32>) -> Result<()> {
        let target = self.resolve(path);
        let guard = self.session().await?;
        let sftp = &guard.as_ref().unwrap().sftp;
        let current = sftp
            .metadata(&target)
            .await
            .map_err(|e| io::map_sftp_error(e, &target))?;
        let attrs = FileAttributes {
            uid: uid.or(current.uid),
            gid: gid.or(current.gid),
            ..Default::default()
        };
        sftp.set_metadata(&target, attrs)
            .await
            .map_err(|e| io::map_sftp_error(e, &target))
    }

    async fn symlink(&self, target: &str, link: &str) -> Result<()> {
        let link_path = self.resolve(link);
        let guard = self.session().await?;
        // russh-sftp 4 serializes Symlink { linkpath, targetpath }, whereas
        // OpenSSH sftp-server follows draft-02 order (targetpath, linkpath).
        // Pass target first and link path second so OpenSSH creates `link -> target`.
        guard
            .as_ref()
            .unwrap()
            .sftp
            .symlink(target, &link_path)
            .await
            .map_err(|e| io::map_sftp_error(e, &link_path))
    }

    async fn readlink(&self, path: &str) -> Result<String> {
        let target = self.resolve(path);
        let guard = self.session().await?;
        let link = guard
            .as_ref()
            .unwrap()
            .sftp
            .read_link(&target)
            .await
            .map_err(|e| io::map_sftp_error(e, &target))?;
        Ok(link.to_string())
    }

    async fn size(&self, path: &str) -> Result<u64> {
        let target = self.resolve(path);
        let guard = self.session().await?;
        let attrs = guard
            .as_ref()
            .unwrap()
            .sftp
            .metadata(&target)
            .await
            .map_err(|e| io::map_sftp_error(e, &target))?;
        if attrs.is_dir() {
            return Err(Error::Path(format!("{path}: is a directory")));
        }
        attrs
            .size
            .ok_or_else(|| Error::Remote(format!("{path}: SFTP response has no size")))
    }

    async fn mdtm(&self, path: &str) -> Result<Option<DateTime<Utc>>> {
        let target = self.resolve(path);
        let guard = self.session().await?;
        let attrs = guard
            .as_ref()
            .unwrap()
            .sftp
            .metadata(&target)
            .await
            .map_err(|e| io::map_sftp_error(e, &target))?;
        Ok(attrs
            .mtime
            .and_then(|t| DateTime::from_timestamp(t as i64, 0)))
    }

    async fn read_range(&self, path: &str, offset: u64, limit: Option<u64>) -> Result<BoxReader> {
        let target = self.resolve(path);
        let guard = self.session().await?;
        io::open_range(&guard.as_ref().unwrap().sftp, &target, offset, limit).await
    }

    async fn write_from(&self, path: &str, offset: u64, reader: BoxReader) -> Result<u64> {
        let target = self.resolve(path);
        let guard = self.session().await?;
        io::write_from(
            &guard.as_ref().unwrap().sftp,
            &target,
            offset,
            reader,
            &self.settings,
        )
        .await
    }

    async fn raw_command(&self, _cmd: &str) -> Result<String> {
        Err(Error::Unsupported(
            "SFTP does not support raw protocol commands".into(),
        ))
    }

    async fn noop(&self) -> Result<()> {
        let guard = self.session().await?;
        let session = guard.as_ref().unwrap();
        session
            .handle
            .send_keepalive(true)
            .await
            .map_err(classify_russh_op_error)?;
        session
            .sftp
            .canonicalize(".")
            .await
            .map_err(|e| io::map_sftp_error(e, "."))?;
        Ok(())
    }

    async fn close(&self) -> Result<()> {
        let mut guard = self.inner.write().await;
        if let Some(session) = guard.take() {
            let _ = session.sftp.close().await;
            let _ = session
                .handle
                .disconnect(russh::Disconnect::ByApplication, "", "")
                .await;
        }
        self.closed.store(true, Ordering::Release);
        Ok(())
    }

    async fn reconnect(&self) -> Result<()> {
        let saved_cwd = self.cwd.lock().unwrap().clone();
        let (handle, sftp, home) = connect_session(&self.effective_url, &self.auth, &self.settings)
            .await
            .map_err(|e| match e {
                Error::Timeout | Error::Auth(_) => e,
                other => Error::Connect(format!("reconnect failed: {other}")),
            })?;
        let home = normalize_remote(&home);
        let restored = if saved_cwd == home {
            home.clone()
        } else {
            match sftp.metadata(&saved_cwd).await {
                Ok(attrs) if attrs.is_dir() => sftp
                    .canonicalize(&saved_cwd)
                    .await
                    .ok()
                    .map(|s| normalize_remote(&s.to_string()))
                    .unwrap_or_else(|| home.clone()),
                _ => home.clone(),
            }
        };
        *self.home.lock().unwrap() = home;
        *self.cwd.lock().unwrap() = restored;
        *self.inner.write().await = Some(Session {
            handle,
            sftp: Arc::new(sftp),
        });
        self.closed.store(false, Ordering::Release);
        Ok(())
    }
}

impl Drop for SftpBackend {
    fn drop(&mut self) {
        if !self.closed.load(Ordering::Acquire) {
            // Best-effort cleanup is performed by dropping the inner session.
            self.closed.store(true, Ordering::Release);
        }
    }
}

/// Helper for tests / callers to construct a URL plus settings for an SFTP site.
pub fn sftp_url(host: &str, port: u16, user: Option<&str>, path: Option<&str>) -> ConnectionUrl {
    let mut url = "sftp://".to_string();
    if let Some(user) = user {
        url.push_str(user);
        url.push('@');
    }
    url.push_str(host);
    if port != 22 {
        url.push_str(&format!(":{port}"));
    }
    if let Some(path) = path {
        url.push_str(path);
    }
    ConnectionUrl::parse_with_default(&url, Protocol::Sftp).expect("valid sftp URL")
}
