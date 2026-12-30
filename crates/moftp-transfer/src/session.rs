//! Session and connection management (PLAN §2, T4 infrastructure).
//!
//! [`SessionManager`] owns the shared settings, progress sink, rate limiter and
//! the list of open sessions. Every [`Session`] carries its own remote FS along
//! with remote/local working directories and navigation history so that
//! mirror / jobs / CLI can share one connection pool.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock as StdRwLock};

use moftp_core::error::{Error, Result};
use moftp_core::local::LocalFs;
use moftp_core::rate::RateLimiter;
use moftp_core::settings::SharedSettings;
use moftp_core::types::{ConnectionUrl, Protocol};
use moftp_core::{DynFs, ProgressSink};
use moftp_ftp::FtpBackend;
use moftp_sftp::auth::{AuthConfig, InteractiveAuth};
use moftp_sftp::SftpBackend;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use crate::ops::common::settings_read;

/// A single opened site (or `file://` root).
pub struct Session {
    pub url: ConnectionUrl,
    pub fs: DynFs,
    pub cwd: RwLock<String>,
    pub lcwd: RwLock<PathBuf>,
    pub cwd_history: RwLock<Vec<String>>,
    pub lcwd_history: RwLock<Vec<PathBuf>>,
}

impl Session {
    pub fn new(url: ConnectionUrl, fs: DynFs, cwd: String, lcwd: PathBuf) -> Self {
        Self {
            url,
            fs,
            cwd: RwLock::new(cwd),
            lcwd: RwLock::new(lcwd),
            cwd_history: RwLock::new(Vec::new()),
            lcwd_history: RwLock::new(Vec::new()),
        }
    }

    /// Push the current remote cwd onto the history stack before changing it.
    pub async fn push_cwd(&self) {
        let cur = self.cwd.read().await.clone();
        let mut history = self.cwd_history.write().await;
        history.push(cur);
    }

    /// Push the current local cwd onto the history stack before changing it.
    pub async fn push_lcwd(&self) {
        let cur = self.lcwd.read().await.clone();
        let mut history = self.lcwd_history.write().await;
        history.push(cur);
    }

    /// Pop the previous remote cwd (`cd -`).
    pub async fn pop_cwd(&self) -> Option<String> {
        self.cwd_history.write().await.pop()
    }

    /// Pop the previous local cwd (`lcd -`).
    pub async fn pop_lcwd(&self) -> Option<PathBuf> {
        self.lcwd_history.write().await.pop()
    }
}

#[derive(Default)]
struct ManagerState {
    sessions: Vec<Arc<Session>>,
    current: Option<usize>,
}

/// Factory for constructing a `DynFs` for a connection.
/// Defaults to the built-in LocalFs / FTP / SFTP dispatch; tests and embedders
/// may install a wrapper (e.g. for fault injection or metrics).
pub type FsFactory = Arc<
    dyn Fn(
            ConnectionUrl,
            moftp_core::Settings,
        ) -> Pin<Box<dyn Future<Output = Result<DynFs>> + Send>>
        + Send
        + Sync,
>;

/// Pool of sessions plus all shared transfer resources.
pub struct SessionManager {
    settings: SharedSettings,
    progress: Arc<dyn ProgressSink>,
    limiter: RateLimiter,
    state: Mutex<ManagerState>,
    auth_template: StdRwLock<Option<AuthConfig>>,
    fs_factory: StdRwLock<Option<FsFactory>>,
    cancel: StdRwLock<CancellationToken>,
}

impl SessionManager {
    pub fn new(settings: SharedSettings, progress: Arc<dyn ProgressSink>) -> Self {
        let limiter = RateLimiter::default();
        let manager = Self {
            settings,
            progress,
            limiter,
            state: Mutex::new(ManagerState::default()),
            auth_template: StdRwLock::new(None),
            fs_factory: StdRwLock::new(None),
            cancel: StdRwLock::new(CancellationToken::new()),
        };
        manager.sync_rate_limiter();
        manager
    }

    /// Construct with an explicit SFTP authentication template.
    pub fn with_auth(
        settings: SharedSettings,
        progress: Arc<dyn ProgressSink>,
        auth: AuthConfig,
    ) -> Self {
        let manager = Self::new(settings, progress);
        *manager
            .auth_template
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(auth);
        manager
    }

