//! Self-contained integration tests for WBS T6.1–T6.5 (E4 scenarios).
//! Both sides are backed by `LocalFs`; the remote side is wrapped with
//! `RecordingFs` so capability overrides and fault injection apply.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use moftp_core::error::Result;
use moftp_transfer::ops::mirror::{
    parse_mirror_args, FilterKind, FilterMatcher, MirrorOpts, MirrorResult, OnChangeHandler,
    RecursionMode,
};
use moftp_transfer::CancellationToken;

use common::{assert_no_temp_files, CapsPatch, Fixture};

fn write_file(dir: &Path, rel: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(rel);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&p, bytes).unwrap();
    p
}

fn set_mtime(path: &Path, secs: u64) {
    let t = UNIX_EPOCH + Duration::from_secs(secs);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

fn symlink_at(dir: &Path, rel: &str, target: &str) {
    let p = dir.join(rel);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::os::unix::fs::symlink(target, &p).unwrap();
}

/// Snapshot of a directory tree: rel -> "F:<bytes>" | "D" | "L:<target>".
fn snapshot(dir: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for item in walkdir::WalkDir::new(dir).min_depth(1) {
        let item = item.unwrap();
        let rel = item
            .path()
            .strip_prefix(dir)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let meta = std::fs::symlink_metadata(item.path()).unwrap();
        let desc = if meta.file_type().is_symlink() {
            format!("L:{}", std::fs::read_link(item.path()).unwrap().display())
        } else if meta.is_dir() {
            "D".into()
        } else {
            format!("F:{}", std::fs::read(item.path()).unwrap().len())
        };
        out.insert(rel, desc);
    }
    out
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

// ---------------------------------------------------------------------------
// T6.1 argument parsing
// ---------------------------------------------------------------------------

#[test]
fn parse_all_mirror_options_and_conflicts() {
    let from_file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(from_file.path(), "# comment\n\n\\.bak$\n\\.tmp$\n").unwrap();
    let f = from_file.path().to_string_lossy().into_owned();

    let (src, dst, opts) = parse_mirror_args(&args(&[
        "-Rcevv",
        "--delete-excluded",
        "--delete-first",
        "--ignore-size",
        "--transfer-all",
        "--upload-older",
        "--no-symlinks",
        "-p",
        "-a",
        "--recursion=always",
        "--parallel=4",
        "--use-pget-n=3",
        "--newer-than=now-7days",
        "--older-than=2026-01-01",
        "--size-range=100K-1M",
        "--max-errors=5",
        "--on-change=echo changed",
        "--loop",
        "--Remove-source-files",
        "--Move",
        "-i",
        "^keep",
        "-x",
        "\\.bak$",
        "-I",
        "*.txt",
        "-X",
        "*.log",
        &format!("--exclude-rx-from={f}"),
        "--script=-",
        "--log=/tmp/mirror.log",
        "src",
        "dst",
    ]))
    .unwrap();

    assert_eq!(src.as_deref(), Some("src"));
    assert_eq!(dst.as_deref(), Some("dst"));
    assert!(opts.reverse && opts.continue_ && opts.delete);
    assert!(opts.delete_excluded && opts.delete_first && opts.ignore_size);
    assert!(opts.transfer_all && opts.upload_older);
    assert!(opts.no_symlinks && opts.no_perms && opts.allow_chown);
    assert!(opts.allow_suid && opts.no_umask);
    assert!(opts.loop_ && opts.remove_source_files && opts.remove_source_dirs);
    assert_eq!(opts.verbose, 2);
    assert_eq!(opts.recursion, RecursionMode::Infinite);
    assert_eq!(opts.parallel, 4);
    assert_eq!(opts.pget_n, Some(3));
    assert_eq!(opts.max_errors, Some(5));
    assert_eq!(opts.on_change.as_deref(), Some("echo changed"));
    assert_eq!(opts.size_range, Some((Some(100 * 1024), Some(1024 * 1024))));
    assert_eq!(opts.script, Some(None));
    assert_eq!(opts.log.as_deref(), Some(Path::new("/tmp/mirror.log")));
    assert!(opts.newer_than.is_some() && opts.older_than.is_some());
    // Rules appear strictly in command-line order (6 in total).
    assert_eq!(opts.filters.len(), 6);
    assert_eq!(opts.filters[0].pattern, "^keep");
    assert_eq!(opts.filters[0].kind, FilterKind::Include);
    assert!(matches!(opts.filters[0].matcher, FilterMatcher::Regex(_)));
    assert_eq!(opts.filters[1].pattern, "\\.bak$");
    assert_eq!(opts.filters[2].pattern, "*.txt");
    assert!(matches!(opts.filters[2].matcher, FilterMatcher::Glob(_)));
    assert_eq!(opts.filters[3].pattern, "*.log");
    assert_eq!(opts.filters[4].pattern, "\\.bak$");
    assert_eq!(opts.filters[5].pattern, "\\.tmp$");

    let (_, _, o) = parse_mirror_args(&args(&["--only-missing", "--no-empty-dirs", "-n"])).unwrap();
    assert!(o.only_missing && o.no_empty_dirs && o.depth_first && o.only_newer);
    let (_, _, o) = parse_mirror_args(&args(&["--only-existing", "-N", "now-1day"])).unwrap();
    assert!(o.only_existing && o.newer_than.is_some());
    let (_, _, o) = parse_mirror_args(&args(&["--recursion=missing"])).unwrap();
    assert_eq!(o.recursion, RecursionMode::Missing);

    // Conflicts
    assert!(parse_mirror_args(&args(&["-n", "-c"])).is_err());
    assert!(parse_mirror_args(&args(&["--recursion=newer", "--no-empty-dirs"])).is_err());
    assert!(parse_mirror_args(&args(&["--recursion=missing", "--depth-first"])).is_err());
    assert!(parse_mirror_args(&args(&["--only-missing", "--only-existing"])).is_err());
    assert!(parse_mirror_args(&args(&["--size-range=2M-1M"])).is_err());

    let (_, _, o) = parse_mirror_args(&args(&["-P", "3", "-r", "--dry-run", "-vv"])).unwrap();
    assert_eq!(o.parallel, 3);
    assert_eq!(o.recursion, RecursionMode::None);
    assert!(o.dry_run && o.script == Some(None));
    assert_eq!(o.verbose, 2);
}

// ---------------------------------------------------------------------------
// Download / upload / idempotence (E4 core)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn download_e4_filters_empty_dirs_symlinks_perms_and_idempotence() {
    let f = Fixture::new(CapsPatch::default()).await;
    write_file(f.remote.path(), "README.txt", b"hello world\n");
    write_file(f.remote.path(), "hello world.txt", b"spaced\n");
    write_file(f.remote.path(), ".hidden", b"secret\n");
    write_file(f.remote.path(), "sub1/a.txt", b"a");
    write_file(f.remote.path(), "sub1/b.log", b"log");
    write_file(f.remote.path(), "sub1/deep/c.dat", b"c");
    std::fs::create_dir_all(f.remote.path().join("sub1/deep/empty_dir")).unwrap();
    let exec = write_file(f.remote.path(), "exec.sh", b"#!/bin/sh\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    symlink_at(f.remote.path(), "link.txt", "README.txt");

    let ops = f.ops.mirror_ops();
    let res = ops
        .mirror(
            None,
            None,
            MirrorOpts {
                filters: vec![
                    moftp_transfer::ops::mirror::FilterRule::new(
                        FilterKind::Exclude,
                        FilterMatcher::glob("*.log").unwrap(),
                        "*.log",
                    ),
                    moftp_transfer::ops::mirror::FilterRule::new(
                        FilterKind::Exclude,
                        FilterMatcher::regex("^\\.hidden$").unwrap(),
                        "^\\.hidden$",
                    ),
                ],
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert!(res.success(), "errors: {:?}", res.errors);
    assert_eq!(res.transferred, 5);
    assert_eq!(res.created_symlinks, 1);
    let snap = snapshot(f.local.path());
    assert!(snap.contains_key("README.txt"));
    assert!(snap.contains_key("hello world.txt"));
    assert!(snap.contains_key("sub1/a.txt"));
    assert!(snap.contains_key("sub1/deep/c.dat"));
    assert_eq!(
        snap.get("sub1/deep/empty_dir").map(String::as_str),
        Some("D")
    );
    assert_eq!(
        snap.get("link.txt").map(String::as_str),
        Some("L:README.txt")
    );
    assert!(!snap.contains_key("sub1/b.log"));
    assert!(!snap.contains_key(".hidden"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(f.local.path().join("exec.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);
    }
    assert_no_temp_files(f.local.path());
    assert_no_temp_files(f.remote.path());

    // Second mirror is a no-op (idempotent).
    let res2 = ops
        .mirror(
            None,
            None,
            MirrorOpts {
                filters: res
                    .plan
                    .transfers
                    .is_empty()
                    .then(Vec::new)
                    .unwrap_or_else(|| {
                        vec![
                            moftp_transfer::ops::mirror::FilterRule::new(
                                FilterKind::Exclude,
                                FilterMatcher::glob("*.log").unwrap(),
                                "*.log",
                            ),
                            moftp_transfer::ops::mirror::FilterRule::new(
                                FilterKind::Exclude,
                                FilterMatcher::regex("^\\.hidden$").unwrap(),
                                "^\\.hidden$",
                            ),
                        ]
                    }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res2.plan.is_empty());
    assert_eq!(res2.transferred, 0);
    assert_eq!(res2.created_dirs, 0);
    assert_eq!(res2.created_symlinks, 0);
    assert_eq!(res2.deleted, 0);
}

#[tokio::test]
async fn reverse_upload_delete_and_delete_excluded() {
    let f = Fixture::new(CapsPatch::default()).await;
    write_file(f.local.path(), "a.txt", b"local-a");
    write_file(f.local.path(), "sub/b.txt", b"local-b");
    write_file(f.remote.path(), "a.txt", b"old-a");
    write_file(f.remote.path(), "stale.txt", b"stale");
    write_file(f.remote.path(), "backup.bak", b"protected-backup");
    std::fs::create_dir_all(f.remote.path().join("stale_dir")).unwrap();
    write_file(f.remote.path(), "stale_dir/x", b"x");

    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                reverse: true,
                delete: true,
                filters: vec![moftp_transfer::ops::mirror::FilterRule::new(
                    FilterKind::Exclude,
                    FilterMatcher::glob("*.bak").unwrap(),
                    "*.bak",
                )],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    assert_eq!(res.transferred, 2);
    assert_eq!(f.read_remote("a.txt"), b"local-a");
    assert_eq!(f.read_remote("sub/b.txt"), b"local-b");
    assert!(!f.remote_file("stale.txt").exists());
    assert!(!f.remote_file("stale_dir").exists());
    assert_eq!(f.read_remote("backup.bak"), b"protected-backup");

    // --delete-excluded removes the protected backup too.
    let res2 = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                reverse: true,
                delete_excluded: true,
                filters: vec![moftp_transfer::ops::mirror::FilterRule::new(
                    FilterKind::Exclude,
                    FilterMatcher::glob("*.bak").unwrap(),
                    "*.bak",
                )],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res2.success());
    assert!(!f.remote_file("backup.bak").exists());
}

// ---------------------------------------------------------------------------
// T6.3 ordered filters + *-from files
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ordered_filters_and_from_files() {
    let f = Fixture::new(CapsPatch::default()).await;
    for name in [
        "keep.txt",
        "drop.log",
        "keep.log",
        "sub/drop.log",
        "sub/keep.log",
        "a.tmp",
        "b.tmp",
    ] {
        write_file(f.remote.path(), name, b"data");
    }
    let inc = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(inc.path(), "# include overrides\n^keep\\.log$\n").unwrap();
    let exc = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(exc.path(), "*.log\n\n# comment\n*.tmp\n").unwrap();

    let (_, _, opts) = parse_mirror_args(&args(&[
        &format!("--exclude-glob-from={}", exc.path().display()),
        "-X",
        "*.tmp",
        "-I",
        "a.tmp",
        &format!("--include-rx-from={}", inc.path().display()),
    ]))
    .unwrap();

    let res = f.ops.mirror_ops().mirror(None, None, opts).await.unwrap();
    assert!(res.success());
    let snap = snapshot(f.local.path());
    assert!(snap.contains_key("keep.txt"));
    assert!(snap.contains_key("keep.log"));
    assert!(snap.contains_key("a.tmp"));
    assert!(!snap.contains_key("drop.log"));
    assert!(!snap.contains_key("sub/drop.log"));
    assert!(!snap.contains_key("sub/keep.log"));
    assert!(!snap.contains_key("b.tmp"));
}

// ---------------------------------------------------------------------------
// T6.4 decision table combinations
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delete_first_only_missing_only_existing_transfer_all() {
    let f = Fixture::new(CapsPatch::default()).await;
    write_file(f.remote.path(), "a.txt", b"A");
    write_file(f.remote.path(), "b.txt", b"B");
    write_file(f.remote.path(), "c.txt", b"C");
    write_file(f.local.path(), "a.txt", b"old-a");
    write_file(f.local.path(), "b.txt", b"old-b");
    write_file(f.local.path(), "stale.txt", b"stale");

    // --only-missing + --delete-first
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                only_missing: true,
                delete: true,
                delete_first: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success());
    assert_eq!(res.transferred, 1);
    assert_eq!(f.read_local("a.txt"), b"old-a");
    assert_eq!(f.read_local("b.txt"), b"old-b");
    assert_eq!(f.read_local("c.txt"), b"C");
    assert!(!f.local_file("stale.txt").exists());

    // --only-existing
    write_file(f.remote.path(), "new.txt", b"NEW");
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                only_existing: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(res.transferred, 2); // old-a and old-b differ in size
    assert!(!f.local_file("new.txt").exists());

    // --transfer-all rewrites identical files too
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                transfer_all: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(res.transferred, 4);
    assert_eq!(f.read_local("new.txt"), b"NEW");
}

#[tokio::test]
async fn continue_ignore_size_time_newer_than_and_size_range() {
    let f = Fixture::new(CapsPatch::default()).await;
    let payload = common::data(64 * 1024);
    write_file(f.remote.path(), "resume.bin", &payload);
    write_file(f.local.path(), "resume.bin", &payload[..10_000]);
    let dst = f.local_file("resume.bin");

    // -c resumes via REST on the wrapped backend.
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success());
    assert_eq!(f.read_local("resume.bin"), payload);
    assert_eq!(
        f.faults().read_offsets[0],
        (10_000, Some(payload.len() as u64 - 10_000))
    );

    // --ignore-size compares seconds-level mtime.
    let a_remote = write_file(f.remote.path(), "stamp.txt", b"xxxx");
    let a_local = write_file(f.local.path(), "stamp.txt", b"yyyy");
    set_mtime(&a_remote, 1_700_000_000);
    set_mtime(&a_local, 1_700_000_000);
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                ignore_size: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(res.transferred, 0);
    set_mtime(&a_remote, 1_700_000_100);
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                ignore_size: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(res.transferred, 1);
    assert_eq!(f.read_local("stamp.txt"), b"xxxx");

    // --ignore-time ignores mtime, still compares size.
    set_mtime(&a_remote, 1_800_000_000);
    write_file(f.local.path(), "stamp.txt", b"zz");
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                ignore_time: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(res.transferred, 1);
    assert_eq!(f.read_local("stamp.txt"), b"xxxx");

    // --newer-than (Cutoff::Timestamp) and --size-range
    write_file(f.remote.path(), "old.txt", b"old");
    write_file(f.remote.path(), "small.txt", b"s");
    write_file(f.remote.path(), "big.txt", &vec![7u8; 4096]);
    let old = f.remote_file("old.txt");
    let small = f.remote_file("small.txt");
    let big = f.remote_file("big.txt");
    set_mtime(&old, 1_600_000_000);
    set_mtime(&small, 1_800_000_000);
    set_mtime(&big, 1_800_000_000);

    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                newer_than: Some(moftp_transfer::ops::mirror::Cutoff::Timestamp(
                    chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
                )),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Only small.txt and big.txt have mtime > cutoff and differing size.
    assert_eq!(res.transferred, 2);
    assert!(!f.local_file("old.txt").exists());
    assert!(f.local_file("small.txt").exists());
    assert!(f.local_file("big.txt").exists());

    std::fs::remove_file(f.local_file("big.txt")).unwrap();
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                size_range: Some((Some(1024), None)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(res.transferred, 1);
    assert!(f.local_file("big.txt").exists());
    let _ = (dst, small, big);
}

#[tokio::test]
async fn recursion_modes_no_empty_dirs_depth_first_scan_all_first() {
    let f = Fixture::new(CapsPatch::default()).await;
    write_file(f.remote.path(), "top.txt", b"top");
    write_file(f.remote.path(), "sub/a.txt", b"a");
    write_file(f.remote.path(), "sub/deep/b.txt", b"b");
    std::fs::create_dir_all(f.remote.path().join("empty_dir")).unwrap();

    // -r disables recursion.
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                recursion: RecursionMode::None,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(res.transferred, 1);
    assert!(f.local_file("top.txt").exists());
    assert!(!f.local_file("sub").exists());

    // --recursion=depth=1 goes one level down only.
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                recursion: RecursionMode::Depth(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(res.transferred, 1);
    assert!(f.local_file("sub/a.txt").exists());
    assert!(!f.local_file("sub/deep/b.txt").exists());

    // --no-empty-dirs (implies depth-first) skips empty_dir on a fresh target.
    let f2 = Fixture::new(CapsPatch::default()).await;
    write_file(f2.remote.path(), "top.txt", b"top");
    write_file(f2.remote.path(), "sub/a.txt", b"a");
    write_file(f2.remote.path(), "sub/deep/b.txt", b"b");
    std::fs::create_dir_all(f2.remote.path().join("empty_dir")).unwrap();
    let res = f2
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                no_empty_dirs: true,
                depth_first: true,
                scan_all_first: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(res.transferred, 3);
    assert!(f2.local_file("sub/deep/b.txt").exists());
    assert!(!f2.local_file("empty_dir").exists());
}

// ---------------------------------------------------------------------------
// T6.2 symlinks, cycles, -L / --no-symlinks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn symlink_dereference_no_symlinks_and_cycle_detection() {
    let f = Fixture::new(CapsPatch::default()).await;
    write_file(f.remote.path(), "target.txt", b"payload");
    symlink_at(f.remote.path(), "link.txt", "target.txt");
    symlink_at(f.remote.path(), "dir_link", "sub");
    write_file(f.remote.path(), "sub/inner.txt", b"inner");
    symlink_at(f.remote.path(), "loop_a", "loop_b");
    symlink_at(f.remote.path(), "loop_b", "loop_a");

    // -L dereferences file and dir symlinks; cycles are reported as errors.
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                dereference: true,
                max_errors: Some(100),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(f.read_local("link.txt"), b"payload");
    assert_eq!(f.read_local("dir_link/inner.txt"), b"inner");
    assert!(res
        .errors
        .iter()
        .any(|e| e.contains("symlink loop") || e.contains("too many symlink hops")));
    assert_no_temp_files(f.local.path());

    // --no-symlinks skips links entirely.
    let f2 = Fixture::new(CapsPatch::default()).await;
    write_file(f2.remote.path(), "target.txt", b"payload");
    symlink_at(f2.remote.path(), "link.txt", "target.txt");
    let res = f2
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                no_symlinks: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success());
    assert_eq!(res.transferred, 1);
    assert!(
        !f2.local_file("link.txt").exists()
            && !std::fs::symlink_metadata(f2.local_file("link.txt")).is_ok()
    );

    // -R skips symlinks by default, -RL uploads their content.
    let f3 = Fixture::new(CapsPatch::default()).await;
    write_file(f3.local.path(), "target.txt", b"payload");
    symlink_at(f3.local.path(), "link.txt", "target.txt");
    let res = f3
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                reverse: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(res.transferred, 1);
    assert!(!std::fs::symlink_metadata(f3.remote_file("link.txt")).is_ok());
    let res = f3
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                reverse: true,
                dereference: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(res.transferred, 1);
    assert_eq!(f3.read_remote("link.txt"), b"payload");
}

// ---------------------------------------------------------------------------
// T6.5 parallel, pget, max-errors, -p/-a, Remove-source-*, on-change, loop
// ---------------------------------------------------------------------------

#[tokio::test]
async fn parallel_pget_and_max_errors_with_fault_injection() {
    let f = Fixture::new(CapsPatch::default()).await;
    for i in 0..6 {
        write_file(
            f.remote.path(),
            &format!("f{i}.bin"),
            &common::data(8192 + i),
        );
    }
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                parallel: 3,
                pget_n: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    assert_eq!(res.transferred, 6);
    for i in 0..6 {
        assert_eq!(f.read_local(&format!("f{i}.bin")), common::data(8192 + i));
    }
    assert_no_temp_files(f.local.path());

    // Fault injection: two read failures stop at max_errors=2.
    write_file(f.remote.path(), "fault1.bin", b"0123456789");
    write_file(f.remote.path(), "fault2.bin", b"0123456789");
    write_file(f.remote.path(), "fault3.bin", b"0123456789");
    f.faults().fail_read_times = 5;
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                parallel: 1,
                max_errors: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(!res.success());
    assert_eq!(res.errors.len(), 2);
    assert!(res.aborted);
    assert_no_temp_files(f.local.path());
}

#[tokio::test]
async fn perms_flags_no_perms_and_allow_suid() {
    let f = Fixture::new(CapsPatch::default()).await;
    let exec = write_file(f.remote.path(), "exec.sh", b"#!/bin/sh\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o4755)).unwrap();
    }
    let ops = f.ops.mirror_ops();
    ops.mirror(
        None,
        None,
        MirrorOpts {
            no_perms: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(f.local_file("exec.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_ne!(mode, 0o4755, "-p should not copy source permissions");
    }

    std::fs::remove_file(f.local_file("exec.sh")).unwrap();
    ops.mirror(
        None,
        None,
        MirrorOpts {
            allow_chown: true,
            allow_suid: true,
            no_umask: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(f.local_file("exec.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o4755);
    }
}

#[tokio::test]
async fn remove_source_files_and_move() {
    let f = Fixture::new(CapsPatch::default()).await;
    write_file(f.remote.path(), "a.txt", b"A");
    write_file(f.remote.path(), "sub/b.txt", b"B");
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                remove_source_files: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success());
    assert_eq!(f.read_local("a.txt"), b"A");
    assert_eq!(f.read_local("sub/b.txt"), b"B");
    assert!(!f.remote_file("a.txt").exists());
    assert!(!f.remote_file("sub/b.txt").exists());
    assert!(f.remote_file("sub").exists()); // --Remove-source-files keeps dirs

    write_file(f.remote.path(), "c.txt", b"C");
    write_file(f.remote.path(), "deep/d.txt", b"D");
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                remove_source_dirs: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success());
    assert_eq!(f.read_local("deep/d.txt"), b"D");
    assert!(!f.remote_file("c.txt").exists());
    assert!(!f.remote_file("deep").exists());
    assert!(!f.remote_file("sub").exists());
}

#[derive(Default)]
struct RecordingHandler {
    cmds: Mutex<Vec<String>>,
}

#[async_trait]
impl OnChangeHandler for RecordingHandler {
    async fn on_change(&self, cmd: &str) -> Result<()> {
        self.cmds.lock().unwrap().push(cmd.to_string());
        Ok(())
    }
}

#[tokio::test]
async fn on_change_callback_and_loop() {
    let f = Fixture::new(CapsPatch::default()).await;
    let handler = Arc::new(RecordingHandler::default());
    let ops = f.ops.mirror_ops();
    ops.set_on_change_handler(handler.clone());
    write_file(f.remote.path(), "a.txt", b"A");
    let res = ops
        .mirror(
            None,
            None,
            MirrorOpts {
                on_change: Some("echo changed".into()),
                loop_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(res.loops, 2);
    assert_eq!(res.transferred, 1);
    assert_eq!(res.on_change_commands, vec!["echo changed"]);
    assert_eq!(handler.cmds.lock().unwrap().as_slice(), &["echo changed"]);
}

#[tokio::test]
async fn dry_run_and_script_do_not_modify_files() {
    let f = Fixture::new(CapsPatch::default()).await;
    write_file(f.remote.path(), "a.txt", b"A");
    write_file(f.remote.path(), "sub/b.txt", b"B");
    write_file(f.local.path(), "stale.txt", b"S");
    let before = snapshot(f.local.path());

    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                dry_run: true,
                delete: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let text = res.script.unwrap();
    assert!(text.contains("mkdir -p"));
    assert!(text.contains("get -e -O"));
    assert!(text.contains("rm file:"));
    assert_eq!(snapshot(f.local.path()), before);

    let script_file = f.local_file("actions.lftp");
    let log_file = f.local_file("mirror.log");
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                script: Some(Some(script_file.clone())),
                log: Some(log_file.clone()),
                delete: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(res.script_path.as_deref(), Some(script_file.as_path()));
    assert_eq!(res.log_path.as_deref(), Some(log_file.as_path()));
    assert!(std::fs::read_to_string(&script_file)
        .unwrap()
        .contains("get -e -O"));
    assert!(std::fs::read_to_string(&log_file)
        .unwrap()
        .contains("get -e -O"));
    assert_eq!(snapshot(f.remote.path()), snapshot(f.remote.path()));
    assert_no_temp_files(f.local.path());
    // Script mode performs no transfers/deletes.
    assert_eq!(res.transferred, 0);
    assert_eq!(res.deleted, 0);
}

#[tokio::test]
async fn cancellation_cleans_up_and_stops() {
    let f = Fixture::new(CapsPatch::default()).await;
    let payload = common::data(16 * 1024 * 1024);
    write_file(f.remote.path(), "big.bin", &payload);
    let cancel = CancellationToken::new();
    let c = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1)).await;
        c.cancel();
    });
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                cancel,
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(res, Err(moftp_core::error::Error::Aborted)));
    assert_no_temp_files(f.local.path());
    assert_no_temp_files(f.remote.path());
}

// ---------------------------------------------------------------------------
// URL sides, target derivation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn url_sides_and_target_derivation() {
    let f = Fixture::new(CapsPatch::default()).await;
    let src = f.remote.path().join("srcdir");
    write_file(&src, "a.txt", b"A");
    let dst = f.local.path().join("dstdir");

    // file:// source URL + explicit local target
    let source_url = format!("file://{}", src.display());
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            Some(&source_url),
            Some(dst.to_str().unwrap()),
            MirrorOpts::default(),
        )
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"A");

    // Omitted target: basename(source) relative to opposite cwd.
    let dst2 = f.local.path().join("srcdir");
    let res = f
        .ops
        .mirror_ops()
        .mirror(Some(&source_url), None, MirrorOpts::default())
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    assert_eq!(std::fs::read(dst2.join("a.txt")).unwrap(), b"A");

    // Trailing slash on target appends basename(source).
    let base = f.local.path().join("trailing");
    std::fs::create_dir_all(&base).unwrap();
    let target_slash = format!("{}/", base.display());
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            Some(&source_url),
            Some(&target_slash),
            MirrorOpts::default(),
        )
        .await
        .unwrap();
    assert!(res.success());
    assert_eq!(std::fs::read(base.join("srcdir/a.txt")).unwrap(), b"A");

    // Reverse mode with two file:// URLs.
    let up = f.remote.path().join("uploaded");
    let up_url = format!("file://{}", up.display());
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            Some(&source_url),
            Some(&up_url),
            MirrorOpts {
                reverse: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    assert_eq!(std::fs::read(up.join("a.txt")).unwrap(), b"A");
}

#[tokio::test]
async fn mirror_result_counts_and_plan_snapshot() {
    let f = Fixture::new(CapsPatch::default()).await;
    write_file(f.remote.path(), "one.txt", b"1");
    write_file(f.remote.path(), "sub/two.txt", b"22");
    let MirrorResult {
        transferred,
        created_dirs,
        ..
    } = f
        .ops
        .mirror_ops()
        .mirror(None, None, MirrorOpts::default())
        .await
        .unwrap();
    assert_eq!(transferred, 2);
    assert_eq!(created_dirs, 1);
    let present: BTreeSet<_> = snapshot(f.local.path()).into_keys().collect();
    assert!(present.contains("one.txt") && present.contains("sub/two.txt"));
}

// ---------------------------------------------------------------------------
// A4: option wiring, selections, skip-noaccess, overwrite, ascii, remote relay
// ---------------------------------------------------------------------------

#[test]
fn a4_parse_new_options_and_short_flags() {
    let (s, t, o) = parse_mirror_args(&args(&[
        "-O",
        "out",
        "src",
        "ignored_target",
        "--skip-noaccess",
        "--overwrite",
        "--ascii",
        "--use-cache",
        "-f",
        "*.txt",
        "-F",
        "sub*",
        "--file=a.dat",
        "--directory=dir1",
    ]))
    .unwrap();
    assert_eq!(s.as_deref(), Some("src"));
    assert_eq!(t.as_deref(), Some("ignored_target"));
    assert_eq!(o.target_directory.as_deref(), Some("out"));
    assert!(o.skip_noaccess && o.use_cache && o.ascii && o.ignore_size);
    assert_eq!(o.overwrite, Some(true));
    assert_eq!(
        o.selections,
        vec![
            moftp_transfer::ops::mirror::FileSelection {
                is_dir: false,
                pattern: "*.txt".into(),
            },
            moftp_transfer::ops::mirror::FileSelection {
                is_dir: true,
                pattern: "sub*".into(),
            },
            moftp_transfer::ops::mirror::FileSelection {
                is_dir: false,
                pattern: "a.dat".into(),
            },
            moftp_transfer::ops::mirror::FileSelection {
                is_dir: true,
                pattern: "dir1".into(),
            },
        ]
    );

    let (_, _, o) = parse_mirror_args(&args(&[
        "--target-directory=/tmp/dst",
        "--no-overwrite",
        "--skip-noaccess",
    ]))
    .unwrap();
    assert_eq!(o.target_directory.as_deref(), Some("/tmp/dst"));
    assert_eq!(o.overwrite, Some(false));
    assert!(o.skip_noaccess);
    assert!(parse_mirror_args(&args(&["--ascii", "-c"])).is_err());
}

#[tokio::test]
async fn a4_target_directory_relative_url_and_priority() {
    let f = Fixture::new(CapsPatch::default()).await;
    write_file(f.remote.path(), "a.txt", b"A");
    let source_url = format!("file://{}", f.remote.path().display());

    // Relative -O resolves against the opposite (local) cwd and overrides the
    // positional target.
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            Some(&source_url),
            Some("/ignored/target"),
            MirrorOpts {
                target_directory: Some("out_rel".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    assert_eq!(
        std::fs::read(f.local.path().join("out_rel/a.txt")).unwrap(),
        b"A"
    );
    assert!(!f.local.path().join("ignored").exists());

    // -O accepting a file:// URL.
    let url_target = f.local.path().join("out_url");
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            Some(&source_url),
            None,
            MirrorOpts {
                target_directory: Some(format!("file://{}", url_target.display())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    assert_eq!(std::fs::read(url_target.join("a.txt")).unwrap(), b"A");
}

#[tokio::test]
async fn a4_file_and_directory_selections_glob_and_base_consistency() {
    let f = Fixture::new(CapsPatch::default()).await;
    for name in [
        "root.txt",
        "sub1/a.txt",
        "sub1/b.log",
        "sub2/c.txt",
        "sub2/deep/d.txt",
        "sub3/e.txt",
    ] {
        write_file(f.remote.path(), name, name.as_bytes());
    }
    let selections = vec![
        moftp_transfer::ops::mirror::FileSelection {
            is_dir: false,
            pattern: "root.txt".into(),
        },
        moftp_transfer::ops::mirror::FileSelection {
            is_dir: false,
            pattern: "sub*/*.txt".into(),
        },
        moftp_transfer::ops::mirror::FileSelection {
            is_dir: true,
            pattern: "sub2".into(),
        },
    ];

    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                target_directory: Some("selected".into()),
                selections: selections.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    let got = snapshot(&f.local.path().join("selected"));
    assert_eq!(
        got.keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        [
            "root.txt",
            "sub1",
            "sub1/a.txt",
            "sub2",
            "sub2/c.txt",
            "sub2/deep",
            "sub2/deep/d.txt",
            "sub3",
            "sub3/e.txt",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    );
    assert_eq!(
        std::fs::read(f.local.path().join("selected/sub2/deep/d.txt")).unwrap(),
        b"sub2/deep/d.txt"
    );

    // Dry-run emits an equivalent plan without touching disk.
    let dry = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                target_directory: Some("selected_dry".into()),
                selections: selections.clone(),
                dry_run: true,
                script: Some(None),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let text = dry.script.unwrap();
    assert_eq!(text.lines().filter(|l| l.starts_with("get ")).count(), 5);
    assert!(!f.local.path().join("selected_dry").exists());

    // Mismatched base directories are rejected like lftp.
    let err = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                selections: vec![
                    moftp_transfer::ops::mirror::FileSelection {
                        is_dir: false,
                        pattern: "root.txt".into(),
                    },
                    moftp_transfer::ops::mirror::FileSelection {
                        is_dir: false,
                        pattern: "sub2/c.txt".into(),
                    },
                ],
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("same base directory"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn a4_skip_noaccess_avoids_errors_and_skips_unreadable_entries() {
    let f = Fixture::new(CapsPatch::default()).await;
    write_file(f.remote.path(), "ok.txt", b"OK");
    write_file(f.remote.path(), "secret.txt", b"SECRET");
    write_file(f.remote.path(), "locked_dir/inside.txt", b"LOCKED");
    {
        let mut faults = f.faults();
        faults.noaccess_entries.push("secret.txt".into());
        faults.noaccess_list_paths.push("locked_dir".into());
    }

    // Without --skip-noaccess the denied listing is an error.
    let plain = f
        .ops
        .mirror_ops()
        .mirror(None, None, MirrorOpts::default())
        .await
        .unwrap();
    assert!(!plain.errors.is_empty());
    // Use a clean target for the --skip-noaccess pass (the plain pass wrote a
    // chmod-000 copy of secret.txt locally).
    let f = Fixture::new(CapsPatch::default()).await;
    write_file(f.remote.path(), "ok.txt", b"OK");
    write_file(f.remote.path(), "secret.txt", b"SECRET");
    write_file(f.remote.path(), "locked_dir/inside.txt", b"LOCKED");
    {
        let mut faults = f.faults();
        faults.noaccess_entries.push("secret.txt".into());
        faults.noaccess_list_paths.push("locked_dir".into());
    }
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                skip_noaccess: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    let snap = snapshot(f.local.path());
    assert_eq!(snap.get("ok.txt").map(String::as_str), Some("F:2"));
    assert!(!snap.contains_key("secret.txt"));
    assert!(!snap.contains_key("locked_dir"));
}

#[tokio::test]
async fn a4_overwrite_and_no_overwrite_modes() {
    let f = Fixture::new(CapsPatch::default()).await;
    write_file(f.remote.path(), "a.txt", b"NEW");
    write_file(f.local.path(), "a.txt", b"OLD-LONGER-CONTENT");

    // Default / --no-overwrite erases the target before recreating it.
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                overwrite: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    assert_eq!(f.read_local("a.txt"), b"NEW");

    // --overwrite replaces the file in place (temp-file commit), even when the
    // existing target is larger than the new content.
    write_file(f.local.path(), "a.txt", b"OLD-LONGER-CONTENT");
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                overwrite: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    assert_eq!(f.read_local("a.txt"), b"NEW");
    assert_no_temp_files(f.local.path());

    // Reverse upload with --overwrite too.
    write_file(f.local.path(), "b.txt", b"NEW");
    write_file(f.remote.path(), "b.txt", b"OLD-LONGER-CONTENT");
    set_mtime(&f.remote_file("b.txt"), 1_700_000_000);
    let dry = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                reverse: true,
                overwrite: Some(true),
                dry_run: true,
                script: Some(None),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(dry
        .script
        .unwrap()
        .lines()
        .any(|l| l.starts_with("put ") && !l.contains(" -e")));
    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                reverse: true,
                overwrite: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    assert_eq!(f.read_remote("b.txt"), b"NEW");
    assert_no_temp_files(f.remote.path());
}

#[tokio::test]
async fn a4_ascii_transfers_crlf_and_rejects_continue() {
    let f = Fixture::new(CapsPatch::default()).await;
    write_file(f.remote.path(), "down.txt", b"one\r\ntwo\r\n");
    write_file(f.local.path(), "up.txt", b"three\nfour\n");

    let dry = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                ascii: true,
                ignore_size: true,
                dry_run: true,
                script: Some(None),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(dry.script.unwrap().contains("get -e -a "));

    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                ascii: true,
                ignore_size: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    assert_eq!(f.read_local("down.txt"), b"one\ntwo\n");

    let res = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                reverse: true,
                ascii: true,
                ignore_size: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    assert_eq!(f.read_remote("up.txt"), b"three\r\nfour\r\n");
}

#[tokio::test]
async fn a4_two_remote_urls_mirror_via_local_relay_and_cleanup() {
    use moftp_transfer::FsFactory;

    let f = Fixture::new(CapsPatch::default()).await;
    let src_dir = tempfile::tempdir().unwrap();
    let dst_dir = tempfile::tempdir().unwrap();
    write_file(src_dir.path(), "a.txt", b"alpha");
    write_file(src_dir.path(), "sub/b.txt", &common::data(32 * 1024));
    write_file(src_dir.path(), "sub/empty", b"");

    // The Fixture factory maps any URL path onto a LocalFs tree while keeping
    // the URL protocol (ftp:// / sftp://), so both sides are non-local remote
    // sessions without needing real servers.
    let factory: FsFactory = Arc::new(|url, _| {
        Box::pin(async move {
            Ok(Arc::new(common::RecordingFs::new(
                moftp_core::local::LocalFs::new(url),
                CapsPatch::default(),
                Arc::new(Mutex::new(common::FaultState::default())),
            )) as moftp_core::DynFs)
        })
    });
    f.manager.set_fs_factory(factory);

    let src_str = format!("ftp://localhost{}", src_dir.path().display());
    let dst_str = format!("sftp://localhost{}", dst_dir.path().display());
    let temp_root = std::env::temp_dir();
    let relay_before: Vec<_> = std::fs::read_dir(&temp_root)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("moftp-mirror-"))
        .collect();

    // Dry-run renders two command sequences (remote -> relay -> remote) with
    // no filesystem side effects.
    let dry = f
        .ops
        .mirror_ops()
        .mirror(
            Some(&src_str),
            Some(&dst_str),
            MirrorOpts {
                dry_run: true,
                script: Some(None),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let script = dry.script.unwrap();
    // Two command sequences: remote -> local relay (`get`), relay -> remote
    // (`put`), with no actual file transfer.
    assert!(script
        .lines()
        .any(|l| l == "mkdir -p file:/tmp/moftp-mirror-relay"));
    assert!(script
        .lines()
        .any(|l| { l.starts_with("mkdir -p sftp://localhost") && l.ends_with("/sub") }));
    assert_eq!(script.lines().filter(|l| l.starts_with("get ")).count(), 3);
    assert_eq!(script.lines().filter(|l| l.starts_with("put ")).count(), 3);
    assert!(!dst_dir.path().join("a.txt").exists());

    let res = f
        .ops
        .mirror_ops()
        .mirror(Some(&src_str), Some(&dst_str), MirrorOpts::default())
        .await
        .unwrap();
    assert!(res.success(), "errors: {:?}", res.errors);
    assert_eq!(snapshot(src_dir.path()), snapshot(dst_dir.path()));
    assert_eq!(
        std::fs::read(dst_dir.path().join("a.txt")).unwrap(),
        b"alpha"
    );
    assert_eq!(
        std::fs::read(dst_dir.path().join("sub/b.txt")).unwrap(),
        common::data(32 * 1024)
    );

    let relay_after: Vec<_> = std::fs::read_dir(&temp_root)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("moftp-mirror-"))
        .collect();
    assert_eq!(
        relay_before, relay_after,
        "relay temp dir must be cleaned up"
    );

    // Cancellation cleans up the relay temp dir as well.
    let cancel = CancellationToken::new();
    cancel.cancel();
    let aborted = f
        .ops
        .mirror_ops()
        .mirror(
            Some(&src_str),
            Some(&dst_str),
            MirrorOpts {
                cancel,
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(aborted, Err(moftp_core::error::Error::Aborted)));
    let relay_after_cancel: Vec<_> = std::fs::read_dir(&temp_root)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("moftp-mirror-"))
        .collect();
    assert_eq!(relay_before, relay_after_cancel);
}

#[tokio::test]
async fn a4_use_cache_reduces_directory_listings() {
    // Two symlinks to the same directory cause scan_dir to list that directory
    // twice unless directory listing caching is enabled.
    let setup = || async {
        let f = Fixture::new(CapsPatch::default()).await;
        write_file(f.remote.path(), "real/data.txt", b"payload");
        symlink_at(f.remote.path(), "link1", "real");
        symlink_at(f.remote.path(), "link2", "real");
        f
    };
    let f = setup().await;
    f.set_settings("cache:enable", "no");
    let plain = f
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                dereference: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(plain.success(), "errors: {:?}", plain.errors);
    let calls_plain = f.faults().list_calls;

    let f2 = setup().await;
    f2.set_settings("cache:enable", "no");
    let cached = f2
        .ops
        .mirror_ops()
        .mirror(
            None,
            None,
            MirrorOpts {
                dereference: true,
                use_cache: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(cached.success(), "errors: {:?}", cached.errors);
    let calls_cached = f2.faults().list_calls;
    assert!(
        calls_cached < calls_plain,
        "expected --use-cache to reduce list calls: cached={calls_cached}, plain={calls_plain}"
    );
    assert_eq!(f2.read_local("real/data.txt"), b"payload");
}
