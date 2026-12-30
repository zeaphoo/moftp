//! Shared helpers for real-server integration tests (T12.1–T12.4).

#![allow(dead_code)]

use std::collections::HashMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn matrix_root() -> PathBuf {
    std::env::var("MOFTP_TEST_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/tmp/moftp"))
}

pub fn matrix_env() -> HashMap<String, String> {
    let file = matrix_root().join("state/env");
    let mut out = HashMap::new();
    let Ok(text) = std::fs::read_to_string(file) else {
        return out;
    };
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            out.insert(k.to_string(), v.to_string());
        }
    }
    out
}

pub fn env_var(env: &HashMap<String, String>, key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .or_else(|| env.get(key).cloned())
        .filter(|v| !v.is_empty())
}

pub fn port_of(env: &HashMap<String, String>, id: &str) -> Option<u16> {
    env_var(env, &format!("MOFTP_PORT_{id}")).and_then(|v| v.parse::<u16>().ok())
}

pub fn port_open(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(400),
    )
    .is_ok()
}

pub fn require_servers() -> bool {
    if std::env::var("MOFTP_TEST_SERVERS").as_deref() != Ok("1") {
        eprintln!("SKIP: set MOFTP_TEST_SERVERS=1 after tests/server_matrix.sh start");
        return false;
    }
    true
}

pub fn moftp_bin() -> PathBuf {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_moftp") {
        let path = PathBuf::from(p);
        if path.exists() {
            return path;
        }
    }
    repo_root().join("target/debug/moftp")
}

