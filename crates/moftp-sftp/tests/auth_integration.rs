//! Authentication integration tests against a self-contained in-process
//! `russh` SFTP server (no external services).
//! Covers SPEC.md §5.3 decision tree branches: none, password (URL / env /
//! interactive), keyboard-interactive, publickey file (incl. encrypted key
//! passphrase), and SSH agent.

use std::borrow::Cow;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

mod support;

use async_trait::async_trait;
use bytes::Bytes;
use moftp_core::error::Error;
use moftp_core::fs::RemoteFs;
use moftp_core::settings::Settings;
use moftp_core::types::{ConnectionUrl, Protocol};
use moftp_sftp::auth::{AuthConfig, InteractiveAuth};
use moftp_sftp::SftpBackend;
use russh::keys::agent::client::AgentClient;
use russh::keys::{self, PrivateKey, PublicKey};
use russh::server::{Auth, Msg, Response, Server as _};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{File, Name, Packet, StatusCode, Version};

const HOST_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----\n\
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
QyNTUxOQAAACDXTlPCyyHrj5skY+8Umyko9Jt9rHDxx4WSwMBF539I/gAAAKBffWyVX31s\n\
lQAAAAtzc2gtZWQyNTUxOQAAACDXTlPCyyHrj5skY+8Umyko9Jt9rHDxx4WSwMBF539I/g\n\
AAAECQa0DPVXbfrjKzmK6siNyYsDqe20ZojlENzoRnlE03RtdOU8LLIeuPmyRj7xSbKSj0\n\
m32scPHHhZLAwEXnf0j+AAAAFnVidW50dUB1YnVudHUtQTUyMEktQUMBAgMEBQYH\n\
-----END OPENSSH PRIVATE KEY-----\n";

const CLIENT_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----\n\
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
QyNTUxOQAAACB99iD3W6V/MIlBC9Cm/8flshlNrmp+syDTbtS5Zrzn2AAAAKA0XtQnNF7U\n\
JwAAAAtzc2gtZWQyNTUxOQAAACB99iD3W6V/MIlBC9Cm/8flshlNrmp+syDTbtS5Zrzn2A\n\
AAAEAsDvv09ozrUnOIeH9YMMSX+dY28dPMWhNPqXYxZUKwNH32IPdbpX8wiUEL0Kb/x+Wy\n\
GU2uan6zINNu1LlmvOfYAAAAFnVidW50dUB1YnVudHUtQTUyMEktQUMBAgMEBQYH\n\
-----END OPENSSH PRIVATE KEY-----\n";

#[derive(Clone)]
enum AuthMode {
    None,
    Password(String),
    KeyboardInteractive(String),
    PublicKey(PublicKey),
}

#[derive(Clone)]
struct TestServer {
    mode: AuthMode,
}

impl russh::server::Server for TestServer {
    type Handler = TestHandler;

    fn new_client(&mut self, _peer: Option<SocketAddr>) -> Self::Handler {
        TestHandler {
            mode: self.mode.clone(),
            buf: Vec::new(),
        }
    }
}

struct TestHandler {
    mode: AuthMode,
    buf: Vec<u8>,
}

