//! Integration tests for the FTP/FTPS backend using a self-contained Rust
//! async FTP server. Reuses the shared `RemoteFs` contract suite from core.

#[allow(dead_code)]
#[path = "../../moftp-core/tests/contract.rs"]
mod contract;
mod support;

use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use moftp_core::error::Error;
use moftp_core::fs::{FinishableRead, ReadAny, RemoteFs};
use moftp_core::settings::Settings;
use moftp_core::types::{ConnectionUrl, EntryKind, Protocol};
use moftp_ftp::{FtpBackend, FtpReader};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use tokio::net::TcpListener;

use support::{TestServer, TestServerConfig, TlsMode};

fn fixture_dir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    std::env::temp_dir().join(format!("moftp-ftp-{tag}-{}-{nanos}", std::process::id()))
}

async fn connected(server: &TestServer, protocol: Protocol, settings: Settings) -> FtpBackend {
    let proto_name = match protocol {
        Protocol::Ftp => "ftp",
        Protocol::Ftpes => "ftpes",
        Protocol::Ftps => "ftps",
        _ => unreachable!(),
    };
    let url = ConnectionUrl::parse_with_default(
        &server.url(proto_name, Some("testuser"), Some("testpass")),
        Protocol::Ftp,
    )
    .unwrap();
    FtpBackend::connect(url, settings)
        .await
        .unwrap_or_else(|e| panic!("connect {proto_name}: {e}"))
}

