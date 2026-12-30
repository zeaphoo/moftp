//! B1 (P2 `set` variables), B4 (`exit bg` / `exit kill` / stopped queue
//! auto-start) and B5 (`at` / `repeat`) end-to-end CLI tests.

mod common;

use common::{assert_ok, code, stderr, stdout, Fixture};
use std::time::{Duration, SystemTime};

#[test]
fn at_finish_and_at_queue_finish_hooks() {
    let fx = Fixture::new();
    let out = fx.run(
        "set cmd:at-finish \"echo FINISHED_HOOK\"; \
         echo BODY &; wait; \
         echo BODY2 &; wait",
    );
    assert_ok(&out);
    assert_eq!(
        stdout(&out).matches("FINISHED_HOOK").count(),
        2,
        "{}",
        stdout(&out)
    );

    let out = fx.run(
        "set cmd:at-queue-finish \"echo QUEUE_DONE_HOOK\"; \
         queue echo Q1; queue echo Q2; wait; queue",
    );
    assert_ok(&out);
    assert!(stdout(&out).contains("QUEUE_DONE_HOOK"), "{}", stdout(&out));
    assert!(stdout(&out).contains("0 items"), "{}", stdout(&out));
}

#[test]
fn at_exit_and_terminate_hooks_and_recursion_guard() {
    let fx = Fixture::new();
    let out = fx.run(
        "set cmd:at-exit \"echo AT_EXIT\"; \
         set cmd:at-exit-fg \"echo AT_EXIT_FG\"; \
         set cmd:at-terminate \"echo AT_TERMINATE\"; \
         exit 0",
    );
    assert_ok(&out);
    let s = stdout(&out);
    assert!(s.contains("AT_EXIT"), "{s}");
    assert!(s.contains("AT_EXIT_FG"), "{s}");
    assert!(s.contains("AT_TERMINATE"), "{s}");

    // A hook that itself calls `exit` must not recurse forever.
    let out = fx.run("set cmd:at-exit \"echo ONCE; exit 0\"; exit 0");
    assert_ok(&out);
    assert_eq!(stdout(&out).matches("ONCE").count(), 1, "{}", stdout(&out));
}

#[test]
fn at_background_and_exit_bg_hooks() {
    let fx = Fixture::new();
    let marker = fx.root.path().join("bg_marker");
    let script = format!(
        "set cmd:at-background \"echo AT_BACKGROUND\"; \
         set cmd:at-exit-bg \"echo AT_EXIT_BG\"; \
         set cmd:at-exit-fg \"echo AT_EXIT_FG\"; \
         set cmd:at-terminate \"echo AT_TERMINATE_BG\"; \
         bg \"echo DONE > {}\"; exit bg",
        marker.display()
    );
    let out = fx.run(&script);
    assert_ok(&out);
    let s = stdout(&out);
    assert!(s.contains("AT_BACKGROUND"), "{s}");
    assert!(s.contains("AT_EXIT_BG"), "{s}");
    assert!(s.contains("AT_TERMINATE_BG"), "{s}");
    assert!(!s.contains("AT_EXIT_FG"), "{s}");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "DONE\n");
}

