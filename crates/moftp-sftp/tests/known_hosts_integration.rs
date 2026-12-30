//! B3 integration: auto-confirm learns a real sshd host key and enforces mismatches.

mod support;

use moftp_core::settings::Settings;
use moftp_core::RemoteFs;
use moftp_sftp::auth::AuthConfig;
use moftp_sftp::known_hosts::HostKeyVerdict;
use moftp_sftp::sftp_url;
use moftp_sftp::SftpBackend;
use support::{unique_dir, SshdFixture};

#[tokio::test]
async fn auto_confirm_learns_then_verifies_and_rejects_changed_key() {
    let root = unique_dir("b3-sshd-root");
    let sshd = SshdFixture::start(root);
    let kh_path = sshd.dir.join("learned_known_hosts");
    assert!(!kh_path.exists());

    let auth = AuthConfig {
        identity: Some(sshd.client_key.clone()),
        known_hosts: Some(kh_path.clone()),
        discover_default_keys: false,
        use_agent: false,
        auto_confirm: true,
        ..Default::default()
    };
    let url = sftp_url("127.0.0.1", sshd.port, Some(&sshd.user), None);
    let fs = SftpBackend::connect_with_auth(url.clone(), Settings::default(), auth)
        .await
        .expect("auto-confirm accepts and learns unknown host key");
    assert!(fs.noop().await.is_ok());
    fs.close().await.unwrap();

    let learned = std::fs::read_to_string(&kh_path).expect("known_hosts written");
    assert_eq!(
        learned.trim(),
        moftp_sftp::known_hosts::format_known_hosts_line(
            "127.0.0.1",
            sshd.port,
            &sshd.host_public_key()
        )
        .trim()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&kh_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "learned known_hosts must be 0600");
    }

    // Second connection with verification enabled succeeds without auto-confirm.
    let mut strict_settings = Settings::default();
    strict_settings.set_str("sftp:auto-confirm", "no").unwrap();
    let strict_auth = AuthConfig {
        identity: Some(sshd.client_key.clone()),
        known_hosts: Some(kh_path.clone()),
        discover_default_keys: false,
        use_agent: false,
        ..Default::default()
    };
    let fs = SftpBackend::connect_with_auth(url.clone(), strict_settings.clone(), strict_auth)
        .await
        .expect("learned host key is trusted on second connect");
    assert!(fs.noop().await.is_ok());
    fs.close().await.unwrap();

    // A different key for the same host:port is rejected even with auto-confirm.
    let other = moftp_sftp::known_hosts::check_host_key(
        "127.0.0.1",
        sshd.port,
        &sshd.host_public_key(),
        Some(&kh_path),
        false,
    );
    assert_eq!(other.unwrap(), HostKeyVerdict::Trusted);

    // Replace the learned entry with a different (wrong) public key.
    let wrong_key = russh::keys::parse_public_key_base64(
        "AAAAC3NzaC1lZDI1NTE5AAAAINdOU8LLIeuPmyRj7xSbKSj0m32scPHHhZLAwEXnf0j+",
    )
    .unwrap();
    std::fs::write(
        &kh_path,
        moftp_sftp::known_hosts::format_known_hosts_line("127.0.0.1", sshd.port, &wrong_key),
    )
    .unwrap();
    let mismatch_auth = AuthConfig {
        identity: Some(sshd.client_key.clone()),
        known_hosts: Some(kh_path.clone()),
        discover_default_keys: false,
        use_agent: false,
        auto_confirm: true,
        ..Default::default()
    };
    let err = SftpBackend::connect_with_auth(url, Settings::default(), mismatch_auth)
        .await
        .expect_err("mismatched host key must be rejected even with auto-confirm");
    assert!(
        format!("{err}").contains("mismatch") || format!("{err}").contains("changed"),
        "unexpected error: {err}"
    );
}