    /// Install an interactive authentication callback for SFTP prompts.
    pub fn set_interactive_auth(&self, interactive: Arc<dyn InteractiveAuth>) {
        let mut guard = self
            .auth_template
            .write()
            .unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(cfg) => cfg.interactive = Some(interactive),
            None => {
                *guard = Some(AuthConfig {
                    interactive: Some(interactive),
                    // Installing the CLI interactive callback must not disable
                    // discovery of ~/.ssh/id_* keys (AuthConfig::default() has
                    // discover_default_keys=false for unit-test isolation).
                    discover_default_keys: true,
                    ..Default::default()
                });
            }
        }
    }

    /// Set the SFTP authentication template (identity, interactive callback,
    /// known_hosts, etc.). URL credentials always take precedence for password.
    pub fn set_auth_config(&self, auth: AuthConfig) {
        *self
            .auth_template
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(auth);
    }

    /// Build the effective SFTP auth config for a specific URL.
    pub fn auth_config(&self, url: &ConnectionUrl) -> AuthConfig {
        let mut auth = AuthConfig::from_settings(&settings_read(&self.settings), url);
        if let Some(tpl) = self
            .auth_template
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            auth.identity = tpl.identity.clone();
            if tpl.password.is_some() {
                auth.password = tpl.password.clone();
            }
            auth.password_env = tpl.password_env.clone();
            auth.agent_socket = tpl.agent_socket.clone();
            auth.use_agent = tpl.use_agent;
            if let Some(kh) = &tpl.known_hosts {
                auth.known_hosts = Some(kh.clone());
            }
            auth.interactive = tpl.interactive.clone();
            auth.discover_default_keys = tpl.discover_default_keys;
            auth.auto_confirm |= tpl.auto_confirm;
            auth.max_auth_tries = tpl.max_auth_tries;
        }
        // `~/.ssh/config` (SSH_CONFIG override) supplies user/port/identity/
        // known_hosts hints; explicit URL and template values win.
        let eff = moftp_sftp::ssh_config::SshConfig::load_default().effective_for(url, &auth);
        auth.identity_files = eff.identity_files;
        auth.identities_only |= eff.identities_only;
        auth.pubkey_authentication = eff.pubkey_authentication;
        auth.password_authentication = eff.password_authentication;
        auth.preferred_authentications = eff.preferred_authentications;
        auth.known_hosts = eff.known_hosts;
        auth.auto_confirm |= eff.auto_confirm;
        auth
    }

    /// Install a custom filesystem factory (useful for wrapping backends in
    /// tests or adding tracing/metrics).
    pub fn set_fs_factory(&self, factory: FsFactory) {
        *self.fs_factory.write().unwrap_or_else(|e| e.into_inner()) = Some(factory);
    }

    /// Remove a previously installed custom filesystem factory.
    pub fn clear_fs_factory(&self) {
        *self.fs_factory.write().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Synchronize the shared rate limiter with `net:limit-rate` /
    /// `net:limit-total-rate` and the byte quotas `net:limit-max` /
    /// `net:limit-total-max`. Hot `set` changes take effect on the next call.
    pub fn sync_rate_limiter(&self) {
        let s = settings_read(&self.settings);
        let total = s.int("net:limit-total-rate");
        let per = s.int("net:limit-rate");
        let rate = if total > 0 { total } else { per };
        self.limiter.set_rate(rate.max(0) as u64);
        self.limiter.set_limits(
            s.int("net:limit-max").max(0) as u64,
            s.int("net:limit-total-max").max(0) as u64,
        );
    }

    pub fn settings(&self) -> SharedSettings {
        Arc::clone(&self.settings)
    }

    pub fn progress(&self) -> Arc<dyn ProgressSink> {
        Arc::clone(&self.progress)
    }

    pub fn rate_limiter(&self) -> RateLimiter {
        self.sync_rate_limiter();
        self.limiter.clone()
    }

    /// Per-session/connection rate limiter sharing the global rate bucket and
    /// `net:limit-total-max` quota, with an independent `net:limit-max` budget.
    pub fn session_rate_limiter(&self) -> RateLimiter {
        self.sync_rate_limiter();
        self.limiter.new_session_limiter()
    }

    /// Root cancellation token; cancelling it aborts every in-flight transfer.
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Cancel all in-flight transfers managed by this session manager.
    pub fn cancel_all(&self) {
        self.cancel_token().cancel();
    }

    /// Replace the root cancellation token after an interactive SIGINT.
    pub fn reset_cancel(&self) {
        *self.cancel.write().unwrap_or_else(|e| e.into_inner()) = CancellationToken::new();
    }

    /// Establish a brand-new, independent backend connection for `url`.
    ///
    /// The returned session is *not* added to the interactive session list;
    /// pget uses this for its N independent connections.
    pub async fn connect_session(&self, url: &ConnectionUrl) -> Result<Arc<Session>> {
        let settings = settings_read(&self.settings).clone();
        let factory = self
            .fs_factory
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(factory) = factory {
            let fs = factory(url.clone(), settings).await?;
            let cwd = fs.pwd().await.unwrap_or_else(|_| "/".into());
            let lcwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            return Ok(Arc::new(Session::new(url.clone(), fs, cwd, lcwd)));
        }
        let fs: DynFs = match url.protocol {
            Protocol::File => Arc::new(LocalFs::new(url.clone())),
            Protocol::Ftp | Protocol::Ftpes | Protocol::Ftps => {
                Arc::new(FtpBackend::connect(url.clone(), settings).await?)
            }
            Protocol::Sftp => {
                let auth = self.auth_config(url);
                Arc::new(SftpBackend::connect_with_auth(url.clone(), settings, auth).await?)
            }
        };
        let cwd = match fs.pwd().await {
            Ok(p) => p,
            Err(_) => url.path.clone().unwrap_or_else(|| "/".into()),
        };
        let lcwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Ok(Arc::new(Session::new(url.clone(), fs, cwd, lcwd)))
    }

    /// Create a lightweight manager sharing settings, progress, rate limiter,
    /// factories and cancellation with `self`, but exposing only `session`.
    ///
    /// Mirror uses this so `TransferOps::get/put/pget` can target either side
    /// without mutating the interactive session list of the parent manager.
    pub fn scoped(&self, session: Arc<Session>) -> Arc<Self> {
        let mut state = ManagerState::default();
        state.sessions.push(session);
        state.current = Some(0);
        Arc::new(Self {
            settings: Arc::clone(&self.settings),
            progress: Arc::clone(&self.progress),
            limiter: self.limiter.clone(),
            state: Mutex::new(state),
            auth_template: StdRwLock::new(
                self.auth_template
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            ),
            fs_factory: StdRwLock::new(
                self.fs_factory
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            ),
            cancel: StdRwLock::new(self.cancel_token().child_token()),
        })
    }

    /// Open a new session for `url`, register it and make it current.
    pub async fn open(&self, url: &ConnectionUrl) -> Result<Arc<Session>> {
        let session = self.connect_session(url).await?;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.sessions.push(Arc::clone(&session));
        state.current = Some(state.sessions.len() - 1);
        Ok(session)
    }

    pub fn current(&self) -> Result<Arc<Session>> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.current.and_then(|i| state.sessions.get(i)) {
            Some(s) => Ok(Arc::clone(s)),
            None => Err(Error::NotConnected("no current session".into())),
        }
    }

    pub fn sessions(&self) -> Vec<Arc<Session>> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.sessions.clone()
    }

    /// Select the 0-based session slot.
    pub fn select(&self, index: usize) -> Result<Arc<Session>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let session = state
            .sessions
            .get(index)
            .ok_or_else(|| Error::Path(format!("no session at index {index}")))?
            .clone();
        state.current = Some(index);
        Ok(session)
    }

    /// Select the most recently opened session with the given `ConnectionUrl::key()`.
    pub fn select_by_key(&self, key: &str) -> Result<Arc<Session>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let index = state
            .sessions
            .iter()
            .rposition(|s| s.url.key() == key)
            .ok_or_else(|| Error::Path(format!("no session for key '{key}'")))?;
        let session = Arc::clone(&state.sessions[index]);
        state.current = Some(index);
        Ok(session)
    }

    /// Close and unregister the current session; selects the neighbouring slot.
    pub async fn close_current(&self) -> Result<()> {
        let old = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match state.current {
                Some(i) if i < state.sessions.len() => {
                    let old = state.sessions.remove(i);
                    state.current = if state.sessions.is_empty() {
                        None
                    } else {
                        Some(i.min(state.sessions.len() - 1))
                    };
                    Some(old)
                }
                _ => None,
            }
        };
        if let Some(session) = old {
            session.fs.close().await?;
        }
        Ok(())
    }

    /// Reconnect the current session, replacing it with a fresh connection to
    /// the same URL (preserving its slot in the session list).
    pub async fn reopen_current(&self) -> Result<Arc<Session>> {
        let (index, url) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match state.current {
                Some(i) if i < state.sessions.len() => (i, state.sessions[i].url.clone()),
                _ => return Err(Error::NotConnected("no current session".into())),
            }
        };
        let fresh = self.connect_session(&url).await?;
        let old = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut state.sessions[index], Arc::clone(&fresh))
        };
        let _ = old.fs.close().await;
        Ok(fresh)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::InteractiveAuth;
    use moftp_core::settings::Settings;

    struct NoopAuth;

    #[async_trait::async_trait]
    impl InteractiveAuth for NoopAuth {
        async fn password(&self, _host: &str, _user: &str) -> Option<String> {
            None
        }
    }

    #[test]
    fn interactive_auth_does_not_disable_default_key_discovery() {
        let manager = SessionManager::new(
            Arc::new(StdRwLock::new(Settings::default())),
            Arc::new(moftp_core::progress::SilentProgress),
        );
        manager.set_interactive_auth(Arc::new(NoopAuth));
        let url = ConnectionUrl {
            protocol: Protocol::Sftp,
            user: Some("test".into()),
            password: None,
            host: "127.0.0.1".into(),
            port: Some(22),
            path: None,
        };
        let auth = manager.auth_config(&url);
        assert!(
            auth.discover_default_keys,
            "CLI must discover ~/.ssh/id_* keys"
        );
        assert!(auth.interactive.is_some());
    }
}
