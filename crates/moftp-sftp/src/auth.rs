//! SSH authentication decision tree (SPEC.md §5.3).
//!
//! Order: `identity file → SSH agent → password → none → keyboard-interactive`.
//! Interactive prompts are supplied by an [`InteractiveAuth`] callback passed
//! through [`AuthConfig`]; this module never reads stdin directly.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use moftp_core::error::{Error, Result};
use moftp_core::settings::Settings;
use moftp_core::types::ConnectionUrl;
use russh::client::{Handle, KeyboardInteractiveAuthResponse};
use russh::keys::agent::client::AgentClient;
use russh::keys::{self, PrivateKeyWithHashAlg, PublicKey, PublicKeyBase64};

use crate::SftpHandler;

/// Default environment variable used by `--env-password` when none is named.
pub const DEFAULT_PASSWORD_ENV: &str = "LFTP_PASSWORD";

/// Optional interactive prompt callback supplied by the CLI / embedder.
#[async_trait]
pub trait InteractiveAuth: Send + Sync {
    /// Ask for the user's SSH password. Return `None` to decline/cancel.
    async fn password(&self, _host: &str, _user: &str) -> Option<String> {
        None
    }

    /// Ask for a passphrase to decrypt an encrypted private key file.
    async fn key_passphrase(&self, _path: &Path) -> Option<String> {
        None
    }

    /// Confirm an unknown host key (fingerprint in OpenSSH SHA256 format).
    /// Host key *mismatch* is never overridden by this callback.
    async fn confirm_host_key(&self, _host: &str, _port: u16, _fingerprint: &str) -> bool {
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordSource {
    Url,
    Env(String),
    Interactive,
}

/// A single step of the SPEC §5.3 authentication decision tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthStep {
    Identity(PathBuf),
    Agent,
    Password(PasswordSource),
    None,
    KeyboardInteractive,
}

#[derive(Clone)]
pub struct AuthConfig {
    /// Explicit identity file (private key).
    pub identity: Option<PathBuf>,
    /// Ordered identity files from `~/.ssh/config` (`IdentityFile`).
    pub identity_files: Vec<PathBuf>,
    /// Only use configured identity files (no default `~/.ssh/id_*` or agent).
    pub identities_only: bool,
    /// `PubkeyAuthentication` from `~/.ssh/config`.
    pub pubkey_authentication: Option<bool>,
    /// `PasswordAuthentication` from `~/.ssh/config`.
    pub password_authentication: Option<bool>,
    /// `PreferredAuthentications` from `~/.ssh/config`.
    pub preferred_authentications: Option<Vec<String>>,
    /// Password from URL, `-u` or `--env-password`.
    pub password: Option<String>,
    /// Environment variable checked when no URL password is given.
    pub password_env: Option<String>,
    /// Override for `SSH_AUTH_SOCK` (mainly for tests).
    pub agent_socket: Option<PathBuf>,
    /// Whether to consult `SSH_AUTH_SOCK` when `agent_socket` is not set.
    pub use_agent: bool,
    /// Override for `~/.ssh/known_hosts`.
    pub known_hosts: Option<PathBuf>,
    /// Interactive prompt callback (never reads stdin in this crate).
    pub interactive: Option<Arc<dyn InteractiveAuth>>,
    /// Discover `~/.ssh/id_ed25519`, `id_ecdsa`, `id_rsa` when no identity is given.
    pub discover_default_keys: bool,
    /// Skip host key verification (`sftp:auto-confirm`).
    pub auto_confirm: bool,
    /// Maximum SSH authentication attempts (OpenSSH MaxAuthTries default is 6).
    pub max_auth_tries: usize,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            identity: None,
            identity_files: Vec::new(),
            identities_only: false,
            pubkey_authentication: None,
            password_authentication: None,
            preferred_authentications: None,
            password: None,
            password_env: None,
            agent_socket: None,
            use_agent: true,
            known_hosts: None,
            interactive: None,
            discover_default_keys: false,
            auto_confirm: false,
            max_auth_tries: 6,
        }
    }
}

