#![allow(dead_code)] // shared core_contract fixture has fields unused by some cases

//! Real-server `RemoteFs` contract matrix (WBS T12.2, TEST_FIXTURES.md §3 C01–C15).
//!
//! Run with `MOFTP_TEST_SERVERS=1 cargo test --test contract` after starting
//! `tests/server_matrix.sh start`.  Servers not running or missing dependencies
//! are reported as SKIP (never as a false PASS).

#[path = "../crates/moftp-core/tests/contract.rs"]
mod core_contract;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use moftp_core::fs::RemoteFs;
use moftp_core::settings::Settings;
use moftp_core::types::{ConnectionUrl, Protocol};
use moftp_ftp::FtpBackend;
use moftp_sftp::auth::AuthConfig;
use moftp_sftp::SftpBackend;

use core_contract::{run_fs_contract, setup_fixture};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn matrix_root() -> PathBuf {
    std::env::var("MOFTP_TEST_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/tmp/moftp"))
}

fn matrix_env() -> HashMap<String, String> {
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

fn require_servers() -> bool {
    if std::env::var("MOFTP_TEST_SERVERS").as_deref() != Ok("1") {
        eprintln!(
            "SKIP contract matrix: set MOFTP_TEST_SERVERS=1 after tests/server_matrix.sh start"
        );
        return false;
    }
    true
}

fn env_var(env: &HashMap<String, String>, key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .or_else(|| env.get(key).cloned())
        .filter(|v| !v.is_empty())
}

fn port_of(env: &HashMap<String, String>, id: &str) -> Option<u16> {
    env_var(env, &format!("MOFTP_PORT_{id}")).and_then(|v| v.parse::<u16>().ok())
}

fn port_open(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        std::time::Duration::from_millis(400),
    )
    .is_ok()
}

