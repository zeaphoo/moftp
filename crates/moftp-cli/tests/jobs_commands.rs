//! Job control, per-site queues and scheduling commands (WBS T7, SPEC §4.2/§6).

mod common;

use common::{assert_ok, code, has_temp_files, stderr, stdout, Fixture};

#[test]
fn jobs_wait_fg_and_kill_exit_codes() {
    let out = Fixture::new().run("echo bg-one &; jobs -l; wait; fg 1; jobs 1");
    assert_ok(&out);
    let s = stdout(&out);
    // The background job may already be Running or Done before `jobs -l` runs.
    assert!(
        s.lines()
            .any(|l| l.starts_with("[1] ") && l.contains("echo bg-one")),
        "{s}"
    );
    assert!(s.contains("bg-one"), "{s}");
    assert!(s.contains("[1] Done echo bg-one"), "{s}");
    // kill with no active job fails with exit 1.
    let out = Fixture::new().run("echo bg-one &; wait; kill 1");
    assert_eq!(code(&out), 1);
    assert!(
        stderr(&out).contains("no matching active job"),
        "{}",
        stderr(&out)
    );

    let fx = Fixture::new();
    let out = fx.run("wait 999");
    assert_eq!(code(&out), 1);
    assert!(stderr(&out).contains("no job with id 999"));

    let out = fx.run("kill 999");
    assert_eq!(code(&out), 1);

    let out = fx.run("sleep 5 &; jobs; kill all; jobs; wait");
    assert_eq!(code(&out), 130, "stderr={}", stderr(&out));
    let s = stdout(&out);
    assert!(s.contains("[1] Stopped sleep 5"), "{s}");
    assert!(has_temp_files(fx.root.path()).is_empty());
}

#[test]
fn queue_status_insert_delete_move_and_captured_cwd() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let local = fx.dir("local");
    let other = fx.dir("other");
    std::fs::write(remote.join("a.txt"), b"A").unwrap();
    std::fs::write(remote.join("b.txt"), b"B").unwrap();
    std::fs::write(remote.join("c.txt"), b"C").unwrap();

    let script = format!(
        "{}lcd {}; stop; \
         queue echo ONE; queue echo THREE; queue -n 2 echo TWO; queue; \
         queue -d 2; queue; queue -m 2 1; queue; \
         queue get a.txt -o captured.txt; \
         lcd {}; start; wait; jobs; queue",
        fx.open(&remote),
        local.display(),
        other.display()
    );
    let out = fx.run(&script);
    assert_ok(&out);
    let s = stdout(&out);
    assert!(s.contains("queue for file://"), "{s}");
    assert!(
        s.contains("[1] echo ONE") && s.contains("[2] echo TWO"),
        "{s}"
    );
    assert_eq!(std::fs::read(local.join("captured.txt")).unwrap(), b"A");
    assert!(
        !other.join("captured.txt").exists(),
        "cwd was not captured at submit"
    );
    assert!(s.contains("0 items"), "{s}");
}

#[test]
fn at_repeat_bg_and_kill() {
    let fx = Fixture::new();
    let out = fx.run("at now -- echo AT_RAN; wait; jobs");
    assert_ok(&out);
    assert!(stdout(&out).contains("AT_RAN"), "{}", stdout(&out));
    assert!(stdout(&out).contains("[1] Done at now"), "{}", stdout(&out));

    let out = fx.run("bg echo FROM_BG; wait; jobs");
    assert_ok(&out);
    assert!(stdout(&out).contains("FROM_BG"), "{}", stdout(&out));

    let out = fx.run("repeat -d 0.01 0.05 echo REP; sleep 0.14; kill all; jobs");
    assert_ok(&out);
    let s = stdout(&out);
    assert!(s.matches("REP").count() >= 2, "{s}");
    assert!(s.contains("[1] Stopped repeat"), "{s}");
}

#[test]
fn captured_session_slot_is_not_changed_by_later_slot_switch() {
    let fx = Fixture::new();
    let first = fx.dir("first");
    let second = fx.dir("second");
    std::fs::write(first.join("marker.txt"), b"FIRST").unwrap();
    std::fs::write(second.join("marker.txt"), b"SECOND").unwrap();

    let script = format!(
        "open file://{}; open file://{}; slot 0; \
         queue stop; queue get marker.txt -o marker.txt; \
         slot 1; start; wait; lpwd",
        first.display(),
        second.display()
    );
    let out = fx.run(&script);
    assert_ok(&out);
    assert_eq!(std::fs::read(first.join("marker.txt")).unwrap(), b"FIRST");
    assert_eq!(std::fs::read(second.join("marker.txt")).unwrap(), b"SECOND");
}
