//! End-to-end transfer and mirror commands (WBS T4–T6, T11.1) using LocalFs
//! `file://` URLs and registered commands via `-c` scripts.

mod common;

use common::{assert_ok, code, deterministic_data, has_temp_files, stderr, stdout, Fixture};

#[test]
fn get_get1_reget_and_resume() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let local = fx.dir("local");
    let payload = b"hello world of moftp";
    std::fs::write(remote.join("a.txt"), payload).unwrap();

    // lftp option order: `-o` after the remote filename.
    let out = fx.run(&format!(
        "{}get a.txt -o {}/a.txt; get a.txt -o {}/a.txt; reget a.txt -o {}/a.txt; \
         get1 a.txt -o {}/one.txt",
        fx.open(&remote),
        local.display(),
        local.display(),
        local.display(),
        local.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(local.join("a.txt")).unwrap(), payload);
    assert_eq!(std::fs::read(local.join("one.txt")).unwrap(), payload);
    assert_eq!(
        stdout(&out).matches("already downloaded").count(),
        2,
        "stdout={}",
        stdout(&out)
    );
    assert!(has_temp_files(&local).is_empty());

    // Partial local file + `-c` resumes cleanly.
    let part = local.join("part.txt");
    std::fs::write(&part, &payload[..7]).unwrap();
    let out = fx.run(&format!(
        "{}set net:max-retries 2; get -c a.txt -o {}",
        fx.open(&remote),
        part.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(&part).unwrap(), payload);
    assert!(has_temp_files(&local).is_empty());
}

#[test]
fn put_reput_and_resume() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let local = fx.dir("local");
    let payload = deterministic_data(64 * 1024);
    let src = local.join("payload.bin");
    std::fs::write(&src, &payload).unwrap();

    let out = fx.run(&format!(
        "{}put {} -o remote.bin; put -c {} -o remote.bin; reput {} -o remote.bin",
        fx.open(&remote),
        src.display(),
        src.display(),
        src.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(remote.join("remote.bin")).unwrap(), payload);
    assert_eq!(
        stdout(&out).matches("already uploaded").count(),
        2,
        "stdout={}",
        stdout(&out)
    );

    // Pre-truncate remote to half and resume with `reput -c`.
    std::fs::write(remote.join("resume.bin"), &payload[..32 * 1024]).unwrap();
    let out = fx.run(&format!(
        "{}reput -c {} -o resume.bin",
        fx.open(&remote),
        src.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(remote.join("resume.bin")).unwrap(), payload);

    // `-E` removes local source after a verified upload; `-e` erases target.
    let ephemeral = local.join("ephemeral.bin");
    std::fs::write(&ephemeral, b"move me").unwrap();
    let out = fx.run(&format!(
        "{}put -E {} -o moved.bin; size moved.bin",
        fx.open(&remote),
        ephemeral.display()
    ));
    assert_ok(&out);
    assert!(!ephemeral.exists());
    assert_eq!(std::fs::read(remote.join("moved.bin")).unwrap(), b"move me");
    std::fs::write(local.join("erase.bin"), b"replace").unwrap();
    let out = fx.run(&format!(
        "{}put -e {} -o moved.bin",
        fx.open(&remote),
        local.join("erase.bin").display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(remote.join("moved.bin")).unwrap(), b"replace");
}

#[test]
fn multi_file_o_pairing_and_regions() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let local = fx.dir("local");
    std::fs::write(remote.join("a.txt"), b"abcdef").unwrap();
    std::fs::write(remote.join("b.txt"), b"123456").unwrap();

    let out = fx.run(&format!(
        "{}get a.txt -o {}/x.txt b.txt -o {}/y.txt",
        fx.open(&remote),
        local.display(),
        local.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(local.join("x.txt")).unwrap(), b"abcdef");
    assert_eq!(std::fs::read(local.join("y.txt")).unwrap(), b"123456");

    // `--source-region=1-4` writes "bcd" at offset 2 of the local target.
    let region = local.join("region.bin");
    std::fs::write(&region, b"__XYZ__").unwrap();
    let out = fx.run(&format!(
        "{}get --source-region=1-4 --target-position=2 a.txt -o {}",
        fx.open(&remote),
        region.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(&region).unwrap(), b"__bcd__");
}

#[test]
fn mget_mput_globs_parallel_and_dirs() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let local = fx.dir("local");
    std::fs::create_dir_all(remote.join("sub")).unwrap();
    std::fs::write(remote.join("c.txt"), b"C").unwrap();
    std::fs::write(remote.join("d.log"), b"LOG").unwrap();
    std::fs::write(remote.join("sub/a.txt"), b"A").unwrap();
    std::fs::write(remote.join("sub/b.txt"), b"B").unwrap();

    let out = fx.run(&format!(
        "{}mget -d -P 2 -O {} *.txt sub/*.txt",
        fx.open(&remote),
        local.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(local.join("c.txt")).unwrap(), b"C");
    assert_eq!(std::fs::read(local.join("sub/a.txt")).unwrap(), b"A");
    assert!(!local.join("d.log").exists());

    let up = fx.dir("up");
    std::fs::write(up.join("u1.txt"), b"U1").unwrap();
    std::fs::create_dir_all(up.join("inner")).unwrap();
    std::fs::write(up.join("inner/u2.txt"), b"U2").unwrap();
    let out = fx.run(&format!(
        "{}lcd {}; mput -d -P 2 -O upload *.txt inner/*.txt",
        fx.open(&remote),
        up.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(remote.join("upload/u1.txt")).unwrap(), b"U1");
    assert_eq!(
        std::fs::read(remote.join("upload/inner/u2.txt")).unwrap(),
        b"U2"
    );
}

#[test]
fn pget_n4_and_degradation_warning() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let local = fx.dir("local");
    let payload = deterministic_data(128 * 1024);
    std::fs::write(remote.join("big.bin"), &payload).unwrap();

    let out = fx.run(&format!(
        "{}set pget:default-n 4; pget -n 4 big.bin -o {}/big.bin",
        fx.open(&remote),
        local.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(local.join("big.bin")).unwrap(), payload);
    assert!(
        has_temp_files(&local).is_empty(),
        "leftover pget files: {:?}",
        has_temp_files(&local)
    );

    // ASCII mode forces single-connection degradation with a warning.
    let out = fx.run(&format!(
        "{}pget -n 4 -a big.bin -o {}/ascii.bin",
        fx.open(&remote),
        local.display()
    ));
    assert_ok(&out);
    assert!(stderr(&out).contains("degraded"), "stderr={}", stderr(&out));
    assert_eq!(std::fs::read(local.join("ascii.bin")).unwrap(), payload);
}

#[test]
fn mirror_dry_run_idempotency_delete_on_change_and_upload() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let down = fx.dir("down");
    std::fs::create_dir_all(remote.join("sub")).unwrap();
    std::fs::write(remote.join("a.txt"), b"A").unwrap();
    std::fs::write(remote.join("sub/b.txt"), b"B").unwrap();
    std::fs::write(remote.join("skip.log"), b"LOG").unwrap();

    let dry = format!(
        "{}mirror --dry-run --exclude-glob=*.log {} {}",
        fx.open(&remote),
        remote.display(),
        down.display()
    );
    let out = fx.run(&dry);
    assert_ok(&out);
    let plan = stdout(&out);
    assert!(plan.contains("mkdir -p") && plan.contains("get "), "{plan}");
    assert!(!plan.contains("skip.log"), "{plan}");
    assert_eq!(
        std::fs::read_dir(&down).unwrap().count(),
        0,
        "dry-run modified target"
    );

    let run = format!(
        "{}mirror --exclude-glob=*.log {} {}; mirror --dry-run --exclude-glob=*.log {} {}",
        fx.open(&remote),
        remote.display(),
        down.display(),
        remote.display(),
        down.display()
    );
    let out = fx.run(&run);
    assert_ok(&out);
    assert_eq!(std::fs::read(down.join("a.txt")).unwrap(), b"A");
    assert_eq!(std::fs::read(down.join("sub/b.txt")).unwrap(), b"B");
    assert!(!down.join("skip.log").exists());
    assert!(
        stdout(&out).trim().is_empty(),
        "second dry-run must be empty: {:?}",
        stdout(&out)
    );

    // `mirror --on-change` runs through the shell executor.
    std::fs::write(remote.join("new.txt"), b"NEW").unwrap();
    let out = fx.run(&format!(
        "{}mirror --on-change='echo CHANGED' --delete {} {}",
        fx.open(&remote),
        remote.display(),
        down.display()
    ));
    assert_ok(&out);
    assert!(stdout(&out).contains("CHANGED"), "stdout={}", stdout(&out));
    assert_eq!(std::fs::read(down.join("new.txt")).unwrap(), b"NEW");

    // `--delete` removes target-only files.
    std::fs::write(down.join("stale.txt"), b"STALE").unwrap();
    let out = fx.run(&format!(
        "{}mirror --delete {} {}",
        fx.open(&remote),
        remote.display(),
        down.display()
    ));
    assert_ok(&out);
    assert!(!down.join("stale.txt").exists());

    // `upload` (= mirror -R) protects excluded files from `--delete`.
    let up = fx.dir("up");
    std::fs::write(up.join("fresh.txt"), b"FRESH").unwrap();
    let remote_up = remote.join("up");
    std::fs::create_dir_all(&remote_up).unwrap();
    std::fs::write(remote_up.join("obsolete.txt"), b"OLD").unwrap();
    std::fs::write(remote_up.join("keep.bak"), b"KEEP").unwrap();
    let out = fx.run(&format!(
        "{}upload --delete -X '*.bak' {} up",
        fx.open(&remote),
        up.display()
    ));
    assert_ok(&out);
    assert_eq!(
        std::fs::read(remote_up.join("fresh.txt")).unwrap(),
        b"FRESH"
    );
    assert_eq!(std::fs::read(remote_up.join("keep.bak")).unwrap(), b"KEEP");
    assert!(!remote_up.join("obsolete.txt").exists());

    // `download` alias of mirror.
    let dl = fx.dir("dl");
    let out = fx.run(&format!(
        "{}download {} {}",
        fx.open(&remote),
        remote_up.display(),
        dl.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(dl.join("fresh.txt")).unwrap(), b"FRESH");
}

#[test]
fn mirror_max_errors_and_conflicting_options_exit_nonzero() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let local = fx.dir("local");

    let out = fx.run(&format!(
        "{}mirror --max-errors=1 {} {}",
        fx.open(&remote),
        remote.join("missing").display(),
        local.join("missing").display()
    ));
    assert_eq!(code(&out), 1, "stderr={}", stderr(&out));
    assert!(stderr(&out).contains("aborted"), "stderr={}", stderr(&out));

    let out = fx.run(&format!(
        "{}mirror -c -n {} {}",
        fx.open(&remote),
        remote.display(),
        local.display()
    ));
    assert_eq!(code(&out), 2, "stderr={}", stderr(&out));
    assert!(
        stderr(&out).contains("incompatible"),
        "stderr={}",
        stderr(&out)
    );
}

#[test]
fn transfer_error_exit_codes_and_hints() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let local = fx.dir("local");

    // Missing local file -> fatal exit 1 with classified hint.
    let out = fx.run(&format!(
        "{}put {}/nosuch.txt -o nosuch.txt",
        fx.open(&remote),
        local.display()
    ));
    assert_eq!(code(&out), 1);
    assert!(stderr(&out).contains("路径错误"), "stderr={}", stderr(&out));

    // Unknown command / bad option -> parse error exit 2.
    let out = fx.run(&format!("{}get --bogus-option a.txt", fx.open(&remote)));
    assert_eq!(code(&out), 2, "stderr={}", stderr(&out));

    // Retry settings are accepted and surfaced in the hint on retryable errors.
    let out = fx.run(&format!(
        "{}set net:max-retries 1; set net:reconnect-interval-base 0; \
         open ftp://alice:topsecret@127.0.0.1:1; get a.txt",
        fx.open(&remote)
    ));
    assert_eq!(code(&out), 1, "stderr={}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("retryable") || err.contains("网络错误"),
        "{err}"
    );
    assert!(!err.contains("topsecret"), "password leaked: {err}");
}

#[test]
fn a4_mirror_settings_and_new_options_via_cli() {
    let fx = Fixture::new();
    let remote = fx.dir("remote");
    let local = fx.dir("local");
    std::fs::create_dir_all(remote.join("sub")).unwrap();
    std::fs::write(remote.join("one.txt"), b"one\r\n").unwrap();
    std::fs::write(remote.join("sub/two.txt"), b"two\r\n").unwrap();
    std::fs::write(remote.join("sub/skip.log"), b"log\r\n").unwrap();

    // `mirror:parallel-transfer-count` / `mirror:use-pget-n` settings affect
    // the dry-run command sequence.
    let out = fx.run(&format!(
        "{}set mirror:parallel-transfer-count 3; set mirror:use-pget-n 2; \
         mirror --dry-run -O {} .",
        fx.open(&remote),
        local.display()
    ));
    assert_ok(&out);
    let script = stdout(&out);
    assert_eq!(script.lines().filter(|l| l.starts_with("get ")).count(), 3);
    assert!(script.contains("--use-pget-n=2"), "stdout={script}");

    // -O + --file/--directory with globs + --ascii + --use-cache + --skip-noaccess.
    let out = fx.run(&format!(
        "{}mirror --use-cache --skip-noaccess --ascii --exclude-glob='*.log' -O {} \
         --file='one.txt' --file='*/*.txt'",
        fx.open(&remote),
        local.display()
    ));
    assert_ok(&out);
    assert_eq!(std::fs::read(local.join("one.txt")).unwrap(), b"one\n");
    assert_eq!(std::fs::read(local.join("sub/two.txt")).unwrap(), b"two\n");
    assert!(!local.join("sub/skip.log").exists());

    // mirror:overwrite=yes takes effect without an explicit --overwrite flag.
    let out = fx.run(&format!(
        "{}set mirror:overwrite yes; mirror --dry-run --ascii -O {} .",
        fx.open(&remote),
        local.display()
    ));
    assert_ok(&out);
    assert!(stdout(&out)
        .lines()
        .any(|l| l.starts_with("get ") && !l.contains(" -e")));
}