impl AuthConfig {
    /// Build authentication config from `Settings`, `ConnectionUrl` and environment.
    pub fn from_settings(settings: &Settings, url: &ConnectionUrl) -> Self {
        let auto_confirm =
            settings.bool("sftp:auto-confirm") || !settings.bool("ssl:verify-certificate");
        let known_hosts = std::env::var_os("MOFTP_KNOWN_HOSTS").map(PathBuf::from);
        Self {
            identity: None,
            identity_files: Vec::new(),
            identities_only: false,
            pubkey_authentication: None,
            password_authentication: None,
            preferred_authentications: None,
            password: url.password.clone(),
            password_env: Some(DEFAULT_PASSWORD_ENV.to_string()),
            agent_socket: None,
            use_agent: true,
            known_hosts,
            interactive: None,
            discover_default_keys: true,
            auto_confirm,
            max_auth_tries: 6,
        }
    }

    fn env_name(&self) -> &str {
        self.password_env.as_deref().unwrap_or(DEFAULT_PASSWORD_ENV)
    }

    /// Candidate identity files: explicit path, then configured `IdentityFile`
    /// entries, then standard `~/.ssh/id_*` files (unless `IdentitiesOnly`).
    pub fn identity_paths(&self) -> Vec<PathBuf> {
        if let Some(path) = &self.identity {
            return vec![path.clone()];
        }
        let mut paths = self.identity_files.clone();
        if self.discover_default_keys && !self.identities_only {
            if let Some(home) = std::env::var_os("HOME") {
                let dir = PathBuf::from(home).join(".ssh");
                for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
                    let candidate = dir.join(name);
                    if candidate.is_file() && !paths.contains(&candidate) {
                        paths.push(candidate);
                    }
                }
            }
        }
        paths
    }

    fn agent_socket_path(&self) -> Option<PathBuf> {
        if let Some(p) = &self.agent_socket {
            return Some(p.clone());
        }
        if self.use_agent {
            std::env::var_os("SSH_AUTH_SOCK").map(PathBuf::from)
        } else {
            None
        }
    }

    /// Resolve the configured password (URL → env → interactive).
    pub fn password(&self) -> Option<(String, PasswordSource)> {
        if let Some(p) = &self.password {
            return Some((p.clone(), PasswordSource::Url));
        }
        if let Ok(p) = std::env::var(self.env_name()) {
            if !p.is_empty() {
                return Some((p, PasswordSource::Env(self.env_name().to_string())));
            }
        }
        None
    }

    /// Ordered authentication steps per SPEC §5.3 (excluding user resolution).
    /// Honours `PubkeyAuthentication`, `PasswordAuthentication`,
    /// `IdentitiesOnly` and `PreferredAuthentications` from `~/.ssh/config`.
    pub fn steps(&self, _url: &ConnectionUrl) -> Vec<AuthStep> {
        let mut groups: Vec<(&'static str, Vec<AuthStep>)> = Vec::new();
        if self.pubkey_authentication != Some(false) {
            let mut pubkey: Vec<AuthStep> = self
                .identity_paths()
                .into_iter()
                .map(AuthStep::Identity)
                .collect();
            if !self.identities_only && self.agent_socket_path().is_some() {
                pubkey.push(AuthStep::Agent);
            }
            if !pubkey.is_empty() {
                groups.push(("publickey", pubkey));
            }
        }
        if self.password_authentication != Some(false) {
            let mut password = Vec::new();
            if let Some((_, source)) = self.password() {
                password.push(AuthStep::Password(source));
            } else if self.interactive.is_some() {
                password.push(AuthStep::Password(PasswordSource::Interactive));
            }
            if !password.is_empty() {
                groups.push(("password", password));
            }
        }
        groups.push(("none", vec![AuthStep::None]));
        groups.push(("keyboard-interactive", vec![AuthStep::KeyboardInteractive]));

        let order: Vec<String> = match &self.preferred_authentications {
            Some(list) if !list.is_empty() => list.clone(),
            _ => groups.iter().map(|(name, _)| (*name).to_string()).collect(),
        };
        let mut steps = Vec::new();
        for method in order {
            if let Some(idx) = groups.iter().position(|(name, _)| *name == method) {
                steps.append(&mut groups[idx].1);
            }
        }
        steps
    }
}

/// Resolve the SSH username: URL user, otherwise `$USER` / `$LOGNAME`.
pub fn resolve_user(url: &ConnectionUrl) -> Result<String> {
    if let Some(user) = url.user.as_deref().filter(|s| !s.is_empty()) {
        return Ok(user.to_string());
    }
    for var in ["USER", "LOGNAME"] {
        if let Ok(user) = std::env::var(var) {
            if !user.is_empty() {
                return Ok(user);
            }
        }
    }
    Err(Error::Auth(
        "no SSH username in URL and neither $USER nor $LOGNAME is set".into(),
    ))
}