#[tokio::test]
async fn plain_ftp_contract_pasv() {
    let root = fixture_dir("pasv");
    let fixture = contract::setup_fixture(&root);
    let mut settings = Settings::default();
    settings.set_str("ftp:prefer-epsv", "no").unwrap();
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let fs = connected(&server, Protocol::Ftp, settings).await;
    assert!(fs.caps().mlsd);
    assert!(fs.caps().rest_download);
    assert!(fs.caps().rest_upload);
    assert!(fs.caps().size);
    assert!(fs.caps().mdtm);
    assert!(fs.caps().utf8);
    assert!(!fs.caps().tls);
    let log = server.command_log().await;
    assert!(log.iter().any(|c| c.starts_with("OPTS UTF8 ON")), "{log:?}");
    assert!(log.iter().any(|c| c.starts_with("TYPE I")), "{log:?}");
    contract::run_fs_contract(&fs, &fixture).await;
    let log = server.command_log().await;
    assert!(log.iter().any(|c| c.starts_with("PASV")), "{log:?}");
    fs.close().await.ok();
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn plain_ftp_contract_epsv() {
    let root = fixture_dir("epsv");
    let fixture = contract::setup_fixture(&root);
    let mut settings = Settings::default();
    settings.set_str("ftp:prefer-epsv", "yes").unwrap();
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let fs = connected(&server, Protocol::Ftp, settings).await;
    contract::run_fs_contract(&fs, &fixture).await;
    assert!(server
        .command_log()
        .await
        .iter()
        .any(|c| c.starts_with("EPSV")));
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn epsv_falls_back_to_pasv() {
    let root = fixture_dir("epsv-fallback");
    let _fixture = contract::setup_fixture(&root);
    let mut settings = Settings::default();
    settings.set_str("ftp:prefer-epsv", "yes").unwrap();
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        epsv_supported: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let fs = connected(&server, Protocol::Ftp, settings).await;
    let entries = fs.list(None).await.unwrap();
    assert!(entries.iter().any(|e| e.name == "README.txt"));
    let log = server.command_log().await;
    assert!(log.iter().any(|c| c.starts_with("EPSV")), "{log:?}");
    assert!(log.iter().any(|c| c.starts_with("PASV")), "{log:?}");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn mlsd_disabled_uses_posix_list() {
    let root = fixture_dir("no-mlsd");
    let fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        allow_mlsd: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let fs = connected(&server, Protocol::Ftp, Settings::default()).await;
    assert!(!fs.caps().mlsd);
    contract::run_fs_contract(&fs, &fixture).await;
    let log = server.command_log().await;
    assert!(log.iter().any(|c| c.starts_with("LIST")), "{log:?}");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn explicit_ftpes_contract() {
    let root = fixture_dir("ftpes");
    let fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        tls: Some(TlsMode::Explicit),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut settings = Settings::default();
    let ca_path = root.join("ca.pem");
    std::fs::write(&ca_path, server.cert_pem.as_ref().unwrap()).unwrap();
    settings
        .set_str("ssl:ca-file", &ca_path.to_string_lossy())
        .unwrap();
    let fs = connected(&server, Protocol::Ftpes, settings).await;
    assert!(fs.caps().tls);
    let log = server.command_log().await;
    assert!(log.iter().any(|c| c.starts_with("AUTH TLS")), "{log:?}");
    assert!(log.iter().any(|c| c.starts_with("PBSZ 0")), "{log:?}");
    assert!(log.iter().any(|c| c.starts_with("PROT P")), "{log:?}");
    contract::run_fs_contract(&fs, &fixture).await;
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn implicit_ftps_contract() {
    let root = fixture_dir("ftps");
    let fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        tls: Some(TlsMode::Implicit),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut settings = Settings::default();
    settings.set_str("ssl:verify-certificate", "no").unwrap();
    let fs = connected(&server, Protocol::Ftps, settings).await;
    assert!(fs.caps().tls);
    contract::run_fs_contract(&fs, &fixture).await;
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn ssl_force_without_auth_tls_is_rejected() {
    let root = fixture_dir("ssl-force");
    let _fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut settings = Settings::default();
    settings.set_str("ftp:ssl-force", "yes").unwrap();
    let url = ConnectionUrl::parse_with_default(
        &server.url("ftp", Some("testuser"), Some("testpass")),
        Protocol::Ftp,
    )
    .unwrap();
    let err = FtpBackend::connect(url, settings)
        .await
        .err()
        .expect("must fail");
    assert!(matches!(err, Error::Auth(_)), "{err}");
    assert!(err.to_string().contains("AUTH TLS"), "{err}");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn active_mode_port_and_eprt() {
    // IPv4 active mode (PORT)
    let root = fixture_dir("active4");
    let _fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut settings = Settings::default();
    settings.set_str("ftp:passive-mode", "no").unwrap();
    let fs = connected(&server, Protocol::Ftp, settings).await;
    let entries = fs.list(None).await.unwrap();
    assert!(entries.iter().any(|e| e.name == "resume.bin"));
    let mut data = fs.read_range("README.txt", 0, None).await.unwrap();
    let mut buf = Vec::new();
    data.read_to_end(&mut buf).await.unwrap();
    assert_eq!(buf, b"moftp test!\n");
    drop(data);
    let log = server.command_log().await;
    assert!(log.iter().any(|c| c.starts_with("PORT ")), "{log:?}");
    fs.close().await.ok();
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);

    // IPv6 active mode (EPRT) + EPSV
    let root6 = fixture_dir("ipv6-active");
    let _fixture6 = contract::setup_fixture(&root6);
    let server6 = TestServer::start(TestServerConfig {
        root: root6.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut settings6 = Settings::default();
    settings6.set_str("ftp:passive-mode", "no").unwrap();
    let fs6 = connected(&server6, Protocol::Ftp, settings6).await;
    let mut data6 = fs6.read_range("README.txt", 0, None).await.unwrap();
    let mut buf6 = Vec::new();
    data6.read_to_end(&mut buf6).await.unwrap();
    assert_eq!(buf6, b"moftp test!\n");
    drop(data6);
    let log6 = server6.command_log().await;
    assert!(log6.iter().any(|c| c.starts_with("EPRT |")), "{log6:?}");
    fs6.close().await.ok();
    server6.shutdown();
    let _ = std::fs::remove_dir_all(&root6);

    // IPv6 passive mode (EPSV) full contract
    let root6b = fixture_dir("ipv6-passive");
    let fixture6b = contract::setup_fixture(&root6b);
    let server6b = TestServer::start(TestServerConfig {
        root: root6b.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let fs6b = connected(&server6b, Protocol::Ftp, Settings::default()).await;
    contract::run_fs_contract(&fs6b, &fixture6b).await;
    assert!(server6b
        .command_log()
        .await
        .iter()
        .any(|c| c.starts_with("EPSV")));
    server6b.shutdown();
    let _ = std::fs::remove_dir_all(&root6b);
}

#[tokio::test]
async fn pasv_address_mismatch_and_fix() {
    let root = fixture_dir("pasv-mismatch");
    let _fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        pasv_ip_override: Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
        ..Default::default()
    })
    .await
    .unwrap();

    // Default fix-pasv-address=yes reconnects to the control connection host.
    let fs = connected(&server, Protocol::Ftp, Settings::default()).await;
    assert!(fs.list(None).await.is_ok());

    // fix-pasv-address=no rejects the mismatched address (FTP bounce protection).
    let mut settings = Settings::default();
    settings.set_str("ftp:fix-pasv-address", "no").unwrap();
    let fs_strict = connected(&server, Protocol::Ftp, settings).await;
    let err = fs_strict.list(None).await.expect_err("must reject");
    assert!(
        err.to_string().contains("PASV address") || err.to_string().contains("Connection"),
        "{err}"
    );
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn rest_disabled_handling() {
    let root = fixture_dir("no-rest");
    let _fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        allow_rest: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let fs = connected(&server, Protocol::Ftp, Settings::default()).await;
    assert!(!fs.caps().rest_download);
    assert!(!fs.caps().rest_upload);
    // REST is refused, so offset>0 download must fail cleanly.
    assert!(fs.read_range("resume.bin", 10, Some(5)).await.is_err());
    // Upload resume falls back to APPE.
    let n = fs
        .write_from("appended.bin", 10, Box::pin(Cursor::new(b"hello".to_vec())))
        .await
        .unwrap();
    assert_eq!(n, 5);
    assert_eq!(fs.size("appended.bin").await.unwrap(), 5);
    assert!(server
        .command_log()
        .await
        .iter()
        .any(|c| c.starts_with("APPE ")));
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn raw_command_injection_and_multiline() {
    let root = fixture_dir("raw");
    let _fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let fs = connected(&server, Protocol::Ftp, Settings::default()).await;
    let feat = fs.raw_command("FEAT").await.unwrap();
    assert!(feat.contains("211-Features"), "{feat}");
    assert!(feat.contains("MLSD"), "{feat}");
    let err = fs
        .raw_command("NOOP\r\nDELE README.txt")
        .await
        .expect_err("CRLF injection must fail");
    assert!(matches!(err, Error::Command(_)), "{err}");
    assert!(root.join("README.txt").exists());
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn anonymous_login_uses_settings() {
    let root = fixture_dir("anon");
    let _fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        user: "myanon".into(),
        pass: "myanon-pass".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut settings = Settings::default();
    settings.set_str("ftp:anon-user", "myanon").unwrap();
    settings.set_str("ftp:anon-pass", "myanon-pass").unwrap();
    let url =
        ConnectionUrl::parse_with_default(&server.url("ftp", None, None), Protocol::Ftp).unwrap();
    let fs = FtpBackend::connect(url, settings).await.unwrap();
    assert_eq!(fs.pwd().await.unwrap(), "/");
    let log = server.command_log().await;
    assert!(log.contains(&"USER myanon".to_string()), "{log:?}");
    assert!(log.contains(&"PASS myanon-pass".to_string()), "{log:?}");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn cwd_cache_and_path_fallback() {
    let root = fixture_dir("cwd");
    let _fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let fs = connected(&server, Protocol::Ftp, Settings::default()).await;
    assert_eq!(fs.cwd("sub1/").await.unwrap(), "/sub1");
    assert_eq!(fs.pwd().await.unwrap(), "/sub1");
    assert_eq!(fs.cwd("..").await.unwrap(), "/");
    assert_eq!(fs.cdup().await.unwrap(), "/");
    let entries = fs.list(Some("/sub1/")).await.unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(fs.pwd().await.unwrap(), "/");
    // raw CWD must keep the cwd cache in sync
    fs.raw_command("CWD sub2").await.unwrap();
    assert_eq!(fs.pwd().await.unwrap(), "/sub2");
    // stat trailing slash returns Dir
    assert_eq!(fs.stat("sub1/").await.unwrap().kind, EntryKind::Dir);
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn connect_timeout_on_stalled_server() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _accept = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let mut settings = Settings::default();
    settings.set_str("connect:timeout", "1").unwrap();
    let url = ConnectionUrl::parse_with_default(
        &format!("ftp://127.0.0.1:{}", addr.port()),
        Protocol::Ftp,
    )
    .unwrap();
    let err = tokio::time::timeout(Duration::from_secs(4), FtpBackend::connect(url, settings))
        .await
        .expect("connect must not hang")
        .err()
        .expect("must time out");
    assert!(matches!(err, Error::Timeout), "{err}");
}

/// A reader that stalls after producing a few bytes, to trigger the data idle timeout.
struct StallingReader {
    sent: usize,
}

impl AsyncRead for StallingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.sent >= 4 {
            return Poll::Pending;
        }
        let n = (buf.remaining()).min(4 - self.sent);
        buf.put_slice(&vec![b'x'; n]);
        self.sent += n;
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn data_idle_timeout_sends_abor() {
    let root = fixture_dir("abor");
    let _fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut settings = Settings::default();
    settings.set_str("xfer:timeout", "1").unwrap();
    settings.set_str("net:timeout", "1").unwrap();
    let fs = Arc::new(connected(&server, Protocol::Ftp, settings).await);
    let err = fs
        .write_from("stalled.bin", 0, Box::pin(StallingReader { sent: 0 }))
        .await
        .expect_err("idle timeout");
    assert!(matches!(err, Error::Timeout) || err.is_retryable(), "{err}");
    // Give the ABOR spawn a moment to send before inspecting the log.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let log = server.command_log().await;
    assert!(log.iter().any(|c| c.starts_with("ABOR")), "{log:?}");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn symlink_uses_site_symlink() {
    let root = fixture_dir("symlink");
    let _fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        site_symlink: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let fs = connected(&server, Protocol::Ftp, Settings::default()).await;
    fs.symlink("README.txt", "link.txt").await.unwrap();
    assert!(root.join("link.txt").is_symlink());
    assert!(matches!(
        fs.readlink("link.txt").await,
        Err(Error::Unsupported(_))
    ));
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn check_hostname_false_still_verifies_chain() {
    let root = fixture_dir("no-hostname");
    let _fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        tls: Some(TlsMode::Explicit),
        ..Default::default()
    })
    .await
    .unwrap();
    let ca_path = root.join("ca.pem");
    std::fs::write(&ca_path, server.cert_pem.as_ref().unwrap()).unwrap();
    let mut settings = Settings::default();
    settings
        .set_str("ssl:ca-file", &ca_path.to_string_lossy())
        .unwrap();
    settings.set_str("ssl:check-hostname", "no").unwrap();
    let fs = connected(&server, Protocol::Ftpes, settings).await;
    assert!(fs.list(None).await.is_ok());
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn mdtm_is_utc() {
    let root = fixture_dir("mdtm");
    let _fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let fs = connected(&server, Protocol::Ftp, Settings::default()).await;
    let t = fs.mdtm("README.txt").await.unwrap().unwrap();
    assert_eq!(t.timestamp() as u64, contract::FIXTURE_MTIME.as_secs());
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn mlsd_symlink_facts_report_link_and_target() {
    let root = fixture_dir("mlsd-slink");
    let _fixture = contract::setup_fixture(&root);
    std::os::unix::fs::symlink("README.txt", root.join("link.txt")).unwrap();
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        mlsd_slink_facts: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let fs = connected(&server, Protocol::Ftp, Settings::default()).await;
    let entries = fs.list(None).await.unwrap();
    let link = entries.iter().find(|e| e.name == "link.txt").unwrap();
    assert_eq!(link.kind, EntryKind::Link);
    assert_eq!(link.link_target.as_deref(), Some("README.txt"));
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn list_options_are_sent_with_list_fallback() {
    let root = fixture_dir("list-options");
    let _fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        allow_mlsd: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let mut settings = Settings::default();
    settings.set_str("ftp:list-options", "-a").unwrap();
    let fs = connected(&server, Protocol::Ftp, settings).await;
    assert!(fs.list(None).await.is_ok());
    let cmds = server.commands.lock().await.clone();
    assert!(
        cmds.iter().any(|c| c.starts_with("LIST -a")),
        "expected LIST with ftp:list-options, got {cmds:?}"
    );
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn mlsd_without_slink_facts_cross_checks_posix_list() {
    let root = fixture_dir("posix-cross-check");
    let _fixture = contract::setup_fixture(&root);
    std::os::unix::fs::symlink("README.txt", root.join("link.txt")).unwrap();
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        allow_mlsd: true,
        posix_list_feat: true,
        mlsd_slink_facts: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let fs = connected(&server, Protocol::Ftp, Settings::default()).await;
    let entries = fs.list(None).await.unwrap();
    let link = entries.iter().find(|e| e.name == "link.txt").unwrap();
    assert_eq!(link.kind, EntryKind::Link);
    assert_eq!(link.link_target.as_deref(), Some("README.txt"));
    assert_eq!(link.size, Some("README.txt".len() as u64));
    let cmds = server.commands.lock().await.clone();
    assert!(
        cmds.iter().any(|c| c.starts_with("LIST -la")),
        "expected POSIX LIST -la cross-check, got {cmds:?}"
    );
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn reader_finish_completes_transfer_and_releases_control() {
    let root = fixture_dir("finish");
    let _fixture = contract::setup_fixture(&root);
    let server = TestServer::start(TestServerConfig {
        root: root.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let fs = connected(&server, Protocol::Ftp, Settings::default()).await;
    let mut reader = fs.read_range("README.txt", 0, None).await.unwrap();
    let mut data = Vec::new();
    reader.read_to_end(&mut data).await.unwrap();
    assert_eq!(data, b"moftp test!\n");
    let obj: &mut dyn ReadAny = reader.as_mut().get_mut();
    let ftp = (obj as &mut dyn std::any::Any)
        .downcast_mut::<FtpReader>()
        .expect("FTP reader");
    FinishableRead::finish(ftp).await.unwrap();
    // A second finish is idempotent, and the next control command succeeds
    // without having to drain a pending transfer reply.
    FinishableRead::finish(ftp).await.unwrap();
    fs.noop().await.unwrap();

    // Limited reads must also finalize cleanly.
    let mut reader = fs.read_range("README.txt", 0, Some(5)).await.unwrap();
    let mut data = Vec::new();
    reader.read_to_end(&mut data).await.unwrap();
    assert_eq!(data, b"moftp");
    let obj: &mut dyn ReadAny = reader.as_mut().get_mut();
    let ftp = (obj as &mut dyn std::any::Any)
        .downcast_mut::<FtpReader>()
        .expect("FTP reader");
    FinishableRead::finish(ftp).await.unwrap();
    fs.noop().await.unwrap();
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}
