//! Reusable `RemoteFs` contract suite (SPEC.md §1, TEST_FIXTURES.md §3 C01–C15).
//!
//! Other backends can reuse this test function via:
//! `#[path = "../../moftp-core/tests/contract.rs"] mod contract;`
//! and calling `contract::run_fs_contract(&backend, &fixture).await` after
//! pointing the backend at `fixture.root`.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use moftp_core::error::Error;
use moftp_core::fs::{BoxReader, RemoteFs};
use moftp_core::local::LocalFs;
use moftp_core::path::normalize_remote;
use moftp_core::types::{Caps, ConnectionUrl, EntryKind, Protocol};

pub const DATA_LEN: usize = 1024 * 1024;
pub const FIXTURE_MTIME: Duration = Duration::from_secs(1_767_225_600); // 2026-01-01 00:00:00 UTC

/// Deterministic pseudo-random bytes so fixtures reproduce across backends.
pub fn deterministic_data(len: usize) -> Vec<u8> {
    let mut state = 0x1234_5678u32;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 16) as u8
        })
        .collect()
}

pub struct ContractFixture {
    pub root: PathBuf,
    pub data: Vec<u8>,
    pub mtime: SystemTime,
}

fn write_file(path: &Path, data: &[u8], mtime: SystemTime) {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).expect("create fixture parent");
    }
    std::fs::write(path, data).expect("write fixture file");
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open fixture file")
        .set_modified(mtime)
        .expect("set fixture mtime");
}

/// Create the contract subset of `tests/fixtures/tree` under `dir`.
pub fn setup_fixture(dir: &Path) -> ContractFixture {
    let mtime = UNIX_EPOCH + FIXTURE_MTIME;
    let data = deterministic_data(DATA_LEN);
    std::fs::create_dir_all(dir.join("sub1/deep/empty_dir")).expect("create sub1");
    std::fs::create_dir_all(dir.join("sub2")).expect("create sub2");

    write_file(&dir.join("README.txt"), b"moftp test!\n", mtime);
    write_file(&dir.join("hello world.txt"), &[b'h'; 37], mtime);
    write_file(&dir.join("中文-测试.txt"), &[0xE4; 128], mtime);
    write_file(&dir.join(".hidden"), &[b'.'; 64], mtime);
    write_file(&dir.join("empty.bin"), &[], mtime);
    write_file(&dir.join("resume.bin"), &data, mtime);
    write_file(&dir.join("a.txt"), b"rename me\n", mtime);
    let exec = dir.join("exec.sh");
    let mut exec_data = b"#!/bin/sh\necho ok\n".to_vec();
    exec_data.resize(45, b'#');
    write_file(&exec, &exec_data, mtime);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755))
            .expect("chmod exec.sh");
    }
    write_file(&dir.join("sub1/a.txt"), &[b'a'; 100], mtime);
    write_file(&dir.join("sub1/b.log"), &[b'b'; 200], mtime);
    write_file(&dir.join("sub1/deep/c.dat"), &[b'c'; 300], mtime);
    write_file(&dir.join("sub2/d.txt"), &[b'd'; 400], mtime);

    ContractFixture {
        root: dir.to_path_buf(),
        data,
        mtime,
    }
}

fn skip(case: &str, reason: &str) {
    eprintln!("SKIP {case}: {reason}");
}

async fn read_all(fs: &dyn RemoteFs, path: &str, offset: u64, limit: Option<u64>) -> Vec<u8> {
    let mut r: BoxReader = fs
        .read_range(path, offset, limit)
        .await
        .unwrap_or_else(|e| panic!("read_range({path}): {e}"));
    let mut out = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut r, &mut out)
        .await
        .expect("read stream");
    out
}