/// Perform authentication on an established russh session handle.
pub async fn authenticate(
    session: &mut Handle<SftpHandler>,
    url: &ConnectionUrl,
    config: &AuthConfig,
) -> Result<()> {
    let user = resolve_user(url)?;
    let steps = config.steps(url);
    let max_tries = config.max_auth_tries.max(1);
    let mut attempts = 0usize;
    let mut errors = Vec::new();
    let host = url.host.as_str();

    for step in steps {
        if attempts >= max_tries {
            break;
        }
        match step {
            AuthStep::Identity(path) => {
                let private = match load_private_key(&path, config).await {
                    Ok(key) => key,
                    Err(e) => {
                        errors.push(format!("{}: {e}", path.display()));
                        continue;
                    }
                };
                attempts += 1;
                let hash_alg = session
                    .best_supported_rsa_hash()
                    .await
                    .ok()
                    .flatten()
                    .flatten();
                let key = PrivateKeyWithHashAlg::new(Arc::new(private), hash_alg);
                match session.authenticate_publickey(&user, key).await {
                    Ok(r) if r.success() => return Ok(()),
                    Ok(_) => errors.push(format!("{}: publickey rejected", path.display())),
                    Err(e) => errors.push(format!("{}: {e}", path.display())),
                }
            }
            AuthStep::Agent => {
                let Some(socket) = config.agent_socket_path() else {
                    continue;
                };
                let mut agent = match AgentClient::connect_uds(&socket).await {
                    Ok(a) => a,
                    Err(e) => {
                        errors.push(format!("agent {}: {e}", socket.display()));
                        continue;
                    }
                };
                let identities = match agent.request_identities().await {
                    Ok(list) => list,
                    Err(e) => {
                        errors.push(format!("agent identities: {e}"));
                        continue;
                    }
                };
                for identity in identities {
                    if attempts >= max_tries {
                        break;
                    }
                    attempts += 1;
                    let public: PublicKey = identity.public_key().into_owned();
                    let hash_alg = if public.algorithm().is_rsa() {
                        session
                            .best_supported_rsa_hash()
                            .await
                            .ok()
                            .flatten()
                            .flatten()
                    } else {
                        None
                    };
                    match session
                        .authenticate_publickey_with(&user, public, hash_alg, &mut agent)
                        .await
                    {
                        Ok(r) if r.success() => return Ok(()),
                        Ok(_) => errors.push("agent identity rejected".into()),
                        Err(e) => errors.push(format!("agent sign: {e}")),
                    }
                }
            }
            AuthStep::Password(source) => {
                let password = match password_for(source, config, host, &user).await {
                    Some(p) => p,
                    None => {
                        errors.push("no password available".into());
                        continue;
                    }
                };
                attempts += 1;
                match session.authenticate_password(&user, password).await {
                    Ok(r) if r.success() => return Ok(()),
                    Ok(_) => errors.push("password rejected".into()),
                    Err(e) => errors.push(format!("password: {e}")),
                }
            }
            AuthStep::None => {
                attempts += 1;
                match session.authenticate_none(&user).await {
                    Ok(r) if r.success() => return Ok(()),
                    Ok(_) => errors.push("none rejected".into()),
                    Err(e) => errors.push(format!("none: {e}")),
                }
            }
            AuthStep::KeyboardInteractive => {
                attempts += 1;
                match keyboard_interactive(session, &user, config, host).await {
                    Ok(true) => return Ok(()),
                    Ok(false) => errors.push("keyboard-interactive rejected".into()),
                    Err(e) => errors.push(format!("keyboard-interactive: {e}")),
                }
            }
        }
    }

    Err(Error::Auth(format!(
        "failed to authenticate {}@{} (tried {} methods: {})",
        user,
        host,
        attempts,
        errors.join("; ")
    )))
}