impl russh::server::Handler for TestHandler {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        Ok(if matches!(self.mode, AuthMode::None) {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn auth_password(&mut self, _user: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(match &self.mode {
            AuthMode::Password(expected) if password == expected => Auth::Accept,
            _ => Auth::reject(),
        })
    }

    async fn auth_publickey(
        &mut self,
        _user: &str,
        key: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        Ok(match &self.mode {
            AuthMode::PublicKey(expected) if key.public_key.key_data() == expected.key_data() => {
                Auth::Accept
            }
            _ => Auth::reject(),
        })
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _user: &str,
        _submethods: &str,
        mut response: Option<Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        let AuthMode::KeyboardInteractive(expected) = &self.mode else {
            return Ok(Auth::reject());
        };
        let Some(response) = response.as_mut() else {
            return Ok(Auth::Partial {
                name: "moftp-test".into(),
                instructions: "".into(),
                prompts: Cow::Borrowed(&[(Cow::Borrowed("Password: "), false)]),
            });
        };
        let answer = response
            .next()
            .map(|b| String::from_utf8_lossy(&b).into_owned());
        Ok(if answer.as_deref() == Some(expected.as_str()) {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        if name == "sftp" {
            let _ = session.channel_success(channel);
        } else {
            let _ = session.channel_failure(channel);
        }
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        self.buf.extend_from_slice(data);
        while self.buf.len() >= 4 {
            let len =
                u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
            if self.buf.len() < 4 + len {
                break;
            }
            let frame: Vec<u8> = self.buf.drain(..4 + len).collect();
            let mut bytes = Bytes::copy_from_slice(&frame[4..]);
            if let Ok(packet) = Packet::try_from(&mut bytes) {
                let reply: Packet = match packet {
                    Packet::Init(_) => Version::new().into(),
                    Packet::RealPath(r) => Name {
                        id: r.id,
                        files: vec![File::dummy("/".to_string())],
                    }
                    .into(),
                    Packet::Close(c) => Packet::error(c.id, StatusCode::Ok),
                    other => Packet::error(other.get_request_id(), StatusCode::OpUnsupported),
                };
                let reply_bytes = Bytes::try_from(reply).expect("encode SFTP reply");
                let _ = session.data(channel, reply_bytes);
            }
        }
        Ok(())
    }
}

struct TestServerHandle {
    port: u16,
    task: tokio::task::JoinHandle<()>,
}

impl TestServerHandle {
    fn start(mode: AuthMode) -> Self {
        let cfg = russh::server::Config {
            auth_rejection_time: Duration::ZERO,
            auth_rejection_time_initial: Some(Duration::ZERO),
            keys: vec![keys::decode_secret_key(HOST_KEY, None).unwrap()],
            ..Default::default()
        };
        let cfg = Arc::new(cfg);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let mut server = TestServer { mode };
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let cfg = cfg.clone();
                let handler = server.new_client(stream.peer_addr().ok());
                tokio::spawn(async move {
                    let _ = russh::server::run_stream(cfg, stream, handler).await;
                });
            }
        });
        Self { port, task }
    }

    fn url(&self, user: &str, password: Option<&str>) -> ConnectionUrl {
        let mut spec = format!("sftp://{user}");
        if let Some(p) = password {
            spec.push(':');
            spec.push_str(p);
        }
        spec.push_str(&format!("@127.0.0.1:{}", self.port));
        ConnectionUrl::parse_with_default(&spec, Protocol::Sftp).unwrap()
    }

    fn auth(&self) -> AuthConfig {
        AuthConfig {
            password_env: Some("MOFTP_UNUSED_PASSWORD_ENV".into()),
            auto_confirm: true,
            discover_default_keys: false,
            agent_socket: None,
            use_agent: false,
            max_auth_tries: 6,
            ..Default::default()
        }
    }
}

impl Drop for TestServerHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct ScriptedAuth {
    password: Option<String>,
    passphrase: Option<String>,
}

#[async_trait]
impl InteractiveAuth for ScriptedAuth {
    async fn password(&self, _host: &str, _user: &str) -> Option<String> {
        self.password.clone()
    }

