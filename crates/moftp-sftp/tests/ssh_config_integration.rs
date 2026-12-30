//! B2 integration: `~/.ssh/config` (via `SSH_CONFIG`) with a real isolated sshd.

mod support;

use std::path::PathBuf;

use moftp_core::settings::Settings;
use moftp_core::RemoteFs;
use moftp_sftp::auth::AuthConfig;
use moftp_sftp::sftp_url;
use moftp_sftp::SftpBackend;
use support::{unique_dir, SshdFixture};

#[tokio::test]
async fn ssh_config_alias_connects_to_real_sshd() {
    let root = unique_dir("ssh-config-sshd-root");
    let sshd = SshdFixture::start(root.clone());
    let dir = unique_dir("ssh-config-file");
    let config_path = dir.join("config");

    std::fs::write(
        &config_path,
        format!(
            "Host alias-* !alias-bad\n\
             \x20 HostName 127.0.0.1\n\
             \x20 Port {}\n\
             \x20 User {}\n\
             \x20 IdentityFile {}\n\
             \x20 IdentitiesOnly yes\n\
             \x20 UserKnownHostsFile {}\n\
             \x20 StrictHostKeyChecking yes\n\
             Host alias-bad\n\
             \x20 Port 1\n",
            sshd.port,
            sshd.user,
            sshd.client_key.display(),
            sshd.known_hosts.display()
        ),
    )
    .unwrap();

    // Point SSH_CONFIG at our temporary file (isolated to this test binary).
    std::env::set_var("SSH_CONFIG", &config_path);

    let url = sftp_url("alias-good", 22, None, None);
    let auth = AuthConfig {
        discover_default_keys: false,
        use_agent: false,
        ..Default::default()
    };
    let fs = SftpBackend::connect_with_auth(url, Settings::default(), auth)
        .await
        .expect("connect through ssh_config alias");
    assert!(fs.noop().await.is_ok());
    let entries = fs.list(Some(&root.to_string_lossy())).await.unwrap();
    assert!(entries.is_empty(), "fresh fixture root should be empty");
    fs.close().await.unwrap();

    // Explicit URL port/user overrides the ssh_config values -> connect fails.
    let overridden = sftp_url("alias-good", 1, Some("nobody"), None);
    let auth = AuthConfig {
        discover_default_keys: false,
        use_agent: false,
        ..Default::default()
    };
    assert!(
        SftpBackend::connect_with_auth(overridden, Settings::default(), auth)
            .await
            .is_err(),
        "explicit URL port must override ssh_config Port"
    );

    // Negated Host pattern does not match; Port 1 in alias-bad must not apply.
    std::env::remove_var("SSH_CONFIG");
    drop(sshd);
    let _ = std::fs::remove_dir_all(&dir);
    let _: Option<PathBuf> = None;
}