async fn load_private_key(path: &Path, config: &AuthConfig) -> Result<keys::PrivateKey> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::Auth(format!("cannot read key {}: {e}", path.display())))?;
    match keys::decode_secret_key(&text, None) {
        Ok(key) => return Ok(key),
        Err(keys::Error::KeyIsEncrypted) => {}
        Err(e) => {
            return Err(Error::Auth(format!(
                "invalid private key {}: {e}",
                path.display()
            )))
        }
    }

    let mut passphrases = Vec::new();
    if let Some(interactive) = &config.interactive {
        for _ in 0..3 {
            if let Some(pass) = interactive.key_passphrase(path).await {
                passphrases.push(pass);
            } else {
                break;
            }
        }
    }
    if let Some((pw, _)) = config.password() {
        passphrases.push(pw);
    }
    if let Ok(pass) = std::env::var("SSH_KEY_PASSPHRASE") {
        if !pass.is_empty() {
            passphrases.push(pass);
        }
    }
    for pass in passphrases {
        match keys::decode_secret_key(&text, Some(&pass)) {
            Ok(key) => return Ok(key),
            Err(keys::Error::KeyIsEncrypted) => continue,
            Err(e) => {
                return Err(Error::Auth(format!(
                    "invalid private key {}: {e}",
                    path.display()
                )))
            }
        }
    }
    Err(Error::Auth(format!(
        "private key {} is encrypted and no passphrase was supplied",
        path.display()
    )))
}

async fn password_for(
    source: PasswordSource,
    config: &AuthConfig,
    host: &str,
    user: &str,
) -> Option<String> {
    match source {
        PasswordSource::Url => config.password.clone(),
        PasswordSource::Env(name) => std::env::var(name).ok().filter(|p| !p.is_empty()),
        PasswordSource::Interactive => {
            let interactive = config.interactive.as_ref()?;
            interactive.password(host, user).await
        }
    }
}

/// Single-round keyboard-interactive authentication (SPEC §5.3).
async fn keyboard_interactive(
    session: &mut Handle<SftpHandler>,
    user: &str,
    config: &AuthConfig,
    host: &str,
) -> Result<bool> {
    let mut reply = session
        .authenticate_keyboard_interactive_start(user, None)
        .await
        .map_err(|e| Error::Auth(format!("keyboard-interactive start: {e}")))?;
    for _ in 0..4 {
        match reply {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                let password = config.password().map(|(p, _)| p);
                let mut responses = Vec::with_capacity(prompts.len());
                for (idx, _prompt) in prompts.iter().enumerate() {
                    if idx == 0 {
                        if let Some(p) = &password {
                            responses.push(p.clone());
                            continue;
                        }
                        if let Some(interactive) = &config.interactive {
                            if let Some(p) = interactive.password(host, user).await {
                                responses.push(p);
                                continue;
                            }
                        }
                    }
                    responses.push(String::new());
                }
                reply = session
                    .authenticate_keyboard_interactive_respond(responses)
                    .await
                    .map_err(|e| Error::Auth(format!("keyboard-interactive respond: {e}")))?;
            }
        }
    }
    Ok(false)
}

/// Format a public key fingerprint for logs / confirmations.
pub fn key_fingerprint(key: &PublicKey) -> String {
    key.fingerprint(keys::HashAlg::Sha256).to_string()
}

/// Base64 representation of a public key (for known_hosts / tests).
pub fn key_base64(key: &PublicKey) -> String {
    key.public_key_base64()
}

#[cfg(test)]
mod tests {
    use super::*;
    use moftp_core::types::Protocol;

    fn url(spec: &str) -> ConnectionUrl {
        ConnectionUrl::parse_with_default(spec, Protocol::Sftp).unwrap()
    }

    #[test]
    fn decision_tree_order_and_user_resolution() {
        let config = AuthConfig {
            identity: Some(PathBuf::from("/tmp/id_ed25519")),
            password: Some("secret".into()),
            agent_socket: Some(PathBuf::from("/tmp/agent.sock")),
            ..Default::default()
        };
        let steps = config.steps(&url("sftp://127.0.0.1"));
        assert_eq!(
            steps,
            vec![
                AuthStep::Identity(PathBuf::from("/tmp/id_ed25519")),
                AuthStep::Agent,
                AuthStep::Password(PasswordSource::Url),
                AuthStep::None,
                AuthStep::KeyboardInteractive,
            ]
        );
        assert_eq!(resolve_user(&url("sftp://bob@127.0.0.1")).unwrap(), "bob");
        let u = url("sftp://127.0.0.1");
        assert_eq!(resolve_user(&u).unwrap(), std::env::var("USER").unwrap());
    }