    async fn key_passphrase(&self, _path: &std::path::Path) -> Option<String> {
        self.passphrase.clone()
    }
}

async fn connect_with(
    _server: &TestServerHandle,
    url: ConnectionUrl,
    mut auth: AuthConfig,
) -> moftp_core::error::Result<SftpBackend> {
    auth.auto_confirm = true;
    auth.discover_default_keys = false;
    if auth.password.is_none() {
        auth.password = url.password.clone();
    }
    if auth.agent_socket.is_none() {
        auth.use_agent = false;
    }
    SftpBackend::connect_with_auth(url, Settings::default(), auth).await
}

#[tokio::test]
async fn none_authentication() {
    let server = TestServerHandle::start(AuthMode::None);
    let fs = connect_with(&server, server.url("alice", None), server.auth())
        .await
        .expect("none auth");
    assert_eq!(fs.pwd().await.unwrap(), "/");
    assert!(fs.caps().tls);
    assert!(!fs.caps().raw_command);
}

#[tokio::test]
async fn password_auth_from_url_env_and_interactive() {
    let server = TestServerHandle::start(AuthMode::Password("s3cr3t".into()));

    // URL password.
    let fs = connect_with(&server, server.url("alice", Some("s3cr3t")), server.auth())
        .await
        .expect("password from URL");
    assert_eq!(fs.pwd().await.unwrap(), "/");

    // LFTP_PASSWORD env var (--env-password equivalent).
    std::env::set_var("LFTP_PASSWORD", "s3cr3t");
    let mut auth = server.auth();
    auth.password_env = Some("LFTP_PASSWORD".into());
    let fs = connect_with(&server, server.url("alice", None), auth)
        .await
        .expect("password from LFTP_PASSWORD");
    assert_eq!(fs.pwd().await.unwrap(), "/");
    std::env::remove_var("LFTP_PASSWORD");

    // Interactive password callback.
    let mut auth = server.auth();
    auth.interactive = Some(Arc::new(ScriptedAuth {
        password: Some("s3cr3t".into()),
        passphrase: None,
    }));
    let fs = connect_with(&server, server.url("alice", None), auth)
        .await
        .expect("password from interactive callback");
    assert_eq!(fs.pwd().await.unwrap(), "/");

    // Wrong password -> Error::Auth, fatal.
    let err = connect_with(&server, server.url("alice", Some("wrong")), server.auth())
        .await
        .expect_err("wrong password rejected");
    assert!(matches!(err, Error::Auth(_)), "{err}");
    assert!(!err.is_retryable());
}

#[tokio::test]
async fn keyboard_interactive_authentication() {
    let server = TestServerHandle::start(AuthMode::KeyboardInteractive("otp123".into()));
    let mut auth = server.auth();
    auth.interactive = Some(Arc::new(ScriptedAuth {
        password: Some("otp123".into()),
        passphrase: None,
    }));
    let fs = connect_with(&server, server.url("alice", None), auth)
        .await
        .expect("keyboard-interactive");
    assert_eq!(fs.pwd().await.unwrap(), "/");
}

#[tokio::test]
async fn identity_file_and_encrypted_key_passphrase() {
    let client_key: PrivateKey = keys::decode_secret_key(CLIENT_KEY, None).unwrap();
    let server = TestServerHandle::start(AuthMode::PublicKey(client_key.public_key().clone()));

    let dir = support::unique_dir("auth");
    let plain = dir.join("id_ed25519");
    std::fs::write(&plain, CLIENT_KEY).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let mut auth = server.auth();
    auth.identity = Some(plain.clone());
    let fs = connect_with(&server, server.url("alice", None), auth)
        .await
        .expect("publickey from identity file");
    assert_eq!(fs.pwd().await.unwrap(), "/");

    // Encrypted OpenSSH private key with interactive passphrase callback.
    let enc = dir.join("id_enc");
    let status = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "keypass"])
        .arg("-f")
        .arg(&enc)
        .status()
        .unwrap();
    assert!(status.success());
    let enc_key = keys::load_secret_key(&enc, Some("keypass")).unwrap();
    let enc_server = TestServerHandle::start(AuthMode::PublicKey(enc_key.public_key().clone()));
    let mut auth = enc_server.auth();
    auth.identity = Some(enc.clone());
    auth.interactive = Some(Arc::new(ScriptedAuth {
        password: None,
        passphrase: Some("keypass".into()),
    }));
    let fs = connect_with(&enc_server, enc_server.url("alice", None), auth)
        .await
        .expect("encrypted key with passphrase");
    assert_eq!(fs.pwd().await.unwrap(), "/");

    // Wrong passphrase -> Error::Auth.
    let mut auth = enc_server.auth();
    auth.identity = Some(enc.clone());
    auth.interactive = Some(Arc::new(ScriptedAuth {
        password: None,
        passphrase: Some("wrong".into()),
    }));
    assert!(
        connect_with(&enc_server, enc_server.url("alice", None), auth)
            .await
            .is_err()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[derive(Clone)]
struct TestAgent;

impl russh::keys::agent::server::Agent for TestAgent {
    fn confirm(
        self,
        _key: Arc<PrivateKey>,
    ) -> Box<dyn std::future::Future<Output = (Self, bool)> + Send + Unpin> {
        Box::new(std::future::ready((self, true)))
    }
}

#[tokio::test]
async fn ssh_agent_authentication() {
    let client_key: PrivateKey = keys::decode_secret_key(CLIENT_KEY, None).unwrap();
    let server = TestServerHandle::start(AuthMode::PublicKey(client_key.public_key().clone()));

    let dir = support::unique_dir("agent");
    let sock_path = dir.join("agent.sock");
    let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
    let stream = Box::pin(futures_util::stream::unfold(listener, |l| async move {
        let item = l.accept().await.map(|(s, _)| s);
        Some((item, l))
    }));
    let agent_task = tokio::spawn(async move {
        let _ = russh::keys::agent::server::serve(stream, TestAgent).await;
    });

    // Add the client key to the agent.
    let mut agent = AgentClient::connect_uds(&sock_path).await.unwrap();
    agent.add_identity(&client_key, &[]).await.unwrap();
    drop(agent);

    let mut auth = server.auth();
    auth.agent_socket = Some(sock_path.clone());
    let fs = connect_with(&server, server.url("alice", None), auth)
        .await
        .expect("SSH agent publickey");
    assert_eq!(fs.pwd().await.unwrap(), "/");

    agent_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn no_credentials_fails_with_auth_error() {
    let server = TestServerHandle::start(AuthMode::Password("secret".into()));
    let auth = server.auth();
    let err = connect_with(&server, server.url("alice", None), auth)
        .await
        .expect_err("all methods must fail");
    assert!(matches!(err, Error::Auth(_)), "{err}");
    assert!(err.to_string().contains("failed to authenticate"));
    assert!(!err.is_retryable());
}

#[tokio::test]
async fn url_without_user_uses_env_user() {
    let server = TestServerHandle::start(AuthMode::None);
    let url = ConnectionUrl::parse_with_default(
        &format!("sftp://127.0.0.1:{}", server.port),
        Protocol::Sftp,
    )
    .unwrap();
    let fs = connect_with(&server, url.clone(), server.auth())
        .await
        .expect("user resolved from $USER");
    assert_eq!(fs.url().user.as_deref(), None);
    assert_eq!(fs.pwd().await.unwrap(), "/");
    let _ = moftp_sftp::auth::resolve_user(&url).unwrap();
}

#[tokio::test]
async fn auth_config_defaults_use_settings() {
    let mut settings = Settings::default();
    let url = ConnectionUrl::parse_with_default("sftp://127.0.0.1", Protocol::Sftp).unwrap();
    assert!(!AuthConfig::from_settings(&settings, &url).auto_confirm);
    settings.set_str("sftp:auto-confirm", "yes").unwrap();
    assert!(AuthConfig::from_settings(&settings, &url).auto_confirm);
    let _ = PathBuf::from("/tmp");
}
