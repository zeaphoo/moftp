//! SFTP `RemoteFs` contract tests against an isolated OpenSSH `sshd` instance.
//! Reuses the shared contract suite from `moftp-core/tests/contract.rs`.

#[allow(dead_code)]
#[path = "../../moftp-core/tests/contract.rs"]
mod contract;
mod support;

use std::sync::Arc;

use moftp_core::error::Error;
use moftp_core::fs::RemoteFs;
use moftp_core::settings::Settings;
use moftp_core::types::EntryKind;
use moftp_sftp::SftpBackend;
use support::SshdFixture;

fn fixture_root(tag: &str) -> std::path::PathBuf {
    support::unique_dir(&format!("root-{tag}"))
}

#[tokio::test]
async fn sshd_contract_with_pubkey_and_known_hosts() {
    let root = fixture_root("contract");
    let fixture = contract::setup_fixture(&root);
    let sshd = SshdFixture::start(root.clone());
    let mut settings = Settings::default();
    settings.set_str("sftp:size-read", "32k").unwrap();
    settings.set_str("sftp:size-write", "16k").unwrap();
    settings.set_str("sftp:max-packets-in-flight", "4").unwrap();
    let fs = SftpBackend::connect_with_auth(sshd.url(), settings, sshd.auth())
        .await
        .expect("SFTP connect");
    let caps = fs.caps();
    assert!(caps.rest_download);
    assert!(caps.rest_upload);
    assert!(caps.size);
    assert!(caps.mdtm);
    assert!(caps.chmod);
    assert!(caps.chown);
    assert!(caps.symlink);
    assert!(!caps.raw_command);

    contract::run_fs_contract(&fs, &fixture).await;

    // C14: SFTP raw_command must be explicitly unsupported.
    assert!(matches!(
        fs.raw_command("FEAT").await,
        Err(Error::Unsupported(_))
    ));
    assert!(fs.stat("中文-测试.txt").await.is_ok());
    assert_eq!(
        fs.stat("中文-测试.txt").await.unwrap().kind,
        EntryKind::File
    );
    fs.close().await.ok();
}

#[tokio::test]
async fn host_key_mismatch_is_rejected() {
    let root = fixture_root("mismatch");
    let _fixture = contract::setup_fixture(&root);
    let sshd = SshdFixture::start(root);
    // Generate a different host key and put it in known_hosts.
    let other_key = {
        let path = sshd.dir.join("other_key");
        let status = std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", ""])
            .arg("-f")
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        let (typ, b64) = support::split_pub_line(&sshd.dir.join("other_key.pub"));
        format!("[127.0.0.1]:{} {typ} {b64}\n", sshd.port)
    };
    let bad_kh = sshd.dir.join("bad_known_hosts");
    std::fs::write(&bad_kh, other_key).unwrap();

    let mut auth = sshd.auth();
    auth.known_hosts = Some(bad_kh);
    let err = SftpBackend::connect_with_auth(sshd.url(), Settings::default(), auth)
        .await
        .expect_err("mismatched host key must be rejected");
    assert!(matches!(err, Error::Auth(_)), "{err}");
    assert!(err.to_string().contains("mismatch"), "{err}");
    assert!(!err.is_retryable());
}

#[tokio::test]
async fn unknown_host_key_rejected_unless_auto_confirm() {
    let root = fixture_root("unknown");
    let _fixture = contract::setup_fixture(&root);
    let sshd = SshdFixture::start(root);
    let mut auth = sshd.auth();
    let empty_kh = sshd.dir.join("empty_known_hosts");
    std::fs::write(&empty_kh, "").unwrap();
    auth.known_hosts = Some(empty_kh);

    let err = SftpBackend::connect_with_auth(sshd.url(), Settings::default(), auth.clone())
        .await
        .expect_err("unknown host key must be rejected");
    assert!(matches!(err, Error::Auth(_)), "{err}");
    assert!(err.to_string().contains("not in"), "{err}");

    // sftp:auto-confirm=true skips verification.
    let mut settings = Settings::default();
    settings.set_str("sftp:auto-confirm", "yes").unwrap();
    let fs = SftpBackend::connect_with_auth(sshd.url(), settings, auth)
        .await
        .expect("auto-confirm accepts unknown key");
    assert_eq!(fs.pwd().await.unwrap(), sshd.root.to_string_lossy());
    fs.close().await.ok();
}

#[tokio::test]
async fn ssl_verify_certificate_false_allows_unknown_host_key() {
    let root = fixture_root("ssl-verify-false");
    let _fixture = contract::setup_fixture(&root);
    let sshd = SshdFixture::start(root);
    let mut auth = sshd.auth();
    let empty_kh = sshd.dir.join("empty_known_hosts");
    std::fs::write(&empty_kh, "").unwrap();
    auth.known_hosts = Some(empty_kh);

    let mut settings = Settings::default();
    settings.set_str("ssl:verify-certificate", "false").unwrap();
    let fs = SftpBackend::connect_with_auth(sshd.url(), settings, auth)
        .await
        .expect("ssl:verify-certificate=false skips host key check");
    assert_eq!(fs.pwd().await.unwrap(), sshd.root.to_string_lossy());
    fs.close().await.ok();
}

#[tokio::test]
async fn reconnect_preserves_arc_identity_and_cwd() {
    let root = fixture_root("reconnect");
    let _fixture = contract::setup_fixture(&root);
    let mut sshd = SshdFixture::start(root.clone());
    let mut settings = Settings::default();
    settings.set_str("net:timeout", "5").unwrap();
    let fs: Arc<dyn RemoteFs> = Arc::new(
        SftpBackend::connect_with_auth(sshd.url(), settings, sshd.auth())
            .await
            .unwrap(),
    );
    let ptr = Arc::as_ptr(&fs);
    let sub = fs.cwd("sub1").await.unwrap();
    assert_eq!(sub, format!("{}/sub1", root.display()));
    fs.close().await.unwrap();
    fs.close().await.unwrap();
    assert!(matches!(fs.pwd().await, Err(Error::NotConnected(_))));
    fs.reconnect().await.expect("reconnect");
    assert_eq!(
        Arc::as_ptr(&fs),
        ptr,
        "outer Arc identity must be preserved"
    );
    assert_eq!(fs.pwd().await.unwrap(), sub);
    fs.noop().await.expect("keepalive after reconnect");
    fs.close().await.ok();
    sshd.kill();
}

#[tokio::test]
async fn disconnected_session_errors_are_retryable() {
    let root = fixture_root("disconnect");
    let _fixture = contract::setup_fixture(&root);
    let mut sshd = SshdFixture::start(root);
    let mut settings = Settings::default();
    settings.set_str("net:timeout", "2").unwrap();
    let fs = SftpBackend::connect_with_auth(sshd.url(), settings, sshd.auth())
        .await
        .unwrap();
    assert!(fs.noop().await.is_ok());
    sshd.kill();
    let err = fs.noop().await.expect_err("noop after server death");
    assert!(err.is_retryable(), "disconnect must be retryable: {err}");
}

#[tokio::test]
async fn custom_known_hosts_path_and_verify() {
    let root = fixture_root("custom-kh");
    let _fixture = contract::setup_fixture(&root);
    let sshd = SshdFixture::start(root);
    let verdict = moftp_sftp::known_hosts::check_host_key(
        "127.0.0.1",
        sshd.port,
        &sshd.host_public_key(),
        Some(&sshd.known_hosts),
        false,
    )
    .unwrap();
    assert_eq!(verdict, moftp_sftp::known_hosts::HostKeyVerdict::Trusted);
}
