//! Self-contained integration tests for WBS T4.1–T4.4 and T5.1–T5.3.
//! Uses `LocalFs` through `SessionManager::set_fs_factory` to inject capability
//! restrictions and transport faults without any external server.

mod common;

use std::sync::Arc;
use std::time::Duration;

use moftp_core::error::Error;
use moftp_transfer::{BatchOpts, CancellationToken, GetOpts, PgetOpts, PutOpts, TransferOps};
use tokio_util::sync::CancellationToken as Token;

use common::{assert_no_temp_files, data, sha256, CapsPatch, Fixture};

// ---------------------------------------------------------------------------
// SessionManager
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_manager_lifecycle() {
    let f = Fixture::new(CapsPatch::default()).await;
    let second = f
        .manager
        .open(&moftp_core::ConnectionUrl {
            protocol: moftp_core::Protocol::File,
            user: None,
            password: None,
            host: "localhost".into(),
            port: None,
            path: Some(f.local.path().to_string_lossy().into_owned()),
        })
        .await
        .unwrap();
    assert_eq!(f.manager.sessions().len(), 2);
    assert_eq!(f.manager.current().unwrap().url, second.url);

    let key = second.url.key();
    assert_eq!(f.manager.select_by_key(&key).unwrap().url, second.url);
    assert_eq!(f.manager.select(0).unwrap().url, f.url);
    assert!(f.manager.select(9).is_err());
    assert!(f.manager.select_by_key("file://nowhere:0").is_err());

    // Navigation history on the session.
    let s = f.manager.current().unwrap();
    s.push_cwd().await;
    s.push_lcwd().await;
    assert_eq!(s.cwd_history.read().await.len(), 1);
    assert_eq!(s.lcwd_history.read().await.len(), 1);
    assert!(s.pop_cwd().await.is_some());
    assert!(s.pop_lcwd().await.is_some());

    let reopened = f.manager.reopen_current().await.unwrap();
    assert_eq!(reopened.url, f.url);
    f.manager.close_current().await.unwrap();
    assert_eq!(f.manager.sessions().len(), 1);
    assert_eq!(f.manager.current().unwrap().url, second.url);
    f.manager.close_current().await.unwrap();
    assert!(f.manager.current().is_err());
    assert_eq!(f.manager.sessions().len(), 0);
}

// ---------------------------------------------------------------------------
// T4.2 get
// ---------------------------------------------------------------------------