#[derive(Debug, Clone)]
pub struct CmdOut {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CmdOut {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
    pub fn combined(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }
}

fn base_command(env: &HashMap<String, String>) -> Command {
    let mut cmd = Command::new(moftp_bin());
    cmd.arg("--norc")
        .env(
            "HOME",
            env_var(env, "MOFTP_TEST_HOME").unwrap_or_else(|| "/tmp/moftp/home".into()),
        )
        .env("XDG_CONFIG_HOME", matrix_root().join("home/.config"))
        .env("XDG_DATA_HOME", matrix_root().join("home/.local/share"))
        .env("MOFTP_SYSTEM_RC", matrix_root().join("nonexistent-rc.conf"))
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("LFTP_PASSWORD")
        .env_remove("MOFTP_PASSWORD")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

pub fn run_moftp(env: &HashMap<String, String>, script: &str, extra: &[&str]) -> CmdOut {
    let mut cmd = base_command(env);
    for arg in extra {
        cmd.arg(arg);
    }
    cmd.arg("-c").arg(script);
    let out = cmd.output().expect("spawn moftp");
    CmdOut {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

pub fn run_moftp_file(env: &HashMap<String, String>, script_path: &Path) -> CmdOut {
    let mut cmd = base_command(env);
    cmd.arg("-f").arg(script_path);
    let out = cmd.output().expect("spawn moftp -f");
    CmdOut {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

pub fn sha256_file(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Canonical tree manifest matching `tests/fixtures/make_tree.py --manifest`.
pub fn canonical_manifest(root: &Path) -> String {
    let mut lines = Vec::new();
    fn walk(root: &Path, dir: &Path, lines: &mut Vec<String>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
            .flatten()
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let rel = entry
                .path()
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let meta = std::fs::symlink_metadata(entry.path()).unwrap();
            #[cfg(unix)]
            let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o7777;
            #[cfg(not(unix))]
            let mode = if meta.is_dir() { 0o755 } else { 0o644 };
            let ft = meta.file_type();
            let line = if ft.is_symlink() {
                let target = std::fs::read_link(entry.path()).unwrap();
                format!("L {mode:04o} 0 ->{} {rel}", target.display())
            } else if ft.is_dir() {
                format!("D {mode:04o} 0 - {rel}")
            } else {
                let digest = sha256_file(&entry.path());
                format!("F {mode:04o} {} {digest} {rel}", meta.len())
            };
            lines.push(line);
            if ft.is_dir() {
                walk(root, &entry.path(), lines);
            }
        }
    }
    walk(root, root, &mut lines);
    lines.sort();
    if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    }
}

pub fn assert_no_temp_files(dir: &Path) {
    let leftovers: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| {
            n.starts_with(".moftp-tmp-")
                || n.starts_with(".moftp-part-")
                || n.ends_with(".lftp-pget-status")
                || n.ends_with(".lftp-pget-status.tmp")
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp files left in {}: {leftovers:?}",
        dir.display()
    );
}

/// Copy the §2 fixture tree into a fresh per-scenario server directory.
/// Returns `(server_host_dir, remote_url_path)`.
pub fn prepare_remote(_env: &HashMap<String, String>, id: &str, tag: &str) -> (PathBuf, String) {
    let base = matrix_root().join(format!("{}_root", id.to_lowercase()));
    let name = format!(
        "e2e_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    );
    let dir = base.join(&name);
    let fixture = matrix_root().join("tree");
    assert!(
        fixture.is_dir(),
        "fixture tree missing: {}",
        fixture.display()
    );
    std::fs::create_dir_all(&dir).unwrap();
    let status = Command::new("cp")
        .arg("-a")
        .arg(format!("{}/.", fixture.display()))
        .arg(&dir)
        .status()
        .expect("cp fixture tree");
    assert!(status.success(), "cp fixture tree failed");
    let url_path = if id == "S6" {
        dir.to_string_lossy().into_owned()
    } else {
        format!("/{name}")
    };
    (dir, url_path)
}

fn scp_url(env: &HashMap<String, String>, id: &str, path: &str) -> String {
    let base = env_var(env, &format!("MOFTP_TEST_{id}_URL"))
        .unwrap_or_else(|| panic!("missing MOFTP_TEST_{id}_URL"));
    format!("{base}{path}")
}

pub fn ftp_url(env: &HashMap<String, String>, path: &str) -> String {
    scp_url(env, "S1", path)
}

pub fn sftp_url(env: &HashMap<String, String>, path: &str) -> String {
    scp_url(env, "S6", path)
}

/// Dedicated fault-injection proxy for E2/E3 (killed on Drop).
pub struct FaultProxy {
    pub port: u16,
    pub log: PathBuf,
    child: Child,
}

impl FaultProxy {
    pub fn start(env: &HashMap<String, String>, name: &str, extra: &[&str]) -> Self {
        let port = free_port();
        let log = matrix_root().join(format!("out/e2e_proxy_{name}_{}.log", std::process::id()));
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(&log);
        let upstream = port_of(env, "S1").expect("S1 port");
        let mut cmd = Command::new("python3");
        // Resolve script from the repository root to work regardless of cwd.
        cmd.arg(repo_root().join("tests/servers/fault_proxy.py"));
        cmd.arg("--listen")
            .arg(port.to_string())
            .arg("--upstream")
            .arg(upstream.to_string())
            .arg("--log")
            .arg(&log);
        for a in extra {
            cmd.arg(a);
        }
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        let child = cmd.spawn().expect("spawn fault_proxy");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !port_open(port) {
            assert!(
                Instant::now() < deadline,
                "fault proxy did not listen on {port}"
            );
            std::thread::sleep(Duration::from_millis(30));
        }
        Self { port, log, child }
    }

    pub fn proxy_url(&self, env: &HashMap<String, String>, path: &str) -> String {
        let user = env_var(env, "MOFTP_TEST_USER").unwrap_or_else(|| "testuser".into());
        let pass = env_var(env, "MOFTP_TEST_PASS").unwrap_or_else(|| "testpass".into());
        format!("ftp://{user}:{pass}@127.0.0.1:{}{path}", self.port)
    }
}

impl Drop for FaultProxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    l.local_addr().unwrap().port()
}