/// Run all applicable contract cases against `fs`. `fixture.root` is the
/// server-side/local root directory that `fs` is connected to.
pub async fn run_fs_contract(fs: &dyn RemoteFs, fixture: &ContractFixture) {
    let caps: Caps = fs.caps();
    let data = &fixture.data;

    // C01: pwd returns an absolute path consistent with the URL path.
    let pwd = fs.pwd().await.expect("C01 pwd");
    assert!(pwd.starts_with('/'), "C01 pwd must be absolute: {pwd}");
    if let Some(p) = &fs.url().path {
        assert_eq!(pwd, normalize_remote(p), "C01 pwd should match URL path");
    }

    // C02: cwd("sub1") -> pwd -> cdup -> pwd.
    let sub = fs.cwd("sub1").await.expect("C02 cwd");
    assert_eq!(
        sub,
        normalize_remote(&format!("{}/sub1", pwd.trim_end_matches('/')))
    );
    assert_eq!(fs.pwd().await.expect("C02 pwd"), sub);
    assert_eq!(fs.cdup().await.expect("C02 cdup"), pwd);
    // History stack (2 entries + cd -) is maintained by the CLI layer, not RemoteFs.

    // C03: list(None) / list(Some("sub1")).
    let entries = fs.list(None).await.expect("C03 list(None)");
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "C03 list must be sorted by name");
    assert!(
        !names.contains(&".") && !names.contains(&".."),
        "C03 no . or .."
    );
    for expected in [
        "README.txt",
        "hello world.txt",
        "中文-测试.txt",
        ".hidden",
        "empty.bin",
        "resume.bin",
        "a.txt",
        "exec.sh",
        "sub1",
        "sub2",
    ] {
        assert!(names.contains(&expected), "C03 missing entry '{expected}'");
    }
    for e in &entries {
        assert!(
            e.path.starts_with('/'),
            "C03 entry path must be absolute: {}",
            e.path
        );
    }
    let readme = entries.iter().find(|e| e.name == "README.txt").unwrap();
    assert_eq!(readme.kind, EntryKind::File);
    assert_eq!(readme.size, Some(12));
    if let Some(m) = readme.modified {
        let secs = m.timestamp() as u64;
        assert_eq!(secs, FIXTURE_MTIME.as_secs(), "C03 README.txt mtime");
    }
    let exec_entry = entries.iter().find(|e| e.name == "exec.sh").unwrap();
    if let Some(p) = exec_entry.perms {
        assert_eq!(p & 0o777, 0o755, "C03 exec.sh perms");
    }
    assert_eq!(
        entries.iter().find(|e| e.name == "sub1").unwrap().kind,
        EntryKind::Dir
    );
    let sub_entries = fs.list(Some("sub1")).await.expect("C03 list(sub1)");
    let sub_names: Vec<&str> = sub_entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(sub_names, ["a.txt", "b.log", "deep"]);
    assert!(
        fs.list(Some("README.txt")).await.is_err(),
        "C03 listing a file must fail"
    );

    // C04: stat file / directory.
    let st = fs.stat("README.txt").await.expect("C04 stat file");
    assert_eq!(st.kind, EntryKind::File);
    assert_eq!(st.size, Some(12));
    let st_dir = fs.stat("sub1/").await.expect("C04 stat dir");
    assert_eq!(st_dir.kind, EntryKind::Dir);
    assert_eq!(
        fs.stat("/").await.expect("C04 stat root").kind,
        EntryKind::Dir
    );

    // Size on directory must fail; mdtm respects caps.
    assert!(
        fs.size("sub1").await.is_err(),
        "size on directory must fail"
    );
    match fs.mdtm("README.txt").await.expect("C04 mdtm") {
        Some(t) => assert_eq!(t.timestamp() as u64, FIXTURE_MTIME.as_secs()),
        None => assert!(!caps.mdtm, "mdtm=None only allowed when caps.mdtm=false"),
    }

    // C05: mkdir(parents=true) is recursive and idempotent (-f semantics).
    fs.mkdir("new/sub", true).await.expect("C05 mkdir");
    fs.mkdir("new/sub", true).await.expect("C05 repeated mkdir");
    assert_eq!(
        fs.stat("new/sub").await.expect("C05 stat").kind,
        EntryKind::Dir
    );

    // C06: write_from offset 0 writes 1 MiB deterministically.
    let n = fs
        .write_from("upload.bin", 0, Box::pin(Cursor::new(data.clone())))
        .await
        .expect("C06 write_from");
    assert_eq!(n, data.len() as u64, "C06 bytes written");
    assert_eq!(
        fs.size("upload.bin").await.expect("C06 size"),
        DATA_LEN as u64
    );
    assert_eq!(
        read_all(fs, "upload.bin", 0, None).await,
        *data,
        "C06 SHA256/content"
    );

    // C07: write_from with offset 524288 resumes to full 1 MiB content.
    fs.write_from(
        "upload.bin",
        0,
        Box::pin(Cursor::new(data[..524288].to_vec())),
    )
    .await
    .expect("C07 setup partial write");
    let n = fs
        .write_from(
            "upload.bin",
            524288,
            Box::pin(Cursor::new(data[524288..].to_vec())),
        )
        .await
        .expect("C07 resume write");
    assert_eq!(n, 524288, "C07 bytes written on resume");
    assert_eq!(
        fs.size("upload.bin").await.expect("C07 size"),
        DATA_LEN as u64
    );
    assert_eq!(
        read_all(fs, "upload.bin", 0, None).await,
        *data,
        "C07 SHA256/content"
    );

    // C08: read_range with offset + limit.
    assert_eq!(
        read_all(fs, "resume.bin", 524288, Some(262144)).await,
        data[524288..786432],
        "C08 range content"
    );

    // C09: full read_range and offset beyond EOF.
    assert_eq!(
        read_all(fs, "resume.bin", 0, None).await,
        *data,
        "C09 full content"
    );
    assert!(
        read_all(fs, "resume.bin", DATA_LEN as u64 + 10, None)
            .await
            .is_empty(),
        "C09 offset > size returns empty stream"
    );

    // C10: rename.
    let a_content = std::fs::read(fixture.root.join("a.txt")).expect("fixture a.txt");
    fs.rename("a.txt", "a2.txt").await.expect("C10 rename");
    assert!(fs.stat("a.txt").await.is_err(), "C10 source removed");
    assert_eq!(
        read_all(fs, "a2.txt", 0, None).await,
        a_content,
        "C10 target content"
    );

    // C11: chmod (capability gated).
    if caps.chmod {
        fs.chmod("exec.sh", 0o644).await.expect("C11 chmod");
        let p = fs
            .stat("exec.sh")
            .await
            .expect("C11 stat")
            .perms
            .expect("C11 perms");
        assert_eq!(p & 0o777, 0o644);
        fs.chmod("exec.sh", 0o755).await.expect("C11 restore chmod");
    } else {
        skip("C11 chmod", "caps.chmod=false");
    }

    // C12: symlink / readlink (capability gated).
    if caps.symlink {
        fs.symlink("README.txt", "link_test.txt")
            .await
            .expect("C12 symlink");
        assert_eq!(
            fs.readlink("link_test.txt").await.expect("C12 readlink"),
            "README.txt"
        );
        assert_eq!(
            fs.stat("link_test.txt").await.expect("C12 stat link").kind,
            EntryKind::Link
        );
        fs.remove("link_test.txt").await.expect("C12 cleanup link");
    } else {
        skip("C12 symlink/readlink", "caps.symlink=false");
    }
    if caps.chown {
        skip(
            "C12 chown",
            "requires privileges; no assertion on shared test server",
        );
    }

    // C13: remove file / rmdir empty dir.
    fs.remove("upload.bin").await.expect("C13 remove");
    assert!(fs.stat("upload.bin").await.is_err(), "C13 file removed");
    assert!(
        fs.remove("new").await.is_err(),
        "remove must not delete directories"
    );
    fs.rmdir("new/sub").await.expect("C13 rmdir new/sub");
    fs.rmdir("new").await.expect("C13 rmdir new");
    fs.remove("a2.txt").await.expect("C13 cleanup a2.txt");

    // C14: raw_command / site (capability gated).
    if caps.raw_command {
        let feat = fs.raw_command("FEAT").await.expect("C14 FEAT");
        assert!(!feat.trim().is_empty(), "C14 FEAT response");
        let site = fs
            .raw_command("SITE CHMOD 0644 exec.sh")
            .await
            .expect("C14 SITE CHMOD");
        assert!(!site.trim().is_empty(), "C14 SITE response");
        let p = fs
            .stat("exec.sh")
            .await
            .expect("C14 stat")
            .perms
            .expect("C14 perms");
        assert_eq!(p & 0o777, 0o644);
        fs.chmod("exec.sh", 0o755).await.expect("C14 restore chmod");
    } else {
        skip("C14 raw_command", "caps.raw_command=false");
    }

    // C15: noop / close x2 / NotConnected / reconnect.
    fs.noop().await.expect("C15 noop");
    fs.close().await.expect("C15 close #1");
    fs.close().await.expect("C15 close #2");
    assert!(
        matches!(fs.pwd().await, Err(Error::NotConnected(_))),
        "C15 commands after close must return NotConnected"
    );
    fs.reconnect().await.expect("C15 reconnect");
    fs.noop().await.expect("C15 noop after reconnect");
    assert_eq!(fs.pwd().await.expect("C15 pwd after reconnect"), pwd);
}

#[tokio::test]
async fn local_fs_contract() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let root = std::env::temp_dir().join(format!("moftp-contract-{}-{nanos}", std::process::id()));
    let fixture = setup_fixture(&root);
    let url = ConnectionUrl {
        protocol: Protocol::File,
        user: None,
        password: None,
        host: "localhost".into(),
        port: None,
        path: Some(root.to_string_lossy().into_owned()),
    };
    let fs = LocalFs::new(url);
    run_fs_contract(&fs, &fixture).await;
    let _ = std::fs::remove_dir_all(&root);
}
