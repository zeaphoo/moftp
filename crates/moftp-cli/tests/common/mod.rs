//! Shared fixtures for CLI integration tests (LocalFs `file://` + `-c` scripts).

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

pub struct Fixture {
    pub root: TempDir,
    pub home: PathBuf,
    pub xdg_config: PathBuf,
    pub xdg_data: PathBuf,
    pub system_rc: PathBuf,
}

impl Fixture {
    pub fn new() -> Self {
        let root = TempDir::new().unwrap();
        let home = root.path().join("home");
        let xdg_config = root.path().join("config");
        let xdg_data = root.path().join("data");
        let system_rc = root.path().join("system-rc.conf");
        for dir in [&home, &xdg_config, &xdg_data] {
            std::fs::create_dir_all(dir).unwrap();
        }
        Self {
            root,
            home,
            xdg_config,
            xdg_data,
            system_rc,
        }
    }

    pub fn dir(&self, name: &str) -> PathBuf {
        let p = self.root.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    pub fn run(&self, script: &str) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_moftp"));
        cmd.arg("--norc")
            .arg("-c")
            .arg(script)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_DATA_HOME", &self.xdg_data)
            .env("MOFTP_SYSTEM_RC", &self.system_rc)
            .env_remove("LFTP_PASSWORD")
            .env_remove("MOFTP_PASSWORD")
            .output()
            .expect("failed to spawn moftp")
    }

    pub fn spawn(&self, script: &str) -> std::process::Child {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_moftp"));
        cmd.arg("--norc")
            .arg("-c")
            .arg(script)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_DATA_HOME", &self.xdg_data)
            .env("MOFTP_SYSTEM_RC", &self.system_rc)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("failed to spawn moftp")
    }

    pub fn open(&self, path: &Path) -> String {
        format!("open file://{}; ", path.display())
    }
}

pub fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

pub fn code(out: &Output) -> i32 {
    out.status.code().unwrap_or(-1)
}

pub fn assert_ok(out: &Output) {
    assert_eq!(
        code(out),
        0,
        "stdout={}\nstderr={}",
        stdout(out),
        stderr(out)
    );
}

pub fn deterministic_data(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i * 31 + (i >> 8) * 17) & 0xff) as u8)
        .collect()
}

/// Send a Unix signal to `pid` using `/bin/kill` (no extra crate needed).
#[cfg(unix)]
pub fn send_signal(pid: u32, sig: &str) {
    let status = Command::new("kill")
        .arg(format!("-{sig}"))
        .arg(pid.to_string())
        .status()
        .expect("failed to invoke kill");
    assert!(status.success(), "kill -{sig} {pid} failed");
}

pub fn has_temp_files(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with(".moftp-tmp-")
                || name.starts_with(".moftp-part-")
                || name.ends_with(".lftp-pget-status")
                || name.ends_with(".lftp-pget-status.tmp")
            {
                out.push(name);
            }
        }
    }
    out
}
