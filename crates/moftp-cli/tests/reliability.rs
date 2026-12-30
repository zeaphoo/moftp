//! T11.1–T11.4: error classification, charset handling, logging/redaction and
//! signal + temporary-file cleanup.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{assert_ok, code, stderr, stdout, Fixture};

#[test]
fn debug_levels_and_file_log_redacts_passwords() {
    let fx = Fixture::new();
    let log = fx.root.path().join("moftp-debug.log");
    let out = fx.run(&format!(
        "set log:enabled yes; set log:file {}; set log:level 9; \
         debug 0; debug 1; debug 2; debug 3; debug; \
         open ftp://alice:topsecret@127.0.0.1:1; debug off; debug",
        log.display()
    ));
    assert_eq!(code(&out), 0, "stderr={}", stderr(&out));
    assert!(stdout(&out).contains('3'));
    assert!(stdout(&out).trim().ends_with('0'), "{}", stdout(&out));

    let text = std::fs::read_to_string(&log).expect("log file must exist");
    assert!(
        text.contains("opening ftp://alice:***@127.0.0.1:1"),
        "{text}"
    );
    assert!(
        !text.contains("topsecret"),
        "password leaked to log: {text}"
    );
    let stderr_text = stderr(&out);
    assert!(
        !stderr_text.contains("topsecret"),
        "password leaked to stderr: {stderr_text}"
    );

    // A second run appends instead of truncating.
    let out = fx.run(&format!(
        "set log:enabled yes; set log:file {}; debug 3; debug 0",
        log.display()
    ));
    assert_ok(&out);
    assert!(std::fs::read_to_string(&log).unwrap().lines().count() > text.lines().count());

    let out = fx.run("debug 4");
    assert_eq!(code(&out), 2);
}

#[test]
fn charset_settings_gbk_and_lossy_fallback() {
    let fx = Fixture::new();
    let out = fx.run(
        "set ftp:charset GBK; set sftp:charset Shift_JIS; set file:charset GB18030; \
         set cmd:encoding GBK; set ftp:charset; set sftp:charset; set file:charset; \
         set cmd:encoding",
    );
    assert_ok(&out);
    let s = stdout(&out);
    assert!(s.contains("set ftp:charset GBK"), "{s}");
    assert!(s.contains("set sftp:charset Shift_JIS"), "{s}");
    assert!(s.contains("set file:charset GB18030"), "{s}");
    assert!(s.contains("set cmd:encoding GBK"), "{s}");

    // GBK round-trip and invalid byte sequences degrade lossily without panic.
    let bytes = moftp::encoding::encode_filename("中文-测试.txt", "GBK");
    assert_eq!(
        moftp::encoding::decode_filename(&bytes, "GBK"),
        "中文-测试.txt"
    );
    assert_ne!(
        moftp::encoding::decode_filename(&bytes, "UTF-8"),
        "中文-测试.txt"
    );
    let _ = moftp::encoding::decode_filename(&[0xff, 0xfe, 0x80], "GBK");
    let _ = moftp::encoding::decode_filename(&[0xff, 0xfe], "unknown-codec");
    let _ = moftp::encoding::to_stdout_utf8(&bytes, "UTF-8");

    // `cmd:encoding` from rc decodes non-UTF-8 GBK argv bytes into UTF-8 stdout.
    let rc = fx.home.join(".moftrc");
    std::fs::write(&rc, "set cmd:encoding GBK\n").unwrap();
    let gbk_arg = moftp::encoding::encode_filename("中文参数", "GBK");
    #[cfg(unix)]
    let raw_arg = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(gbk_arg)
    };
    #[cfg(not(unix))]
    let raw_arg = std::ffi::OsString::from("中文参数");

    let out = Command::new(env!("CARGO_BIN_EXE_moftp"))
        .arg("-c")
        .arg("echo hello")
        .env("HOME", &fx.home)
        .env("XDG_CONFIG_HOME", &fx.xdg_config)
        .env("XDG_DATA_HOME", &fx.xdg_data)
        .env("MOFTP_SYSTEM_RC", &fx.system_rc)
        .output()
        .unwrap();
    assert_ok(&out);

    // Spawn with a GBK-encoded positional argument (no UTF-8 panic) and read
    // back the `cmd:encoding`-decoded command string via `cmd:trace`.
    let mut child = Command::new(env!("CARGO_BIN_EXE_moftp"))
        .arg("-c")
        .arg(raw_arg)
        .env("HOME", &fx.home)
        .env("XDG_CONFIG_HOME", &fx.xdg_config)
        .env("XDG_DATA_HOME", &fx.xdg_data)
        .env("MOFTP_SYSTEM_RC", &fx.system_rc)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let err_text = {
        let mut err = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        err
    };
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(2)); // unknown command, but no panic
    assert!(err_text.contains("中文参数"), "stderr={err_text}");
}