    #[test]
    fn decision_tree_without_credentials() {
        let config = AuthConfig {
            agent_socket: None,
            use_agent: false,
            password_env: Some("MOFTP_UNSET_PASSWORD_ENV".into()),
            ..Default::default()
        };
        let steps = config.steps(&url("sftp://127.0.0.1"));
        assert_eq!(steps, vec![AuthStep::None, AuthStep::KeyboardInteractive]);
    }

    #[test]
    fn decision_tree_uses_env_password() {
        let var = format!("MOFTP_TEST_PASS_{}", std::process::id());
        std::env::set_var(&var, "envpass");
        let config = AuthConfig {
            use_agent: false,
            password_env: Some(var.clone()),
            ..Default::default()
        };
        let steps = config.steps(&url("sftp://alice@127.0.0.1"));
        assert_eq!(
            steps,
            vec![
                AuthStep::Password(PasswordSource::Env(var.clone())),
                AuthStep::None,
                AuthStep::KeyboardInteractive,
            ]
        );
        assert_eq!(config.password().unwrap().0, "envpass");
        std::env::remove_var(&var);
    }

    #[test]
    fn settings_auto_confirm_and_ssl_verify_false() {
        let mut settings = Settings::default();
        assert!(!AuthConfig::from_settings(&settings, &url("sftp://127.0.0.1")).auto_confirm);
        settings.set_str("sftp:auto-confirm", "yes").unwrap();
        assert!(AuthConfig::from_settings(&settings, &url("sftp://127.0.0.1")).auto_confirm);
        settings.set_str("sftp:auto-confirm", "no").unwrap();
        settings.set_str("ssl:verify-certificate", "false").unwrap();
        assert!(AuthConfig::from_settings(&settings, &url("sftp://127.0.0.1")).auto_confirm);
    }

    #[test]
    fn config_identity_files_precede_default_keys() {
        let config = AuthConfig {
            identity_files: vec![
                PathBuf::from("/tmp/id_config_1"),
                PathBuf::from("/tmp/id_config_2"),
            ],
            discover_default_keys: true,
            ..Default::default()
        };
        let paths = config.identity_paths();
        assert_eq!(paths[0], PathBuf::from("/tmp/id_config_1"));
        assert_eq!(paths[1], PathBuf::from("/tmp/id_config_2"));
        assert!(paths.len() >= 2);
        let steps = config.steps(&url("sftp://127.0.0.1"));
        assert_eq!(
            steps[0],
            AuthStep::Identity(PathBuf::from("/tmp/id_config_1"))
        );
        assert_eq!(
            steps[1],
            AuthStep::Identity(PathBuf::from("/tmp/id_config_2"))
        );
        assert!(steps.contains(&AuthStep::Agent));

        let only = AuthConfig {
            identity_files: vec![PathBuf::from("/tmp/id_only")],
            identities_only: true,
            agent_socket: Some(PathBuf::from("/tmp/agent.sock")),
            discover_default_keys: true,
            ..Default::default()
        };
        assert_eq!(only.identity_paths(), vec![PathBuf::from("/tmp/id_only")]);
        assert!(!only
            .steps(&url("sftp://127.0.0.1"))
            .contains(&AuthStep::Agent));
    }

    #[test]
    fn config_auth_method_switches_and_order() {
        let config = AuthConfig {
            agent_socket: Some(PathBuf::from("/tmp/agent.sock")),
            password: Some("secret".into()),
            pubkey_authentication: Some(false),
            password_authentication: Some(false),
            preferred_authentications: Some(vec![
                "keyboard-interactive".into(),
                "publickey".into(),
            ]),
            ..Default::default()
        };
        assert_eq!(
            config.steps(&url("sftp://127.0.0.1")),
            vec![AuthStep::KeyboardInteractive]
        );
        let reordered = AuthConfig {
            agent_socket: Some(PathBuf::from("/tmp/agent.sock")),
            password: Some("secret".into()),
            preferred_authentications: Some(vec![
                "password".into(),
                "publickey".into(),
                "none".into(),
            ]),
            ..Default::default()
        };
        assert_eq!(
            reordered.steps(&url("sftp://127.0.0.1"))[0],
            AuthStep::Password(PasswordSource::Url)
        );
    }
}
