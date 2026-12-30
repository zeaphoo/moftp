//! Real-server end-to-end scenarios E1–E6 (WBS T12.3, TEST_FIXTURES.md §4).
//!
//! Trigger with `MOFTP_TEST_SERVERS=1 cargo test --test e2e` (or
//! `tests/run_e2e.sh`, which also starts/stops `tests/server_matrix.sh`).
//! Without `MOFTP_TEST_SERVERS=1`, every scenario is reported as SKIP.

#[path = "support/matrix.rs"]
mod matrix;

use std::path::{Path, PathBuf};

use matrix::*;

fn out_dir(tag: &str) -> PathBuf {
    let dir = matrix_root()
        .join("out")
        .join(format!("{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture_bytes(rel: &str) -> Vec<u8> {
    std::fs::read(matrix_root().join("tree").join(rel))
        .unwrap_or_else(|e| panic!("fixture {rel}: {e}"))
}

fn fixture_sha(rel: &str) -> String {
    sha256_file(&matrix_root().join("tree").join(rel))
}

fn assert_ok(out: &CmdOut, label: &str) {
    assert!(
        out.ok(),
        "{label} failed (code={}):\nstdout:\n{}\nstderr:\n{}",
        out.code,
        out.stdout,
        out.stderr
    );
}

fn setup_scenario(
    env: &std::collections::HashMap<String, String>,
    id: &str,
    tag: &str,
) -> (PathBuf, String, PathBuf) {
    let (remote, url_path) = prepare_remote(env, id, tag);
    let out = out_dir(&format!("{tag}_{}", id.to_lowercase()));
    (remote, url_path, out)
}

// ---------------------------------------------------------------------------
// E1: full interactive loop
// ---------------------------------------------------------------------------

async fn e1(env: &std::collections::HashMap<String, String>, id: &str) {
    let (remote, path, out) = setup_scenario(env, id, "e1");
    let url = if id == "S6" {
        sftp_url(env, &path)
    } else {
        ftp_url(env, &path)
    };
    let out_s = out.display();
    let script = format!(
        "set cmd:fail-exit yes; open {url}; ls -la; cd sub1; \
         get a.txt -o {out_s}/a.txt; put {out_s}/a.txt -o a_upload.txt; \
         chmod 0644 a_upload.txt; mv a_upload.txt a_moved.txt; \
         size a_moved.txt; mdtm a_moved.txt; rm -f a_moved.txt; \
         cdup; du -sh; find -d 2; bye"
    );
    let res = run_moftp(env, &script, &[]);
    assert_ok(&res, &format!("E1/{id}"));
    assert_eq!(sha256_file(&out.join("a.txt")), fixture_sha("sub1/a.txt"));
    assert!(
        !remote.join("sub1/a_moved.txt").exists(),
        "a_moved.txt must be removed"
    );
    assert!(!remote.join("sub1/a_upload.txt").exists());
    let find_lines: Vec<&str> = res
        .stdout
        .lines()
        .filter(|l| l.starts_with(&path))
        .collect();
    assert!(
        !find_lines.is_empty(),
        "E1/{id}: find output missing: {}",
        res.stdout
    );
    let mut sorted = find_lines.clone();
    sorted.sort_unstable();
    assert_eq!(find_lines, sorted, "E1/{id}: find output must be sorted");
    let depth_max = find_lines
        .iter()
        .map(|l| l.trim_start_matches(&path).matches('/').count())
        .max()
        .unwrap_or(0);
    assert!(depth_max <= 2, "E1/{id}: find depth > 2: {find_lines:?}");
    assert_no_temp_files(&out);
    println!("E1/{id}: PASS");
}

#[tokio::test]
async fn e1_ftp() {
    if require_servers() {
        e1(&matrix_env(), "S1").await;
    }
}

#[tokio::test]
async fn e1_sftp() {
    if require_servers() {
        e1(&matrix_env(), "S6").await;
    }
}

// ---------------------------------------------------------------------------
// E2: resume download + upload (REST 524288 / SFTP seek)
// ---------------------------------------------------------------------------

fn scenario_e2_ftp(env: &std::collections::HashMap<String, String>) {
    let (remote, path, out) = setup_scenario(env, "S1", "e2");
    let direct = ftp_url(env, &path);
    let resume = fixture_bytes("resume.bin");

    // 1. Fault proxy cuts the data connection after 524288 bytes.
    let proxy = FaultProxy::start(env, "e2", &["--drop-response-after", "524288"]);
    let p_url = proxy.proxy_url(env, &path);
    let res = run_moftp(
        env,
        &format!("set cmd:fail-exit yes; set net:max-retries 0; open {p_url}; get -c resume.bin -o {}/resume.bin", out.display()),
        &[],
    );
    assert!(!res.ok(), "E2/S1: dropped transfer must fail");
    assert_eq!(
        std::fs::read(out.join("resume.bin")).unwrap(),
        &resume[..524288]
    );
    assert_no_temp_files(&out);
    let log = std::fs::read_to_string(&proxy.log).unwrap();
    assert!(
        log.contains("DROP DATA_S2C after 524288 bytes"),
        "E2/S1 proxy log: {log}"
    );

    // 2. Manual `get -c` resumes with REST 524288.
    let res = run_moftp(
        env,
        &format!(
            "set cmd:fail-exit yes; open {direct}; get -c resume.bin -o {}/resume.bin",
            out.display()
        ),
        &["-d"],
    );
    assert_ok(&res, "E2/S1 get -c resume");
    assert!(
        res.stderr.contains("REST 524288"),
        "E2/S1: missing REST 524288 in debug log: {}",
        res.stderr
    );
    assert_eq!(
        sha256_file(&out.join("resume.bin")),
        fixture_sha("resume.bin")
    );
    assert_no_temp_files(&out);

    // 3. Repeating `get -c` reports already downloaded with 0 bytes.
    let res = run_moftp(
        env,
        &format!(
            "set cmd:fail-exit yes; open {direct}; get -c resume.bin -o {}/resume.bin",
            out.display()
        ),
        &["-d"],
    );
    assert_ok(&res, "E2/S1 get -c idempotent");
    assert!(
        res.combined().contains("already downloaded"),
        "E2/S1: {res:?}"
    );
    assert!(
        !res.stderr.contains("CC OUT: REST "),
        "E2/S1: unexpected REST on complete file"
    );

    // 4. Upload resume onto a truncated remote file.
    std::fs::write(remote.join("resume_up.bin"), &resume[..524288]).unwrap();
    let res = run_moftp(
        env,
        &format!(
            "set cmd:fail-exit yes; open {direct}; put -c {}/resume.bin -o resume_up.bin",
            out.display()
        ),
        &["-d"],
    );
    assert_ok(&res, "E2/S1 put -c");
    assert!(
        res.stderr.contains("524288"),
        "E2/S1: missing REST/APPE 524288 in debug log"
    );
    assert_eq!(
        sha256_file(&remote.join("resume_up.bin")),
        fixture_sha("resume.bin")
    );
    assert_no_temp_files(&out);
    assert_no_temp_files(&remote);
    println!("E2/S1: PASS (proxy drop + REST 524288 + upload resume)");
}

fn scenario_e2_sftp(env: &std::collections::HashMap<String, String>) {
    let (remote, path, out) = setup_scenario(env, "S6", "e2");
    let url = sftp_url(env, &path);
    let resume = fixture_bytes("resume.bin");
    // SFTP channels are encrypted, so the fault proxy cannot inject into them;
    // simulate a partial local file from an earlier interrupted download.
    std::fs::write(out.join("resume.bin"), &resume[..524288]).unwrap();

    let res = run_moftp(
        env,
        &format!(
            "set cmd:fail-exit yes; open {url}; get -c resume.bin -o {}/resume.bin",
            out.display()
        ),
        &[],
    );
    assert_ok(&res, "E2/S6 get -c resume");
    assert_eq!(
        sha256_file(&out.join("resume.bin")),
        fixture_sha("resume.bin")
    );

    let res = run_moftp(
        env,
        &format!(
            "set cmd:fail-exit yes; open {url}; get -c resume.bin -o {}/resume.bin",
            out.display()
        ),
        &[],
    );
    assert_ok(&res, "E2/S6 get -c idempotent");
    assert!(
        res.combined().contains("already downloaded"),
        "E2/S6: {res:?}"
    );

    std::fs::write(remote.join("resume_up.bin"), &resume[..524288]).unwrap();
    let res = run_moftp(
        env,
        &format!(
            "set cmd:fail-exit yes; open {url}; put -c {}/resume.bin -o resume_up.bin",
            out.display()
        ),
        &[],
    );
    assert_ok(&res, "E2/S6 put -c");
    assert_eq!(
        sha256_file(&remote.join("resume_up.bin")),
        fixture_sha("resume.bin")
    );
    assert_no_temp_files(&out);
    assert_no_temp_files(&remote);
    println!("E2/S6: PASS (SFTP seek resume; proxy fault injection N/A)");
}

#[test]
fn e2_ftp() {
    if require_servers() {
        scenario_e2_ftp(&matrix_env());
    }
}

#[test]
fn e2_sftp() {
    if require_servers() {
        scenario_e2_sftp(&matrix_env());
    }
}

// ---------------------------------------------------------------------------
// E3: pget 4 chunks + status file + resume
// ---------------------------------------------------------------------------

fn scenario_e3_ftp(env: &std::collections::HashMap<String, String>) {
    let (_remote, path, out) = setup_scenario(env, "S1", "e3");
    let direct = ftp_url(env, &path);
    let big = out.join("big.bin");
    let status = out.join("big.bin.lftp-pget-status");

    // Drop only the 4th data stream so all 4 chunk connections start before interruption.
    let proxy = FaultProxy::start(
        env,
        "e3",
        &["--drop-response-after", "524288", "--drop-on-stream", "4"],
    );
    let p_url = proxy.proxy_url(env, &path);
    let res = run_moftp(
        env,
        &format!(
            "set cmd:fail-exit yes; set net:max-retries 0; open {p_url}; pget -n 4 big.bin -o {}",
            big.display()
        ),
        &[],
    );
    assert!(!res.ok(), "E3/S1: dropped pget must fail");
    assert!(
        status.exists(),
        "E3/S1: status file must survive interruption"
    );
    let status_text = std::fs::read_to_string(&status).unwrap();
    assert!(
        status_text.contains("nchunks 4"),
        "E3/S1 status: {status_text}"
    );
    let log = std::fs::read_to_string(&proxy.log).unwrap();
    let rest_lines = log.lines().filter(|l| l.contains(" CMD REST ")).count();
    let data_opens = log.lines().filter(|l| l.contains(" DATA_OPEN ")).count();
    assert!(
        rest_lines >= 3,
        "E3/S1: expected >=3 chunk REST commands (chunk 0 starts at 0), got {rest_lines}: {log}"
    );
    assert!(
        data_opens >= 4,
        "E3/S1: expected >=4 data connections, got {data_opens}: {log}"
    );

    let res = run_moftp(
        env,
        &format!(
            "set cmd:fail-exit yes; open {direct}; pget -n 4 -c big.bin -o {}",
            big.display()
        ),
        &[],
    );
    assert_ok(&res, "E3/S1 pget -c resume");
    assert!(
        !status.exists(),
        "E3/S1: status file must be removed on completion"
    );
    assert_eq!(sha256_file(&big), fixture_sha("big.bin"));
    assert_no_temp_files(&out);
    println!("E3/S1: PASS (4 chunk connections, status file, resume)");
}

fn scenario_e3_sftp(env: &std::collections::HashMap<String, String>) {
    let (_remote, path, out) = setup_scenario(env, "S6", "e3");
    let url = sftp_url(env, &path);
    let big = out.join("big.bin");
    let res = run_moftp(
        env,
        &format!(
            "set cmd:fail-exit yes; set pget:default-n 4; open {url}; pget -n 4 big.bin -o {}",
            big.display()
        ),
        &[],
    );
    assert_ok(&res, "E3/S6 pget -n 4");
    assert_eq!(sha256_file(&big), fixture_sha("big.bin"));
    assert!(!out.join("big.bin.lftp-pget-status").exists());
    assert_no_temp_files(&out);
    println!("E3/S6: PASS (4 SFTP channels; fault proxy N/A)");
}

#[test]
fn e3_ftp() {
    if require_servers() {
        scenario_e3_ftp(&matrix_env());
    }
}

#[test]
fn e3_sftp() {
    if require_servers() {
        scenario_e3_sftp(&matrix_env());
    }
}

// ---------------------------------------------------------------------------
// E4: mirror download / dry-run / idempotency / reverse delete + filter
// ---------------------------------------------------------------------------

fn assert_mirror_download(remote: &Path, down: &Path, id: &str) {
    assert!(
        !down.join("sub1/b.log").exists(),
        "E4/{id}: b.log should be excluded"
    );
    assert!(
        !down.join(".hidden").exists(),
        "E4/{id}: .hidden should be excluded"
    );
    assert!(
        down.join("sub1/deep/empty_dir").is_dir(),
        "E4/{id}: empty_dir missing"
    );
    assert!(down.join("link.txt").exists(), "E4/{id}: link.txt missing");
    let link_target = std::fs::read_link(down.join("link.txt")).ok();
    if let Some(t) = link_target {
        assert_eq!(t.to_string_lossy(), "README.txt");
    } else {
        assert_eq!(
            sha256_file(&down.join("link.txt")),
            fixture_sha("README.txt")
        );
    }
    for rel in [
        "README.txt",
        "hello world.txt",
        "中文-测试.txt",
        "empty.bin",
        "resume.bin",
        "big.bin",
        "exec.sh",
        "sub1/a.txt",
        "sub1/deep/c.dat",
        "sub2/d.txt",
    ] {
        assert_eq!(
            sha256_file(&down.join(rel)),
            fixture_sha(rel),
            "E4/{id}: {rel} SHA256"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(down.join("exec.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755, "E4/{id}: exec.sh perms");
    }
    assert!(
        remote.join("sub1/b.log").exists(),
        "E4/{id}: source b.log untouched"
    );
}

fn e4(env: &std::collections::HashMap<String, String>, id: &str) {
    let (remote, path, out) = setup_scenario(env, id, "e4");
    let url = if id == "S6" {
        sftp_url(env, &path)
    } else {
        ftp_url(env, &path)
    };
    let down = out.join("mirror_down");
    std::fs::create_dir_all(&down).unwrap();
    // `--exclude=*.log` is a regex in both lftp and moftp and would fail to
    // compile; use `--exclude-glob=*.log` (documented in COMPATIBILITY.md).
    let script = format!(
        "set cmd:fail-exit yes; open {url}; \
         mirror --exclude-glob=*.log --exclude-glob=.hidden -P 3 . {}",
        down.display()
    );
    let res = run_moftp(env, &script, &[]);
    assert_ok(&res, &format!("E4/{id} mirror download"));
    assert_mirror_download(&remote, &down, id);

    // dry-run must be empty on an up-to-date target.
    let res = run_moftp(
        env,
        &format!("set cmd:fail-exit yes; open {url}; mirror --exclude-glob=*.log --exclude-glob=.hidden --dry-run . {}", down.display()),
        &[],
    );
    assert_ok(&res, &format!("E4/{id} dry-run"));
    assert!(
        res.stdout.trim().is_empty(),
        "E4/{id}: second dry-run not empty: {}",
        res.stdout
    );

    // second mirror transfers nothing (manifest unchanged).
    let before = canonical_manifest(&down);
    let res = run_moftp(
        env,
        &format!("set cmd:fail-exit yes; open {url}; mirror --exclude-glob=*.log --exclude-glob=.hidden . {}", down.display()),
        &[],
    );
    assert_ok(&res, &format!("E4/{id} mirror idempotent"));
    assert_eq!(
        before,
        canonical_manifest(&down),
        "E4/{id}: second mirror changed tree"
    );

    // reverse mirror with --delete and --exclude-glob=*.bak.
    let up = out.join("mirror_up");
    std::fs::create_dir_all(&up).unwrap();
    std::fs::write(up.join("keep.txt"), b"keep\n").unwrap();
    std::fs::write(up.join("stale.txt"), b"new stale content\n").unwrap();
    std::fs::write(up.join("backup.bak"), b"local backup\n").unwrap();
    let remote_up = remote.join("remote_up");
    std::fs::create_dir_all(&remote_up).unwrap();
    std::fs::write(remote_up.join("stale.txt"), b"old stale\n").unwrap();
    std::fs::write(remote_up.join("extra.txt"), b"to be deleted\n").unwrap();
    std::fs::write(remote_up.join("backup.bak"), b"remote backup\n").unwrap();

    let res = run_moftp(
        env,
        &format!("set cmd:fail-exit yes; open {url}; mirror -R --delete --exclude-glob=*.bak {} remote_up", up.display()),
        &[],
    );
    assert_ok(&res, &format!("E4/{id} mirror -R --delete"));
    assert_eq!(
        std::fs::read(remote_up.join("keep.txt")).unwrap(),
        b"keep\n"
    );
    assert_eq!(
        std::fs::read(remote_up.join("stale.txt")).unwrap(),
        b"new stale content\n"
    );
    assert_eq!(
        std::fs::read(remote_up.join("backup.bak")).unwrap(),
        b"remote backup\n"
    );
    assert!(
        !remote_up.join("extra.txt").exists(),
        "E4/{id}: extra.txt must be deleted"
    );
    assert_no_temp_files(&out);
    assert_no_temp_files(&remote);
    println!("E4/{id}: PASS");
}

#[test]
fn e4_ftp() {
    if require_servers() {
        e4(&matrix_env(), "S1");
    }
}

#[test]
fn e4_sftp() {
    if require_servers() {
        e4(&matrix_env(), "S6");
    }
}

// ---------------------------------------------------------------------------
// E5: jobs, queue, cancel
// ---------------------------------------------------------------------------

fn e5(env: &std::collections::HashMap<String, String>, id: &str) {
    let (_remote, path, out) = setup_scenario(env, id, "e5");
    let url = if id == "S6" {
        sftp_url(env, &path)
    } else {
        ftp_url(env, &path)
    };
    let out_s = out.display();
    let script = format!(
        "set net:connection-limit 2; open {url}; \
         get big.bin -o {out_s}/j1.bin &; \
         queue get resume.bin -o {out_s}/q1.bin; \
         queue get README.txt -o {out_s}/q2.bin; \
         jobs; wait; queue start; wait; kill all || echo killed"
    );
    let res = run_moftp(env, &script, &[]);
    assert_ok(&res, &format!("E5/{id}"));
    assert!(
        res.stdout.contains("[1]"),
        "E5/{id}: jobs output: {}",
        res.stdout
    );
    assert!(
        res.stdout.contains("Running") || res.stdout.contains("Queued"),
        "E5/{id}: jobs status missing: {}",
        res.stdout
    );
    assert_eq!(sha256_file(&out.join("j1.bin")), fixture_sha("big.bin"));
    assert_eq!(sha256_file(&out.join("q1.bin")), fixture_sha("resume.bin"));
    assert_eq!(sha256_file(&out.join("q2.bin")), fixture_sha("README.txt"));
    assert_no_temp_files(&out);
    println!("E5/{id}: PASS");
}

#[test]
fn e5_ftp() {
    if require_servers() {
        e5(&matrix_env(), "S1");
    }
}

#[test]
fn e5_sftp() {
    if require_servers() {
        e5(&matrix_env(), "S6");
    }
}

// ---------------------------------------------------------------------------
// E6: scripts, aliases, variables, bookmarks (-c and -f)
// ---------------------------------------------------------------------------

fn e6(env: &std::collections::HashMap<String, String>, id: &str) {
    let (_remote, path, out) = setup_scenario(env, id, "e6");
    let url = if id == "S6" {
        sftp_url(env, &path)
    } else {
        ftp_url(env, &path)
    };
    let user_cmd = if id == "S6" {
        String::new()
    } else {
        let u = env_var(env, "MOFTP_TEST_USER").unwrap_or_else(|| "testuser".into());
        let p = env_var(env, "MOFTP_TEST_PASS").unwrap_or_else(|| "testpass".into());
        format!("user {u},{p}; ")
    };
    // `source -e` runs an external command and interprets its stdout as script
    // (matching lftp 4.9.3), hence the nested `echo echo from-source`.
    let script = format!(
        "set cmd:fail-exit yes; set ftp:passive-mode yes; set cmd:prompt \"\\u@\\h:\\p> \"; \
         alias ll ls -la; bookmark add mysite {url}; {user_cmd}open mysite; \
         ll sub1; source -e \"echo echo from-source\"; eval echo hello; \
         lcd {}; glob --exist *.txt && echo ok; exit 0",
        matrix_root().join("tree").display()
    );
    let res = run_moftp(env, &script, &[]);
    assert_ok(&res, &format!("E6/{id} -c"));
    assert!(
        res.stdout.contains("sub1/a.txt"),
        "E6/{id}: alias ll failed: {}",
        res.stdout
    );
    assert!(
        res.stdout.contains("from-source"),
        "E6/{id}: source -e failed: {}",
        res.stdout
    );
    assert!(
        res.stdout.contains("hello"),
        "E6/{id}: eval failed: {}",
        res.stdout
    );
    assert!(
        res.stdout.lines().any(|l| l.trim() == "ok"),
        "E6/{id}: glob failed: {}",
        res.stdout
    );
    let script_file = out.join("e6.lftp");
    std::fs::write(&script_file, &script).unwrap();
    let res = run_moftp_file(env, &script_file);
    assert_ok(&res, &format!("E6/{id} -f"));
    let bookmarks = matrix_root().join("home/.local/share/moftp/bookmarks");
    if let Ok(text) = std::fs::read_to_string(&bookmarks) {
        assert!(
            !text.contains("testpass"),
            "E6/{id}: bookmark leaked password: {text}"
        );
    }
    println!("E6/{id}: PASS (-c and -f)");
}

#[test]
fn e6_ftp() {
    if require_servers() {
        e6(&matrix_env(), "S1");
    }
}

#[test]
fn e6_sftp() {
    if require_servers() {
        e6(&matrix_env(), "S6");
    }
}
