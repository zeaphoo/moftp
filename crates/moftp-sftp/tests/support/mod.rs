//! Self-contained isolated `sshd` fixture (TEST_FIXTURES.md §1.1).
//! Uses the current user, a generated ed25519 host key and authorized public key,
//! a high port, `StrictModes no`, `UsePAM no`, and `sftp-server -d <fixture root>`.

#![allow(dead_code)]

use std::fs;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use moftp_sftp::auth::AuthConfig;

pub struct SshdFixture {
    pub root: PathBuf,
    pub dir: PathBuf,
    pub port: u16,
    pub host_key_pub: PathBuf,
    pub client_key: PathBuf,
    pub known_hosts: PathBuf,
    pub user: String,
    child: Option<Child>,
}

static SEQ: AtomicU64 = AtomicU64::new(0);

pub fn unique_dir(tag: &str) -> PathBuf {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let dir = std::env::temp_dir().join(format!(
        "moftp-sftp-{tag}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    fs::create_dir(&dir).expect("create unique test directory");
    dir
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().unwrap().port()
}

fn run(cmd: &mut Command) -> String {
    let output = cmd.output().expect("spawn ssh-keygen");
    assert!(
        output.status.success(),
        "command failed: {cmd:?}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

impl SshdFixture {
    pub fn start(root: PathBuf) -> Self {
        let sshd = Path::new("/usr/sbin/sshd");
        let sftp_server = Path::new("/usr/lib/openssh/sftp-server");
        assert!(sshd.exists(), "/usr/sbin/sshd is required for SFTP tests");
        assert!(
            sftp_server.exists(),
            "/usr/lib/openssh/sftp-server is required for SFTP tests"
        );
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .expect("USER or LOGNAME must be set");

        let dir = unique_dir("sshd");
        let etc = dir.join("etc");
        let run_dir = dir.join("run");
        fs::create_dir_all(&etc).unwrap();
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(&root).unwrap();

        let host_key = etc.join("host_key");
        let host_key_pub = etc.join("host_key.pub");
        let client_key = etc.join("client_key");
        let client_key_pub = etc.join("client_key.pub");
        let authorized_keys = etc.join("authorized_keys");
        let port = free_port();

        run(Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", ""])
            .arg("-f")
            .arg(&host_key));
        run(Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", ""])
            .arg("-f")
            .arg(&client_key));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&host_key, fs::Permissions::from_mode(0o600)).unwrap();
            fs::set_permissions(&client_key, fs::Permissions::from_mode(0o600)).unwrap();
        }
        fs::copy(&client_key_pub, &authorized_keys).unwrap();

        // Build known_hosts from the generated host public key.
        let pub_line = fs::read_to_string(&host_key_pub).unwrap();
        let mut parts = pub_line.split_whitespace();
        let key_type = parts.next().expect("host key type");
        let key_b64 = parts.next().expect("host key blob");
        let known_hosts = etc.join("known_hosts");
        fs::write(
            &known_hosts,
            format!("[127.0.0.1]:{port} {key_type} {key_b64}\n"),
        )
        .unwrap();

        let config = etc.join("sshd_config");
        fs::write(
            &config,
            format!(
                "Port {port}\n\
                 ListenAddress 127.0.0.1\n\
                 HostKey {}\n\
                 PidFile {}\n\
                 UsePAM no\n\
                 PasswordAuthentication no\n\
                 PubkeyAuthentication yes\n\
                 KbdInteractiveAuthentication no\n\
                 PermitRootLogin no\n\
                 Subsystem sftp {} -d {}\n\
                 AuthorizedKeysFile {}\n\
                 ChrootDirectory none\n\
                 StrictModes no\n\
                 AllowUsers {user}\n\
                 MaxAuthTries 6\n\
                 LogLevel VERBOSE\n",
                host_key.display(),
                run_dir.join("sshd.pid").display(),
                sftp_server.display(),
                root.display(),
                authorized_keys.display()
            ),
        )
        .unwrap();

        let log_path = dir.join("sshd.log");
        let log_file = fs::File::create(&log_path).unwrap();
        let mut child = Command::new(sshd)
            .args(["-f"])
            .arg(&config)
            .args(["-D", "-e"])
            .process_group(0)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file))
            .spawn()
            .expect("start isolated sshd");

        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if TcpListener::bind(("127.0.0.1", port)).is_err() {
                break; // port is bound -> sshd is listening
            }
            if let Some(status) = child.try_wait().unwrap() {
                let stderr = fs::read_to_string(&log_path).unwrap_or_default();
                panic!("sshd exited early ({status}): {stderr}");
            }
            assert!(
                Instant::now() < deadline,
                "sshd did not start listening on port {port}"
            );
            std::thread::sleep(Duration::from_millis(40));
        }

        Self {
            root,
            dir,
            port,
            host_key_pub,
            client_key,
            known_hosts,
            user,
            child: Some(child),
        }
    }

    pub fn auth(&self) -> AuthConfig {
        AuthConfig {
            identity: Some(self.client_key.clone()),
            known_hosts: Some(self.known_hosts.clone()),
            discover_default_keys: false,
            agent_socket: None,
            use_agent: false,
            auto_confirm: false,
            max_auth_tries: 6,
            ..Default::default()
        }
    }

    /// Read the generated host key as an `ssh_key::PublicKey`.
    pub fn host_public_key(&self) -> russh::keys::PublicKey {
        let line = fs::read_to_string(&self.host_key_pub).unwrap();
        let mut parts = line.split_whitespace();
        let _ = parts.next();
        let b64 = parts.next().unwrap();
        russh::keys::parse_public_key_base64(b64).unwrap()
    }

    /// Generate `known_hosts` containing a single (possibly wrong) key.
    pub fn write_known_hosts(&self, key: &russh::keys::PublicKey) -> PathBuf {
        use russh::keys::PublicKeyBase64;
        let path = self.dir.join("alt_known_hosts");
        let line = format!(
            "[127.0.0.1]:{} {} {}\n",
            self.port,
            key.algorithm().as_str(),
            key.public_key_base64()
        );
        fs::write(&path, line).unwrap();
        path
    }

    /// Terminate the sshd process group and any forked session children
    /// (for disconnect / retryability tests).
    pub fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let pgid = format!("-{}", child.id());
            let _ = Command::new("kill")
                .args(["-9", &pgid])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = child.kill();
            let _ = child.wait();
            // OpenSSH forks session children into their own process groups.
            let log = fs::read_to_string(self.dir.join("sshd.log")).unwrap_or_default();
            for line in log.lines() {
                if let Some(pid) = line.strip_prefix("User child is on pid ") {
                    let _ = Command::new("kill")
                        .args(["-9", pid.trim()])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn url(&self) -> moftp_core::types::ConnectionUrl {
        moftp_sftp::sftp_url(
            "127.0.0.1",
            self.port,
            Some(&self.user),
            Some(&self.root.to_string_lossy()),
        )
    }
}

impl Drop for SshdFixture {
    fn drop(&mut self) {
        self.kill();
        let _ = fs::remove_dir_all(&self.dir);
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Parse a `key_type base64` public key line into `(key_type, base64)`.
pub fn split_pub_line(path: &Path) -> (String, String) {
    let reader = BufReader::new(fs::File::open(path).unwrap());
    for line in reader.lines() {
        let line = line.unwrap();
        let mut parts = line.split_whitespace();
        if let (Some(t), Some(b)) = (parts.next(), parts.next()) {
            return (t.to_string(), b.to_string());
        }
    }
    panic!("empty public key file: {}", path.display());
}
