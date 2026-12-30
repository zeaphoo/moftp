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

// ---------------------------------------------------------------------------
// A1/A2: explicit FTP transfer finish and ftp:list-options / dotfile visibility
// ---------------------------------------------------------------------------

#[test]
fn list_options_and_dotfiles_on_real_servers() {
    if !require_servers() {
        return;
    }
    let env = matrix_env();
    let (_, s1_url_path) = prepare_remote(&env, "S1", "listopts");
    let url = ftp_url(&env, &s1_url_path);
    let out = out_dir("listopts_s1");
    let script = format!(
        "set cmd:fail-exit yes; open {url}; ls -l; \
         get README.txt -o {}/README.txt; \
         pget -n 4 big.bin -o {}/big.bin; exit 0",
        out.display(),
        out.display()
    );
    let res = run_moftp(&env, &script, &[]);
    assert_ok(&res, "A2 S1 default ls -l");
    assert!(
        res.stdout.lines().any(|l| l.contains(".hidden")),
        "A2 S1: ls -l must show dotfiles by default: {}",
        res.stdout
    );
    assert!(
        !res.stderr.contains("WARN") && !res.stderr.contains("[426]"),
        "A1 S1: unexpected dropped-stream / 426 warning: {}",
        res.stderr
    );

    // S2 downgraded LIST server: `ftp:list-options -a` is passed to LIST and
    // `.hidden` is visible.
    let (_, s2_url_path) = prepare_remote(&env, "S2", "listopts");
    let base = env_var(&env, "MOFTP_TEST_S2_URL").expect("S2 URL");
    let url = format!("{base}{s2_url_path}");
    let script =
        format!("set cmd:fail-exit yes; set ftp:list-options -a; open {url}; ls -l; exit 0");
    let res = run_moftp(&env, &script, &[]);
    assert_ok(&res, "A2 S2 ftp:list-options -a");
    assert!(
        res.stdout.lines().any(|l| l.contains(".hidden")),
        "A2 S2: expected .hidden with ftp:list-options -a: {}",
        res.stdout
    );
    println!("A1/A2 real-server checks: PASS");
}

// ---------------------------------------------------------------------------
// A4 E7: two remote URLs (S1 ftp:// <-> S6 sftp://) via local relay
// ---------------------------------------------------------------------------

fn relay_dirs() -> Vec<String> {
    std::fs::read_dir(std::env::temp_dir())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("moftp-mirror-"))
        .collect()
}

fn e7() {
    let env = matrix_env();
    let (s1_remote, s1_path, _out1) = setup_scenario(&env, "S1", "e7");
    let (s6_target, s6_path, _out2) = setup_scenario(&env, "S6", "e7");
    // S6 target starts empty so the full tree must arrive through the relay.
    for entry in std::fs::read_dir(&s6_target).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            std::fs::remove_dir_all(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
    }
    let ftp_src = ftp_url(&env, &s1_path);
    let sftp_dst = sftp_url(&env, &s6_path);
    let before_relays = relay_dirs();

    // Dry-run emits two command sequences without transferring anything.
    let dry = run_moftp(
        &env,
        &format!(
            "set cmd:fail-exit yes; open {ftp_src}; \
             mirror --dry-run {ftp_src} {sftp_dst}; exit 0"
        ),
        &[],
    );
    assert_ok(&dry, "E7/S1->S6 dry-run");
    assert!(dry.stdout.contains("get "), "E7: missing download sequence");
    assert!(dry.stdout.contains("put "), "E7: missing upload sequence");
    assert!(
        dry.stdout.contains("moftp-mirror-relay"),
        "E7: missing relay path in dry-run"
    );
    assert!(
        std::fs::read_dir(&s6_target).unwrap().next().is_none(),
        "E7: dry-run must not transfer files"
    );

    // Real mirror: S1 ftp:// -> local relay -> S6 sftp:// (not FXP).
    let res = run_moftp(
        &env,
        &format!("set cmd:fail-exit yes; open {ftp_src}; mirror {ftp_src} {sftp_dst}; exit 0"),
        &[],
    );
    assert_ok(&res, "E7/S1->S6 relay mirror");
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
            sha256_file(&s6_target.join(rel)),
            fixture_sha(rel),
            "E7/S1->S6: {rel} SHA256 mismatch"
        );
    }
    assert_eq!(relay_dirs(), before_relays, "E7: relay temp dir leaked");
    assert_no_temp_files(&s6_target);
    assert_no_temp_files(&s1_remote);
    println!("E7/S1->S6: PASS");
}

#[test]
fn e7_two_remotes_via_local_relay() {
    if require_servers() {
        e7();
    }
}

// ---------------------------------------------------------------------------
// B2/B3: ~/.ssh/config aliases and auto-confirm known_hosts learning (real S6)
// ---------------------------------------------------------------------------