#[test]
fn xfer_clobber_auto_rename_and_backup_download() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let local = fx.dir("local");
    std::fs::write(remote.join("src.txt"), b"NEW_SOURCE").unwrap();
    let target = local.join("dst.txt");
    std::fs::write(&target, b"OLD_DST").unwrap();

    // clobber=no refuses to overwrite.
    let out = fx.run(&format!(
        "{}lcd {}; set xfer:clobber no; get src.txt -o dst.txt",
        fx.open(&remote),
        local.display()
    ));
    assert_eq!(code(&out), 1, "{}", stderr(&out));
    assert!(
        stderr(&out).contains("clobber=no") || stderr(&out).contains("not overwriting"),
        "{}",
        stderr(&out)
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"OLD_DST");

    // auto-rename=yes writes to dst.txt.1 without touching dst.txt.
    let out = fx.run(&format!(
        "{}lcd {}; set xfer:clobber no; set xfer:auto-rename yes; get src.txt -o dst.txt",
        fx.open(&remote),
        local.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(&target).unwrap(), b"OLD_DST");
    assert_eq!(
        std::fs::read(local.join("dst.txt.1")).unwrap(),
        b"NEW_SOURCE"
    );

    // make-backup with keep-backup=yes preserves the original under suffix.
    let out = fx.run(&format!(
        "{}lcd {}; set xfer:make-backup yes; set xfer:keep-backup yes; \
         set xfer:backup-suffix .bak; get src.txt -o dst.txt",
        fx.open(&remote),
        local.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(&target).unwrap(), b"NEW_SOURCE");
    assert_eq!(
        std::fs::read(local.join("dst.txt.bak")).unwrap(),
        b"OLD_DST"
    );

    // keep-backup=no deletes the backup after a successful overwrite.
    std::fs::remove_file(local.join("dst.txt.bak")).unwrap();
    std::fs::write(&target, b"OLD_DST").unwrap();
    let out = fx.run(&format!(
        "{}lcd {}; set xfer:make-backup yes; set xfer:keep-backup no; \
         set xfer:backup-suffix .bak; get src.txt -o dst.txt",
        fx.open(&remote),
        local.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(&target).unwrap(), b"NEW_SOURCE");
    assert!(!local.join("dst.txt.bak").exists());

    // Default behavior is unchanged: clobber overwrites silently (`-e` skips resume).
    std::fs::write(&target, b"OLD_DST").unwrap();
    let out = fx.run(&format!(
        "{}lcd {}; get -e src.txt -o dst.txt",
        fx.open(&remote),
        local.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(&target).unwrap(), b"NEW_SOURCE");
}

#[test]
fn xfer_clobber_auto_rename_and_backup_upload() {
    let fx = Fixture::new();
    let local = fx.dir("local");
    let remote = fx.dir("remote");
    std::fs::write(local.join("up.txt"), b"UPLOAD").unwrap();
    std::fs::write(remote.join("up.txt"), b"REMOTE_OLD").unwrap();

    let out = fx.run(&format!(
        "{}lcd {}; set xfer:clobber no; put up.txt",
        fx.open(&remote),
        local.display()
    ));
    assert_eq!(code(&out), 1);
    assert_eq!(std::fs::read(remote.join("up.txt")).unwrap(), b"REMOTE_OLD");

    let out = fx.run(&format!(
        "{}lcd {}; set xfer:auto-rename yes; put up.txt",
        fx.open(&remote),
        local.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(remote.join("up.txt.1")).unwrap(), b"UPLOAD");
    assert_eq!(std::fs::read(remote.join("up.txt")).unwrap(), b"REMOTE_OLD");

    let out = fx.run(&format!(
        "{}lcd {}; set xfer:make-backup yes; set xfer:keep-backup yes; \
         set xfer:backup-suffix .bak; put up.txt",
        fx.open(&remote),
        local.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(remote.join("up.txt")).unwrap(), b"UPLOAD");
    assert_eq!(
        std::fs::read(remote.join("up.txt.bak")).unwrap(),
        b"REMOTE_OLD"
    );
}

#[test]
fn net_limit_max_and_limit_total_max() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let local = fx.dir("local");
    std::fs::write(remote.join("big.bin"), vec![0x42u8; 1024]).unwrap();
    let open = fx.open(&remote);

    // Session quota too small for the file: abort with a clear error.
    let out = fx.run(&format!(
        "{open}lcd {}; set net:limit-max 10; get big.bin",
        local.display()
    ));
    assert_eq!(code(&out), 1);
    assert!(stderr(&out).contains("net:limit-max"), "{}", stderr(&out));
    assert!(!local.join("big.bin").exists());

    // Global quota allows the first 1024-byte file but rejects the second.
    let out = fx.run(&format!(
        "{open}lcd {}; set net:limit-total-max 1500; \
         get big.bin; get big.bin -o second.bin",
        local.display()
    ));
    assert_eq!(code(&out), 1);
    assert!(
        stderr(&out).contains("net:limit-total-max"),
        "{}",
        stderr(&out)
    );
    assert_eq!(local.join("big.bin").metadata().unwrap().len(), 1024);
    assert!(!local.join("second.bin").exists());
}

#[test]
fn exit_bg_continues_and_exit_kill_cancels() {
    let fx = Fixture::new();
    let marker = fx.root.path().join("bg_job_done");
    let script = format!(
        "bg \"sleep 0.1; echo OK > {}\"; exit bg 0",
        marker.display()
    );
    let out = fx.run(&script);
    assert_ok(&out);
    assert_eq!(std::fs::read_to_string(&marker).unwrap_or_default(), "OK\n");

    // exit kill cancels a long-running background job promptly.
    let start = std::time::Instant::now();
    let out = fx.run("sleep 30 &; exit kill 0");
    assert_ok(&out);
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "exit kill waited {:?}",
        start.elapsed()
    );
}

#[test]
fn stopped_queue_auto_starts_on_exit() {
    let fx = Fixture::new();
    let out = fx.run("stop; queue echo AUTOSTARTED_QUEUE; exit");
    assert_ok(&out);
    assert!(
        stdout(&out).contains("AUTOSTARTED_QUEUE"),
        "{}",
        stdout(&out)
    );

    // Explicit `exit kill` must NOT start stopped queues.
    let out = fx.run("stop; queue echo SHOULD_NOT_RUN; exit kill");
    assert_ok(&out);
    assert!(!stdout(&out).contains("SHOULD_NOT_RUN"), "{}", stdout(&out));
}

#[test]
fn at_time_expressions_and_file_mtime() {
    let fx = Fixture::new();
    let out = fx.run(
        "at week ago -- echo AT_WEEK_AGO; \
         at yesterday -- echo AT_YESTERDAY; \
         at today -- echo AT_TODAY; \
         at now-5m -- echo AT_NOW_MINUS; \
         wait",
    );
    assert_ok(&out);
    let s = stdout(&out);
    for expected in ["AT_WEEK_AGO", "AT_YESTERDAY", "AT_TODAY", "AT_NOW_MINUS"] {
        assert!(s.contains(expected), "missing {expected} in {s}");
    }

    // File mtime in the past executes immediately; future mtime waits.
    let past = fx.root.path().join("past_marker");
    std::fs::write(&past, b"x").unwrap();
    let past_time = SystemTime::now() - Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(&past)
        .unwrap()
        .set_modified(past_time)
        .unwrap();
    let out = fx.run(&format!(
        "at {} -- echo AT_FILE_MTIME; wait",
        past.display()
    ));
    assert_ok(&out);
    assert!(stdout(&out).contains("AT_FILE_MTIME"), "{}", stdout(&out));
}

#[test]
fn repeat_count_limit_and_initial_delay() {
    let fx = Fixture::new();
    let out = fx.run("repeat -c 3 -d 0.01 0.01 echo TICK; wait; jobs");
    assert_ok(&out);
    let s = stdout(&out);
    assert_eq!(s.lines().filter(|l| *l == "TICK").count(), 3, "{s}");
    assert!(s.contains("[1] Done repeat"), "{s}");

    // Bounded repeat can still be killed early and becomes Stopped.
    let out = fx.run("repeat -c 100 -d 0.01 0.02 echo KILLABLE; sleep 0.06; kill all; jobs");
    assert_ok(&out);
    let s = stdout(&out);
    assert!(s.matches("KILLABLE").count() < 100, "{s}");
    assert!(s.contains("Stopped repeat"), "{s}");
}