#[tokio::test]
async fn get_full_and_sha256_verify() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.set_settings("xfer:verify", "yes");
    let payload = data(128 * 1024 + 17);
    f.write_remote("src.bin", &payload);
    let dst = f.local_file("dst.bin");

    let stats = f
        .ops
        .get(
            "src.bin",
            GetOpts {
                output: Some(dst.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.bytes, payload.len() as u64);
    assert_eq!(stats.total, Some(payload.len() as u64));
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    assert_eq!(sha256(&dst).await, sha256(&f.remote_file("src.bin")).await);
    assert_no_temp_files(f.local.path());
    assert_no_temp_files(f.remote.path());
}

#[tokio::test]
async fn get_resume_partial_uses_rest_offset() {
    let f = Fixture::new(CapsPatch::default()).await;
    let payload = data(64 * 1024);
    f.write_remote("resume.bin", &payload);
    let dst = f.local_file("resume.bin");
    std::fs::write(&dst, &payload[..20_000]).unwrap();

    let stats = f
        .ops
        .get(
            "resume.bin",
            GetOpts {
                output: Some(dst.clone()),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.bytes, (payload.len() - 20_000) as u64);
    assert_eq!(
        f.faults().read_offsets[0],
        (20_000, Some(payload.len() as u64 - 20_000))
    );
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    assert_no_temp_files(f.local.path());
}

/// A mid-transfer disconnect with `-c` must keep the partial bytes as the
/// local target so the next `get -c` can resume via REST (SPEC §5.4, E2).
#[tokio::test]
async fn get_continue_preserves_partial_after_short_transfer() {
    let f = Fixture::new(CapsPatch::default()).await;
    let payload = data(64 * 1024);
    f.write_remote("resume.bin", &payload);
    let dst = f.local_file("resume.bin");
    f.faults().truncate_read_to = Some(20_000);

    let err = f
        .ops
        .get(
            "resume.bin",
            GetOpts {
                output: Some(dst.clone()),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .expect_err("short transfer must fail");
    assert!(err.to_string().contains("short"), "unexpected error: {err}");
    assert_eq!(std::fs::read(&dst).unwrap(), &payload[..20_000]);
    assert_no_temp_files(f.local.path());

    let stats = f
        .ops
        .get(
            "resume.bin",
            GetOpts {
                output: Some(dst.clone()),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.bytes, (payload.len() - 20_000) as u64);
    assert_eq!(
        f.faults().read_offsets.last(),
        Some(&(20_000, Some(payload.len() as u64 - 20_000)))
    );
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    assert_no_temp_files(f.local.path());
}

#[tokio::test]
async fn get_already_downloaded_transfers_zero_bytes() {
    let f = Fixture::new(CapsPatch::default()).await;
    let payload = data(4096);
    f.write_remote("same.bin", &payload);
    let dst = f.local_file("same.bin");
    std::fs::write(&dst, &payload).unwrap();

    let stats = f
        .ops
        .get(
            "same.bin",
            GetOpts {
                output: Some(dst.clone()),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.bytes, 0);
    assert!(f.faults().read_offsets.is_empty());
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
}

#[tokio::test]
async fn get_local_larger_than_remote_errors_without_overwrite() {
    let f = Fixture::new(CapsPatch::default()).await;
    let payload = data(4096);
    f.write_remote("small.bin", &payload);
    let dst = f.local_file("small.bin");
    let bigger = data(8192);
    std::fs::write(&dst, &bigger).unwrap();

    let err = f
        .ops
        .get(
            "small.bin",
            GetOpts {
                output: Some(dst.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Path(_)), "unexpected error: {err}");
    assert_eq!(std::fs::read(&dst).unwrap(), bigger);
    assert_no_temp_files(f.local.path());
}

#[tokio::test]
async fn get_without_rest_falls_back_only_when_retries_enabled() {
    let f = Fixture::new(CapsPatch {
        rest_download: Some(false),
        ..Default::default()
    })
    .await;
    let payload = data(32 * 1024);
    f.write_remote("norest.bin", &payload);
    let dst = f.local_file("norest.bin");
    std::fs::write(&dst, &payload[..1024]).unwrap();

    let err = f
        .ops
        .get(
            "norest.bin",
            GetOpts {
                output: Some(dst.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Unsupported(_)), "got {err}");
    assert_no_temp_files(f.local.path());

    f.set_settings("net:max-retries", "2");
    let stats = f
        .ops
        .get(
            "norest.bin",
            GetOpts {
                output: Some(dst.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.bytes, payload.len() as u64);
    assert_eq!(f.faults().read_offsets[0], (0, None));
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    assert_no_temp_files(f.local.path());
}

#[tokio::test]
async fn get_erase_target_and_remove_source() {
    let f = Fixture::new(CapsPatch::default()).await;
    let payload = data(2048);
    f.write_remote("src.bin", &payload);
    let dst = f.local_file("dst.bin");
    std::fs::write(&dst, b"stale").unwrap();

    let stats = f
        .ops
        .get(
            "src.bin",
            GetOpts {
                output: Some(dst.clone()),
                erase_target: true,
                remove_source: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.bytes, payload.len() as u64);
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    assert!(!f.remote_file("src.bin").exists());
    assert_no_temp_files(f.local.path());
}

#[tokio::test]
async fn get_source_region_and_target_position() {
    let f = Fixture::new(CapsPatch::default()).await;
    let payload = data(256);
    f.write_remote("range.bin", &payload);
    let dst = f.local_file("range.bin");

    let stats = f
        .ops
        .get(
            "range.bin",
            GetOpts {
                output: Some(dst.clone()),
                source_region: Some((10, 30)),
                target_position: Some(5),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.bytes, 20);
    let got = std::fs::read(&dst).unwrap();
    assert_eq!(got.len(), 25);
    assert_eq!(&got[..5], &[0; 5]);
    assert_eq!(&got[5..], &payload[10..30]);
    assert_eq!(f.faults().read_offsets[0], (10, Some(20)));
    assert_no_temp_files(f.local.path());
}

#[tokio::test]
async fn get_ascii_mode_converts_crlf_to_lf() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.write_remote("ascii.txt", b"one\r\ntwo\r\n");
    let dst = f.local_file("ascii.txt");
    f.ops
        .get(
            "ascii.txt",
            GetOpts {
                output: Some(dst.clone()),
                ascii: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dst).unwrap(), b"one\ntwo\n");
    assert_no_temp_files(f.local.path());
}

#[cfg(unix)]
#[tokio::test]
async fn get_preserves_existing_permissions_on_atomic_replace() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new(CapsPatch::default()).await;
    f.write_remote("perm.bin", b"new content");
    let dst = f.local_file("perm.bin");
    std::fs::write(&dst, b"").unwrap();
    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o600)).unwrap();
    f.ops
        .get(
            "perm.bin",
            GetOpts {
                output: Some(dst.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(std::fs::read(&dst).unwrap(), b"new content");
    assert_no_temp_files(f.local.path());
}

// ---------------------------------------------------------------------------
// T4.3 put
// ---------------------------------------------------------------------------

#[tokio::test]
async fn put_full_and_resume_with_offset() {
    let f = Fixture::new(CapsPatch::default()).await;
    let payload = data(48 * 1024);
    let src = f.local_file("upload.bin");
    std::fs::write(&src, &payload).unwrap();
    f.write_remote("upload.bin", &payload[..15_000]);

    let stats = f
        .ops
        .put(
            &src,
            PutOpts {
                output: Some("upload.bin".into()),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.bytes, (payload.len() - 15_000) as u64);
    assert_eq!(f.faults().write_offsets[0], 15_000);
    assert_eq!(f.read_remote("upload.bin"), payload);
    assert_no_temp_files(f.remote.path());
}

#[tokio::test]
async fn put_remote_larger_than_local_rejected_with_c() {
    let f = Fixture::new(CapsPatch::default()).await;
    let payload = data(4096);
    let src = f.local_file("small.bin");
    std::fs::write(&src, &payload[..1024]).unwrap();
    f.write_remote("small.bin", &payload);

    let err = f
        .ops
        .put(
            &src,
            PutOpts {
                output: Some("small.bin".into()),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Path(_)), "got {err}");
    assert_eq!(f.read_remote("small.bin"), payload);
    assert!(f.faults().write_offsets.is_empty());
}

#[tokio::test]
async fn put_already_uploaded_zero_bytes() {
    let f = Fixture::new(CapsPatch::default()).await;
    let payload = data(1024);
    let src = f.local_file("same.bin");
    std::fs::write(&src, &payload).unwrap();
    f.write_remote("same.bin", &payload);

    let stats = f
        .ops
        .put(
            &src,
            PutOpts {
                output: Some("same.bin".into()),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.bytes, 0);
    assert!(f.faults().write_offsets.is_empty());
}

#[tokio::test]
async fn put_without_c_overwrites_larger_remote() {
    let f = Fixture::new(CapsPatch::default()).await;
    let payload = data(4096);
    let src = f.local_file("over.bin");
    std::fs::write(&src, &payload[..1024]).unwrap();
    f.write_remote("over.bin", &payload);

    f.ops
        .put(
            &src,
            PutOpts {
                output: Some("over.bin".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(f.read_remote("over.bin"), payload[..1024]);
    assert_no_temp_files(f.remote.path());
}

#[tokio::test]
async fn put_degrades_to_append_when_rest_upload_absent() {
    let f = Fixture::new(CapsPatch {
        rest_upload: Some(false),
        append: Some(true),
        ..Default::default()
    })
    .await;
    let payload = data(20_000);
    let src = f.local_file("appe.bin");
    std::fs::write(&src, &payload).unwrap();
    f.write_remote("appe.bin", &payload[..8000]);

    f.ops
        .put(
            &src,
            PutOpts {
                output: Some("appe.bin".into()),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(f.faults().write_offsets[0], 8_000);
    assert_eq!(f.read_remote("appe.bin"), payload);
}

#[tokio::test]
async fn put_without_resume_capabilities_errors() {
    let f = Fixture::new(CapsPatch {
        rest_upload: Some(false),
        append: Some(false),
        ..Default::default()
    })
    .await;
    let payload = data(2048);
    let src = f.local_file("nor.bin");
    std::fs::write(&src, &payload).unwrap();
    f.write_remote("nor.bin", &payload[..1024]);

    let err = f
        .ops
        .put(
            &src,
            PutOpts {
                output: Some("nor.bin".into()),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Unsupported(_)), "got {err}");
}

#[tokio::test]
async fn put_erase_target_and_remove_source() {
    let f = Fixture::new(CapsPatch::default()).await;
    let payload = data(512);
    let src = f.local_file("src.bin");
    std::fs::write(&src, &payload).unwrap();
    f.write_remote("dst.bin", b"old remote content longer");

    f.ops
        .put(
            &src,
            PutOpts {
                output: Some("dst.bin".into()),
                erase_target: true,
                remove_source: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(f.read_remote("dst.bin"), payload);
    assert!(!src.exists());
    assert_no_temp_files(f.remote.path());
}

#[tokio::test]
async fn put_ascii_mode_converts_lf_to_crlf() {
    let f = Fixture::new(CapsPatch::default()).await;
    let src = f.local_file("ascii.txt");
    std::fs::write(&src, b"a\nb\nc\n").unwrap();
    f.ops
        .put(
            &src,
            PutOpts {
                output: Some("ascii.txt".into()),
                ascii: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(f.read_remote("ascii.txt"), b"a\r\nb\r\nc\r\n");
    assert_no_temp_files(f.remote.path());
}

// ---------------------------------------------------------------------------
// T4.4 retry and cancellation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn retry_recomputes_offset_and_respects_max_retries() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.set_settings("net:max-retries", "3");
    let payload = data(16 * 1024);
    f.write_remote("flaky.bin", &payload);
    let dst = f.local_file("flaky.bin");
    std::fs::write(&dst, &payload[..6000]).unwrap();
    {
        let mut faults = f.faults();
        faults.fail_read_times = 2;
        faults.fail_read_predicate = Some(Box::new(|offset, _| offset > 0));
    }

    let stats = f
        .ops
        .get(
            "flaky.bin",
            GetOpts {
                output: Some(dst.clone()),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.bytes, (payload.len() - 6000) as u64);
    {
        let faults = f.faults();
        assert_eq!(faults.read_offsets.len(), 3);
        assert!(faults.read_offsets.iter().all(|(off, _)| *off == 6000));
    }
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    assert_no_temp_files(f.local.path());
}

#[tokio::test]
async fn fatal_error_is_not_retried() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.set_settings("net:max-retries", "5");
    let payload = data(1024);
    f.write_remote("small.bin", &payload);
    std::fs::write(f.local_file("small.bin"), data(2048)).unwrap();
    let err = f
        .ops
        .get(
            "small.bin",
            GetOpts {
                output: Some(f.local_file("small.bin")),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Path(_)));
    assert!(f.faults().read_offsets.is_empty());
}

#[tokio::test]
async fn cancel_get_removes_temp_file() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.set_settings("net:limit-rate", "32K");
    f.write_remote("slow.bin", &data(256 * 1024));
    let dst = f.local_file("slow.bin");
    let cancel = CancellationToken::new();
    let cancel2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel2.cancel();
    });
    let err = f
        .ops
        .get(
            "slow.bin",
            GetOpts {
                output: Some(dst.clone()),
                cancel,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Aborted), "got {err}");
    assert!(!dst.exists());
    assert_no_temp_files(f.local.path());
    assert_no_temp_files(f.remote.path());
}

#[tokio::test]
async fn cancelled_retry_exits_without_attempts() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.set_settings("net:max-retries", "100");
    f.set_settings("net:reconnect-interval-base", "10");
    f.write_remote("x.bin", &data(256));
    f.faults().fail_read_times = 100;
    let cancel = Token::new();
    cancel.cancel();
    let err = f
        .ops
        .get(
            "x.bin",
            GetOpts {
                output: Some(f.local_file("x.bin")),
                cancel,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Aborted));
    assert!(f.faults().read_offsets.is_empty());
    assert_no_temp_files(f.local.path());
}

#[tokio::test]
async fn cancel_put_cleans_up() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.set_settings("net:limit-rate", "32K");
    let src = f.local_file("big.bin");
    std::fs::write(&src, data(256 * 1024)).unwrap();
    let cancel = Token::new();
    let cancel2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        cancel2.cancel();
    });
    let err = f
        .ops
        .put(
            &src,
            PutOpts {
                output: Some("big.bin".into()),
                cancel,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Aborted), "got {err}");
    assert_no_temp_files(f.remote.path());
}

// ---------------------------------------------------------------------------
// T5.1 mget / mput
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mget_globs_keep_dirs_and_parallel() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.write_remote("top.txt", b"TOP");
    f.write_remote("skip.log", b"LOG");
    f.write_remote("sub1/a.txt", b"AAA");
    f.write_remote("sub1/deep/c.dat", b"CCC");
    let out = f.local.path().join("out");
    let patterns = vec![
        "*.txt".to_string(),
        "sub1/*.txt".to_string(),
        "sub1/**/*.dat".to_string(),
    ];
    let stats = f
        .ops
        .mget(
            &patterns,
            BatchOpts {
                base: Some(out.clone()),
                keep_dirs: true,
                parallel: 3,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.bytes, 9);
    assert_eq!(std::fs::read(out.join("top.txt")).unwrap(), b"TOP");
    assert_eq!(std::fs::read(out.join("sub1/a.txt")).unwrap(), b"AAA");
    assert_eq!(std::fs::read(out.join("sub1/deep/c.dat")).unwrap(), b"CCC");
    assert!(!out.join("skip.log").exists());
    assert_no_temp_files(&out);
}

#[tokio::test]
async fn mget_no_match_is_an_error() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.write_remote("a.txt", b"A");
    let err = f
        .ops
        .mget(&["*.nope".into()], BatchOpts::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("No such file"), "got {err}");
}

#[tokio::test]
async fn mput_globs_keep_dirs_and_parallel() {
    let f = Fixture::new(CapsPatch::default()).await;
    std::fs::write(f.local_file("top.txt"), b"TOP").unwrap();
    std::fs::write(f.local_file("skip.log"), b"LOG").unwrap();
    std::fs::create_dir_all(f.local_file("sub1/deep")).unwrap();
    std::fs::write(f.local_file("sub1/a.txt"), b"AAA").unwrap();
    std::fs::write(f.local_file("sub1/deep/c.dat"), b"CCC").unwrap();
    let patterns = vec![
        "*.txt".to_string(),
        "sub1/*.txt".to_string(),
        "sub1/**/*.dat".to_string(),
    ];
    let stats = f
        .ops
        .mput(
            &patterns,
            BatchOpts {
                remote_base: Some(f.remote_file("uploaded").to_string_lossy().into_owned()),
                keep_dirs: true,
                parallel: 3,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.bytes, 9);
    assert_eq!(f.read_remote("uploaded/top.txt"), b"TOP");
    assert_eq!(f.read_remote("uploaded/sub1/a.txt"), b"AAA");
    assert_eq!(f.read_remote("uploaded/sub1/deep/c.dat"), b"CCC");
    assert!(!f.remote_file("uploaded/skip.log").exists());
    assert_no_temp_files(f.remote.path());
}

#[tokio::test]
async fn mput_no_match_is_an_error() {
    let f = Fixture::new(CapsPatch::default()).await;
    std::fs::write(f.local_file("a.txt"), b"A").unwrap();
    let err = f
        .ops
        .mput(&["*.missing".into()], BatchOpts::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("No such file"), "got {err}");
}

#[tokio::test]
async fn mget_continue_skips_already_downloaded_files() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.write_remote("a.txt", b"AAAA");
    f.write_remote("b.txt", b"BBBBBB");
    let out = f.local.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("a.txt"), b"AAAA").unwrap();
    let stats = f
        .ops
        .mget(
            &["*.txt".into()],
            BatchOpts {
                base: Some(out.clone()),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.bytes, 6);
    assert_eq!(std::fs::read(out.join("b.txt")).unwrap(), b"BBBBBB");
}

// ---------------------------------------------------------------------------
// T5.2 / T5.3 pget
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pget_n4_uses_independent_sessions_and_verifies_sha256() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.set_settings("xfer:verify", "yes");
    f.set_settings("pget:min-chunk-size", "64K");
    let payload = data(256 * 1024);
    f.write_remote("big.bin", &payload);
    let dst = f.local_file("big.bin");

    let outcome = f
        .ops
        .pget_detailed(
            "big.bin",
            PgetOpts {
                output: Some(dst.clone()),
                pget_n: Some(4),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome.chunks, 4);
    assert!(!outcome.degraded);
    assert_eq!(outcome.stats.bytes, payload.len() as u64);
    // 1 initial session + 4 independent chunk sessions.
    assert_eq!(f.faults().connections, 5);
    let reads = f.faults().read_offsets.clone();
    assert!(reads.len() >= 4);
    let mut chunk_reads: Vec<_> = reads.iter().copied().filter(|r| r.1.is_some()).collect();
    chunk_reads.sort();
    assert_eq!(
        chunk_reads,
        vec![
            (0, Some(65_536)),
            (65_536, Some(65_536)),
            (131_072, Some(65_536)),
            (196_608, Some(65_536)),
        ]
    );
    // Full-file read from `xfer:verify` SHA256 check.
    assert!(reads.contains(&(0, None)));
    assert_eq!(sha256(&dst).await, sha256(&f.remote_file("big.bin")).await);
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    assert_no_temp_files(f.local.path());
}

#[tokio::test]
async fn pget_status_file_format() {
    use moftp_transfer::ops::pget::PgetStatus;
    let f = Fixture::new(CapsPatch::default()).await;
    f.set_settings("pget:min-chunk-size", "64K");
    f.write_remote("status.bin", &data(128 * 1024));
    let dst = f.local_file("status.bin");
    {
        let mut faults = f.faults();
        faults.fail_read_times = 1;
        faults.fail_read_predicate = Some(Box::new(|offset, _| offset == 65_536));
    }
    let err = f
        .ops
        .pget(
            "status.bin",
            PgetOpts {
                output: Some(dst.clone()),
                pget_n: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Io(_)), "got {err}");

    let status_path = PgetStatus::path_for(&dst);
    let text = std::fs::read_to_string(&status_path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "lftp-pget-status 1");
    assert_eq!(lines[1], "size 131072");
    assert_eq!(lines[2], "nchunks 2");
    assert_eq!(lines.len(), 5);
    assert!(lines[3].starts_with("chunk 0 "));
    assert!(lines[4].starts_with("chunk 1 "));
    let parsed = PgetStatus::parse(&text).unwrap();
    assert_eq!(parsed.size, 131_072);
    assert_eq!(parsed.nchunks, 2);
    assert_eq!(parsed.done.len(), 2);
    assert!(!status_path.with_extension("tmp").exists());
    assert_no_temp_files(f.remote.path());
}

#[tokio::test]
async fn pget_continue_downloads_only_incomplete_chunks() {
    use moftp_transfer::ops::pget::{plan_chunks, PgetStatus};
    let f = Fixture::new(CapsPatch::default()).await;
    f.set_settings("pget:min-chunk-size", "64K");
    let payload = data(256 * 1024);
    f.write_remote("resume.bin", &payload);
    let dst = f.local_file("resume.bin");
    let chunks = plan_chunks(payload.len() as u64, 4);
    assert_eq!(chunks.len(), 4);

    // Simulate an interrupted run: chunks 0, 1, 3 complete, chunk 2 missing.
    let mut status = PgetStatus::new(payload.len() as u64, 4);
    for (i, c) in chunks.iter().enumerate() {
        let part = PgetStatus::part_path_for(&dst, i);
        if i != 2 {
            std::fs::write(
                &part,
                &payload[c.start as usize..(c.start + c.len) as usize],
            )
            .unwrap();
            status.done[i] = c.len;
        }
    }
    status
        .write_atomic(&PgetStatus::path_for(&dst))
        .await
        .unwrap();
    let conn_before = f.faults().connections;

    let stats = f
        .ops
        .pget(
            "resume.bin",
            PgetOpts {
                output: Some(dst.clone()),
                pget_n: Some(4),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(stats.bytes, payload.len() as u64);
    assert_eq!(
        f.faults().read_offsets,
        vec![(chunks[2].start, Some(chunks[2].len))]
    );
    assert_eq!(f.faults().connections - conn_before, 1);
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    assert_eq!(
        sha256(&dst).await,
        sha256(&f.remote_file("resume.bin")).await
    );
    assert_no_temp_files(f.local.path());
}

#[tokio::test]
async fn pget_continue_without_status_errors() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.set_settings("pget:min-chunk-size", "64K");
    f.write_remote("x.bin", &data(256 * 1024));
    let err = f
        .ops
        .pget(
            "x.bin",
            PgetOpts {
                output: Some(f.local_file("x.bin")),
                pget_n: Some(4),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Path(_)), "got {err}");
}

#[tokio::test]
async fn pget_status_size_mismatch_restarts_from_scratch() {
    use moftp_transfer::ops::pget::PgetStatus;
    let f = Fixture::new(CapsPatch::default()).await;
    f.set_settings("pget:min-chunk-size", "64K");
    let payload = data(256 * 1024);
    f.write_remote("mismatch.bin", &payload);
    let dst = f.local_file("mismatch.bin");
    let mut bad = PgetStatus::new(999, 4);
    bad.done = vec![65_536; 4];
    bad.write_atomic(&PgetStatus::path_for(&dst)).await.unwrap();
    for i in 0..4 {
        std::fs::write(PgetStatus::part_path_for(&dst, i), vec![0u8; 65_536]).unwrap();
    }

    f.ops
        .pget(
            "mismatch.bin",
            PgetOpts {
                output: Some(dst.clone()),
                pget_n: Some(4),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(f.faults().read_offsets.len(), 4);
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    assert_no_temp_files(f.local.path());
}

#[tokio::test]
async fn pget_degrades_to_single_connection_without_parallel_or_rest() {
    for patch in [
        CapsPatch {
            parallel: Some(false),
            ..Default::default()
        },
        CapsPatch {
            rest_download: Some(false),
            ..Default::default()
        },
    ] {
        let f = Fixture::new(patch).await;
        f.set_settings("pget:min-chunk-size", "64K");
        let payload = data(128 * 1024);
        f.write_remote("degraded.bin", &payload);
        let dst = f.local_file("degraded.bin");
        let outcome = f
            .ops
            .pget_detailed(
                "degraded.bin",
                PgetOpts {
                    output: Some(dst.clone()),
                    pget_n: Some(4),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(outcome.degraded);
        assert_eq!(outcome.chunks, 1);
        assert_eq!(std::fs::read(&dst).unwrap(), payload);
        assert_eq!(f.faults().connections, 1);
        assert_no_temp_files(f.local.path());
    }
}

#[tokio::test]
async fn pget_cancel_cleans_parts_status_and_temp() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.set_settings("net:limit-rate", "32K");
    f.set_settings("pget:min-chunk-size", "64K");
    f.write_remote("slow.bin", &data(512 * 1024));
    let dst = f.local_file("slow.bin");
    let cancel = Token::new();
    let cancel2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel2.cancel();
    });
    let err = f
        .ops
        .pget(
            "slow.bin",
            PgetOpts {
                output: Some(dst.clone()),
                pget_n: Some(4),
                cancel,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Aborted), "got {err}");
    assert!(!dst.exists());
    assert_no_temp_files(f.local.path());
}

#[tokio::test]
async fn transfer_ops_facade_and_manager_cancel_all() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.set_settings("net:limit-rate", "32K");
    f.write_remote("slow.bin", &data(512 * 1024));
    let ops: TransferOps = f.manager.ops();
    let cancel = ops.cancel_token();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        cancel.cancel();
    });
    let err = f
        .manager
        .get(
            "slow.bin",
            GetOpts {
                output: Some(f.local_file("slow.bin")),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Aborted), "got {err}");
    assert_no_temp_files(f.local.path());
}

#[tokio::test]
async fn pget_retry_recomputes_chunk_offset() {
    let f = Fixture::new(CapsPatch::default()).await;
    f.set_settings("pget:min-chunk-size", "64K");
    f.set_settings("net:max-retries", "2");
    let payload = data(256 * 1024);
    f.write_remote("flaky.bin", &payload);
    let dst = f.local_file("flaky.bin");
    use moftp_transfer::ops::pget::PgetStatus;
    let mut status = PgetStatus::new(payload.len() as u64, 4);
    let chunks = moftp_transfer::ops::pget::plan_chunks(payload.len() as u64, 4);
    for (i, c) in chunks.iter().enumerate() {
        if i == 0 {
            // Half of chunk 0 is already on disk; its status is behind.
            std::fs::write(
                PgetStatus::part_path_for(&dst, 0),
                &payload[..c.len as usize / 2],
            )
            .unwrap();
            status.done[0] = c.len / 2;
        }
    }
    status
        .write_atomic(&PgetStatus::path_for(&dst))
        .await
        .unwrap();
    {
        let mut faults = f.faults();
        faults.fail_read_times = 1;
        let half = chunks[0].len / 2;
        faults.fail_read_predicate = Some(Box::new(move |offset, _| offset == half));
    }
    f.ops
        .pget(
            "flaky.bin",
            PgetOpts {
                output: Some(dst.clone()),
                pget_n: Some(4),
                continue_: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let reads = f.faults().read_offsets.clone();
    let expected = (chunks[0].len / 2, Some(chunks[0].len / 2));
    assert_eq!(
        reads.iter().filter(|r| **r == expected).count(),
        2,
        "reads: {reads:?}"
    );
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    assert_no_temp_files(f.local.path());
}

#[tokio::test]
async fn custom_auth_config_and_initial_cwd() {
    use moftp_sftp::auth::AuthConfig;
    let f = Fixture::new(CapsPatch::default()).await;
    f.manager.set_auth_config(AuthConfig {
        auto_confirm: true,
        ..Default::default()
    });
    f.manager
        .set_interactive_auth(Arc::new(NoopInteractiveAuth));
    let s = f.manager.current().unwrap();
    assert_eq!(
        s.cwd.read().await.as_str(),
        f.remote.path().to_str().unwrap()
    );
    assert_eq!(*s.lcwd.read().await, f.local.path());
}

struct NoopInteractiveAuth;

#[async_trait::async_trait]
impl moftp_sftp::auth::InteractiveAuth for NoopInteractiveAuth {
    async fn password(&self, _host: &str, _user: &str) -> Option<String> {
        None
    }
}