fn run_moftp_with_ssh_config(
    env: &std::collections::HashMap<String, String>,
    script: &str,
    ssh_config: &Path,
) -> CmdOut {
    let mut cmd = std::process::Command::new(moftp_bin());
    cmd.arg("--norc")
        .env(
            "HOME",
            env_var(env, "MOFTP_TEST_HOME").unwrap_or_else(|| "/tmp/moftp/home".into()),
        )
        .env("XDG_CONFIG_HOME", matrix_root().join("home/.config"))
        .env("XDG_DATA_HOME", matrix_root().join("home/.local/share"))
        .env("MOFTP_SYSTEM_RC", matrix_root().join("nonexistent-rc.conf"))
        .env("SSH_CONFIG", ssh_config)
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("LFTP_PASSWORD")
        .env_remove("MOFTP_PASSWORD")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .arg("-c")
        .arg(script);
    let out = cmd.output().expect("spawn moftp with SSH_CONFIG");
    CmdOut {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

#[test]
fn b2_ssh_config_and_b3_auto_confirm() {
    if !require_servers() {
        return;
    }
    let env = matrix_env();
    let port = port_of(&env, "S6").expect("S6 port");
    let user = env_var(&env, "MOFTP_TEST_SFTP_USER").expect("S6 user");
    let key = env_var(&env, "MOFTP_TEST_SSH_KEY").expect("S6 client key");
    let dir = matrix_root()
        .join("out")
        .join(format!("b2_b3_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let matrix_kh = std::path::PathBuf::from(env_var(&env, "MOFTP_TEST_HOME").unwrap())
        .join(".ssh/known_hosts");
    let kh_b2 = dir.join("known_hosts_b2");
    std::fs::copy(&matrix_kh, &kh_b2).unwrap();

    let make_config = |name: &str, known_hosts: &Path, strict: &str| -> PathBuf {
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!(
                "Host sftpalias !sftpbad\n\
                 \x20 HostName 127.0.0.1\n\
                 \x20 Port {port}\n\
                 \x20 User {user}\n\
                 \x20 IdentityFile {key}\n\
                 \x20 IdentitiesOnly yes\n\
                 \x20 UserKnownHostsFile {}\n\
                 \x20 StrictHostKeyChecking {strict}\n",
                known_hosts.display()
            ),
        )
        .unwrap();
        path
    };
    let config_b2 = make_config("config_b2", &kh_b2, "yes");

    // B2: alias resolves HostName / Port / User / IdentityFile / known_hosts.
    let res = run_moftp_with_ssh_config(
        &env,
        "set cmd:fail-exit yes; open sftp://sftpalias; ls; exit 0",
        &config_b2,
    );
    assert_ok(&res, "B2 ssh_config alias open");
    assert!(
        res.stdout.contains("README.txt"),
        "B2: expected fixture listing: {}",
        res.stdout
    );

    // B2 priority: explicit CLI -p/-u overrides config Port/User.
    let res = run_moftp_with_ssh_config(
        &env,
        "set cmd:fail-exit yes; open -p 1 -u nobody sftp://sftpalias; exit 0",
        &config_b2,
    );
    assert!(
        !res.ok(),
        "B2: explicit CLI -p/-u must override ssh_config (got code 0)"
    );

    // B3: empty known_hosts + auto-confirm learns the key.
    let kh_b3 = dir.join("known_hosts_b3");
    let config_learn = make_config("config_b3_learn", &kh_b3, "no");
    let res = run_moftp_with_ssh_config(
        &env,
        "set cmd:fail-exit yes; set sftp:auto-confirm yes; \
         open sftp://sftpalias; ls; exit 0",
        &config_learn,
    );
    assert_ok(&res, "B3 auto-confirm first connect");
    let learned = std::fs::read_to_string(&kh_b3).expect("B3 learned known_hosts");
    assert!(
        learned.starts_with(&format!("[127.0.0.1]:{port} ssh-ed25519 ")),
        "B3: expected bracketed host:port entry, got {learned:?}"
    );
    assert_eq!(learned.lines().count(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&kh_b3).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "B3: known_hosts must be 0600");
    }

    // B3: second connection succeeds with verification enabled (no auto-confirm).
    let config_strict = make_config("config_b3_strict", &kh_b3, "yes");
    let res = run_moftp_with_ssh_config(
        &env,
        "set cmd:fail-exit yes; set sftp:auto-confirm no; \
         set ssl:verify-certificate yes; open sftp://sftpalias; ls; exit 0",
        &config_strict,
    );
    assert_ok(&res, "B3 second connect without auto-confirm");

    // B3: mismatched key for the same host:port must be rejected even with auto-confirm.
    let wrong_key = "AAAAC3NzaC1lZDI1NTE5AAAAINdOU8LLIeuPmyRj7xSbKSj0m32scPHHhZLAwEXnf0j+";
    std::fs::write(
        &kh_b3,
        format!("[127.0.0.1]:{port} ssh-ed25519 {wrong_key}\n"),
    )
    .unwrap();
    let res = run_moftp_with_ssh_config(
        &env,
        "set cmd:fail-exit yes; set sftp:auto-confirm yes; open sftp://sftpalias; exit 0",
        &config_strict,
    );
    assert!(
        !res.ok() && (res.combined().contains("mismatch") || res.combined().contains("changed")),
        "B3: mismatched host key must be rejected:\n{}",
        res.combined()
    );
    println!("B2/B3 SSH config + auto-confirm real-server checks: PASS");
}