fn fresh_fixture(base: &Path, tag: &str) -> PathBuf {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = base.join(format!("contract_{tag}_{}_{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // Contract C10 renames a.txt, so use a dedicated directory per backend.
    let _ = setup_fixture(&dir);
    dir
}

fn ftp_url(
    port: u16,
    user: &str,
    pass: &str,
    protocol: Protocol,
    path: Option<String>,
) -> ConnectionUrl {
    ConnectionUrl {
        protocol,
        user: Some(user.to_string()),
        password: Some(pass.to_string()),
        host: "127.0.0.1".into(),
        port: Some(port),
        path,
    }
}

async fn run_ftp_contract(id: &str, protocol: Protocol, subdir_tag: &str) {
    if !require_servers() {
        return;
    }
    let env = matrix_env();
    let Some(port) = port_of(&env, id) else {
        eprintln!("SKIP contract {id}: port not configured (server unavailable)");
        return;
    };
    if !port_open(port) {
        eprintln!("SKIP contract {id}: port {port} not listening (server unavailable)");
        return;
    }
    let user = env_var(&env, "MOFTP_TEST_USER").unwrap_or_else(|| "testuser".into());
    let pass = env_var(&env, "MOFTP_TEST_PASS").unwrap_or_else(|| "testpass".into());
    let base = matrix_root().join(format!("{}_root", id.to_lowercase()));
    let dir = fresh_fixture(&base, subdir_tag);
    let rel = format!("/{}", dir.file_name().unwrap().to_string_lossy());

    let mut settings = Settings::default();
    if protocol == Protocol::Ftpes || protocol == Protocol::Ftps {
        let ca = env_var(&env, "MOFTP_TEST_CA").expect("MOFTP_TEST_CA for TLS contract");
        settings.set_str("ssl:ca-file", &ca).unwrap();
    }
    let url = ftp_url(port, &user, &pass, protocol, Some(rel.clone()));
    let fs = FtpBackend::connect(url, settings)
        .await
        .unwrap_or_else(|e| panic!("connect {id} failed: {e}"));
    let cwd = fs
        .cwd(&rel)
        .await
        .unwrap_or_else(|e| panic!("{id} cwd({rel}): {e}"));
    assert_eq!(cwd, rel, "{id} initial cwd");
    println!("CONTRACT {id}: caps={:?}", fs.caps());
    run_fs_contract(
        &fs,
        &core_contract::ContractFixture {
            root: dir.clone(),
            data: core_contract::deterministic_data(core_contract::DATA_LEN),
            mtime: std::time::UNIX_EPOCH + core_contract::FIXTURE_MTIME,
        },
    )
    .await;
    let _ = fs.close().await;
    let _ = std::fs::remove_dir_all(&dir);
    println!("CONTRACT {id} ({protocol}): PASS");
}

#[tokio::test]
async fn contract_s1_standard_ftp() {
    run_ftp_contract("S1", Protocol::Ftp, "s1").await;
}

/// S2 intentionally disables MLSD, REST, SIZE and MDTM.  run_fs_contract
/// asserts SIZE unconditionally, so S2 runs the capability-compatible subset
/// plus explicit assertions for the degraded fallback paths (C03 mixed LIST,
/// C07 APPE fallback), marking size/mdtm/REST cases as SKIP.
#[tokio::test]
async fn contract_s2_degraded_ftp() {
    use moftp_core::error::Error;
    use moftp_core::fs::BoxReader;
    use moftp_core::types::EntryKind;

    if !require_servers() {
        return;
    }
    let env = matrix_env();
    let Some(port) = port_of(&env, "S2") else {
        eprintln!("SKIP contract S2: port not configured");
        return;
    };
    if !port_open(port) {
        eprintln!("SKIP contract S2: port {port} not listening");
        return;
    }
    let user = env_var(&env, "MOFTP_TEST_USER").unwrap_or_else(|| "testuser".into());
    let pass = env_var(&env, "MOFTP_TEST_PASS").unwrap_or_else(|| "testpass".into());
    let dir = fresh_fixture(&matrix_root().join("s2_root"), "s2");
    let rel = format!("/{}", dir.file_name().unwrap().to_string_lossy());
    let url = ftp_url(port, &user, &pass, Protocol::Ftp, Some(rel.clone()));
    let fs = FtpBackend::connect(url, Settings::default())
        .await
        .expect("connect S2");
    fs.cwd(&rel).await.expect("S2 cwd");
    let caps = fs.caps();
    assert!(!caps.mlsd && !caps.rest_download && !caps.rest_upload && !caps.size && !caps.mdtm);
    assert!(caps.append && caps.chmod && caps.raw_command);
    eprintln!("SKIP S2 C06/C08/C09 size assertions: caps.size=false");
    eprintln!("SKIP S2 C08 REST range: caps.rest_download=false");
    eprintln!("SKIP S2 C04/C14 MDTM assertion: caps.mdtm=false");

    // C01/C02
    assert_eq!(fs.pwd().await.expect("C01"), rel);
    assert_eq!(fs.cwd("sub1").await.expect("C02"), format!("{rel}/sub1"));
    assert_eq!(fs.cdup().await.expect("C02 cdup"), rel);

    // C03: mixed POSIX + DOS LIST fallback
    let entries = fs.list(None).await.expect("C03 list(None)");
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "C03 sorted");
    for n in [
        "README.txt",
        "hello world.txt",
        "中文-测试.txt",
        ".hidden",
        "exec.sh",
        "sub1",
    ] {
        assert!(names.contains(&n), "C03 missing {n}: {names:?}");
    }
    let readme = entries.iter().find(|e| e.name == "README.txt").unwrap();
    assert_eq!(readme.kind, EntryKind::File);
    assert_eq!(readme.size, Some(12), "C03 DOS LIST size");
    assert!(
        fs.list(Some("README.txt")).await.is_err(),
        "C03 list file fails"
    );

    // C04 stat via parent LIST
    assert_eq!(fs.stat("README.txt").await.expect("C04").size, Some(12));
    assert_eq!(
        fs.stat("sub1/").await.expect("C04 dir").kind,
        EntryKind::Dir
    );
    assert_eq!(fs.mdtm("README.txt").await.expect("C04 mdtm"), None);

    // C05 mkdir(parents) idempotent
    fs.mkdir("new/sub", true).await.expect("C05");
    fs.mkdir("new/sub", true).await.expect("C05 repeat");

    // C06/C07 write_from at 0 then APPE fallback at offset 524288
    let data = core_contract::deterministic_data(core_contract::DATA_LEN);
    let n = fs
        .write_from(
            "upload.bin",
            0,
            Box::pin(std::io::Cursor::new(data[..524288].to_vec())),
        )
        .await
        .expect("C06");
    assert_eq!(n, 524288);
    let n = fs
        .write_from(
            "upload.bin",
            524288,
            Box::pin(std::io::Cursor::new(data[524288..].to_vec())),
        )
        .await
        .expect("C07 APPE fallback");
    assert_eq!(n, 524288);
    let mut r: BoxReader = fs.read_range("upload.bin", 0, None).await.expect("C09");
    let mut out = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut r, &mut out)
        .await
        .unwrap();
    assert_eq!(out, data, "C09 full content");
    drop(r); // release the FTP control mutex before the next command

    // C10 rename / C11 chmod / C13 remove+rmdir / C14 FEAT / C15 reconnect
    fs.rename("a.txt", "a2.txt").await.expect("C10");
    assert!(fs.stat("a.txt").await.is_err());
    fs.chmod("exec.sh", 0o644).await.expect("C11");
    assert_eq!(
        fs.stat("exec.sh").await.unwrap().perms.unwrap() & 0o777,
        0o644
    );
    fs.remove("upload.bin").await.expect("C13");
    fs.remove("a2.txt").await.expect("C13");
    fs.rmdir("new/sub").await.expect("C13");
    fs.rmdir("new").await.expect("C13");
    assert!(!fs.raw_command("FEAT").await.expect("C14").trim().is_empty());
    fs.noop().await.expect("C15");
    fs.close().await.expect("C15 close");
    fs.close().await.expect("C15 close x2");
    assert!(matches!(fs.pwd().await, Err(Error::NotConnected(_))));
    fs.reconnect().await.expect("C15 reconnect");
    assert_eq!(fs.pwd().await.expect("C15 pwd"), rel);
    let _ = fs.close().await;
    let _ = std::fs::remove_dir_all(&dir);
    println!("CONTRACT S2 (degraded FTP): PASS (size/mdtm/REST cases SKIP by caps)");
}