#[test]
fn retry_settings_are_accepted_and_exposed() {
    let fx = Fixture::new();
    let out = fx.run(
        "set net:max-retries 3; set net:reconnect-interval-base 1; \
         set net:reconnect-interval-multiplier 2; set net:reconnect-interval-max 10; \
         set net:max-retries; set net:reconnect-interval-base",
    );
    assert_ok(&out);
    let s = stdout(&out);
    assert!(s.contains("set net:max-retries 3"), "{s}");
    assert!(s.contains("set net:reconnect-interval-base 1"), "{s}");
}

#[test]
fn cleanup_temp_files_helper_removes_leftovers() {
    let dir = std::env::temp_dir().join(format!("moftp-rel-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".moftp-tmp-1-1"), b"tmp").unwrap();
    std::fs::write(dir.join(".moftp-part-1-0"), b"part").unwrap();
    std::fs::write(dir.join("x.lftp-pget-status.tmp"), b"tmp").unwrap();
    std::fs::write(dir.join("x.lftp-pget-status"), b"status").unwrap();
    std::fs::write(dir.join("keep.txt"), b"keep").unwrap();
    let removed = moftp::commands::cleanup_temp_files(std::slice::from_ref(&dir));
    assert_eq!(removed, 3, "removed={removed}");
    assert!(!dir.join(".moftp-tmp-1-1").exists());
    assert!(!dir.join(".moftp-part-1-0").exists());
    assert!(!dir.join("x.lftp-pget-status.tmp").exists());
    assert!(dir.join("x.lftp-pget-status").exists());
    assert!(dir.join("keep.txt").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

fn wait_for_temp_file(dir: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !common::has_temp_files(dir).is_empty() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[cfg(unix)]
#[test]
fn sigint_in_script_mode_exits_130_and_cleans_temp_files() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let local = fx.dir("local");
    let payload = vec![0u8; 256 * 1024];
    std::fs::write(remote.join("big.bin"), &payload).unwrap();

    let child = fx.spawn(&format!(
        "{}set net:limit-rate 4096; get big.bin -o {}/out.bin",
        fx.open(&remote),
        local.display()
    ));
    assert!(
        wait_for_temp_file(&local),
        "transfer temp file never appeared"
    );
    common::send_signal(child.id(), "INT");
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        code(&out),
        130,
        "stdout={}\nstderr={}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        common::has_temp_files(&local).is_empty(),
        "temp files left after SIGINT: {:?}",
        common::has_temp_files(&local)
    );
}

#[cfg(unix)]
#[test]
fn sigterm_exits_143_and_cleans_temp_files() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let local = fx.dir("local");
    std::fs::write(remote.join("big.bin"), vec![0u8; 256 * 1024]).unwrap();

    let child = fx.spawn(&format!(
        "{}set net:limit-rate 4096; get big.bin -o {}/out.bin",
        fx.open(&remote),
        local.display()
    ));
    assert!(
        wait_for_temp_file(&local),
        "transfer temp file never appeared"
    );
    common::send_signal(child.id(), "TERM");
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        code(&out),
        143,
        "stdout={}\nstderr={}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        common::has_temp_files(&local).is_empty(),
        "temp files left after SIGTERM: {:?}",
        common::has_temp_files(&local)
    );
}

#[cfg(unix)]
#[test]
fn sigint_in_repl_does_not_terminate_process() {
    let fx = Fixture::new();
    let mut child = Command::new(env!("CARGO_BIN_EXE_moftp"))
        .arg("--norc")
        .env("HOME", &fx.home)
        .env("XDG_CONFIG_HOME", &fx.xdg_config)
        .env("XDG_DATA_HOME", &fx.xdg_data)
        .env("MOFTP_SYSTEM_RC", &fx.system_rc)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdout_reader = BufReader::new(child.stdout.take().unwrap());
    let mut banner = String::new();
    stdout_reader.read_line(&mut banner).unwrap();
    assert!(banner.contains("moftp"), "banner={banner}");

    common::send_signal(child.id(), "INT");
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        child.try_wait().unwrap().is_none(),
        "SIGINT during REPL input must not terminate the process"
    );

    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"echo alive\n").unwrap();
    stdin.flush().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    stdin.write_all(b"exit 0\n").unwrap();
    stdin.flush().unwrap();
    drop(stdin);

    let mut rest = String::new();
    stdout_reader.read_to_string(&mut rest).unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    assert!(rest.contains("alive"), "stdout={rest}");
}