#[tokio::test]
async fn contract_s4_explicit_ftps() {
    run_ftp_contract("S4", Protocol::Ftpes, "s4").await;
}

#[tokio::test]
async fn contract_s5_implicit_ftps() {
    run_ftp_contract("S5", Protocol::Ftps, "s5").await;
}

#[tokio::test]
async fn contract_s6_isolated_sftp() {
    if !require_servers() {
        return;
    }
    let env = matrix_env();
    let Some(port) = port_of(&env, "S6") else {
        eprintln!("SKIP contract S6: port not configured (sshd unavailable)");
        return;
    };
    if !port_open(port) {
        eprintln!("SKIP contract S6: port {port} not listening (sshd unavailable)");
        return;
    }
    let user = env_var(&env, "MOFTP_TEST_SFTP_USER").unwrap_or_else(|| "ubuntu".into());
    let base = matrix_root().join("s6_root");
    let dir = fresh_fixture(&base, "s6");
    let key = env_var(&env, "MOFTP_TEST_SSH_KEY").expect("MOFTP_TEST_SSH_KEY");
    let known_hosts = env_var(&env, "MOFTP_TEST_KNOWN_HOSTS").expect("MOFTP_TEST_KNOWN_HOSTS");
    let auth = AuthConfig {
        identity: Some(PathBuf::from(key)),
        known_hosts: Some(PathBuf::from(known_hosts)),
        discover_default_keys: false,
        use_agent: false,
        auto_confirm: false,
        ..Default::default()
    };
    let url = ConnectionUrl {
        protocol: Protocol::Sftp,
        user: Some(user),
        password: None,
        host: "127.0.0.1".into(),
        port: Some(port),
        path: Some(dir.to_string_lossy().into_owned()),
    };
    let fs = SftpBackend::connect_with_auth(url, Settings::default(), auth)
        .await
        .unwrap_or_else(|e| panic!("connect S6 failed: {e}"));
    println!("CONTRACT S6: caps={:?}", fs.caps());
    let cwd = fs.cwd(&dir.to_string_lossy()).await.expect("S6 cwd");
    assert_eq!(cwd, dir.to_string_lossy());
    run_fs_contract(
        &fs,
        &core_contract::ContractFixture {
            root: dir.clone(),
            data: core_contract::deterministic_data(core_contract::DATA_LEN),
            mtime: std::time::UNIX_EPOCH + core_contract::FIXTURE_MTIME,
        },
    )
    .await;
    let _ = fs.close().await;
    let _ = std::fs::remove_dir_all(&dir);
    println!("CONTRACT S6 (sftp): PASS");
}
