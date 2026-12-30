//! B1.4: FTP keep-alive (`ftp:nop-interval` / `ftp:use-site-idle`) during a
//! stalled data transfer, without breaking control-channel serialization.

use std::sync::Arc;
use std::time::Duration;

use moftp_core::fs::FinishableRead;
use moftp_core::settings::Settings;
use moftp_core::types::ConnectionUrl;
use moftp_core::RemoteFs;
use moftp_ftp::{keepalive_spec, FtpBackend};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

struct SlowFtpServer {
    addr: std::net::SocketAddr,
    commands: Arc<Mutex<Vec<String>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl SlowFtpServer {
    async fn start(data_delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let cmds = Arc::clone(&commands);
        let handle = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (read, write) = stream.into_split();
            let write = Arc::new(Mutex::new(write));
            let mut lines = BufReader::new(read).lines();
            let mut w0 = write.lock().await;
            w0.write_all(b"220 Ready\r\n").await.unwrap();
            drop(w0);
            let mut passive: Option<TcpListener> = None;
            while let Ok(Some(line)) = lines.next_line().await {
                let line = line.trim().to_string();
                let verb = line
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_uppercase();
                cmds.lock().await.push(line.clone());
                let mut w = write.lock().await;
                match verb.as_str() {
                    "USER" => {
                        w.write_all(b"331 Password required\r\n").await.unwrap();
                    }
                    "PASS" => {
                        w.write_all(b"230 Logged in\r\n").await.unwrap();
                    }
                    "TYPE" | "OPTS" => {
                        w.write_all(b"200 Ok\r\n").await.unwrap();
                    }
                    "FEAT" => {
                        w.write_all(b"211-Features\r\n UTF8\r\n211 End\r\n")
                            .await
                            .unwrap();
                    }
                    "PWD" => {
                        w.write_all(b"257 \"/\" is current directory\r\n")
                            .await
                            .unwrap();
                    }
                    "PASV" => {
                        let dl = TcpListener::bind("127.0.0.1:0").await.unwrap();
                        let port = dl.local_addr().unwrap().port();
                        passive = Some(dl);
                        let resp = format!(
                            "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                            port >> 8,
                            port & 0xff
                        );
                        w.write_all(resp.as_bytes()).await.unwrap();
                    }
                    "NOOP" => {
                        w.write_all(b"200 NOOP ok\r\n").await.unwrap();
                    }
                    "SITE" => {
                        w.write_all(b"200 SITE ok\r\n").await.unwrap();
                    }
                    "SIZE" => {
                        w.write_all(b"213 5\r\n").await.unwrap();
                    }
                    "RETR" => {
                        let Some(dl) = passive.take() else {
                            w.write_all(b"425 Use PASV first\r\n").await.unwrap();
                            continue;
                        };
                        w.write_all(b"150 Opening data connection\r\n")
                            .await
                            .unwrap();
                        drop(w);
                        let ctrl = Arc::clone(&write);
                        tokio::spawn(async move {
                            let Ok((mut data, _)) = dl.accept().await else {
                                return;
                            };
                            tokio::time::sleep(data_delay).await;
                            if data.write_all(b"hello").await.is_ok() {
                                drop(data);
                                let mut w = ctrl.lock().await;
                                let _ = w.write_all(b"226 Transfer complete\r\n").await;
                            }
                        });
                    }
                    "QUIT" => {
                        w.write_all(b"221 Bye\r\n").await.unwrap();
                        break;
                    }
                    _ => {
                        w.write_all(b"502 Not implemented\r\n").await.unwrap();
                    }
                }
            }
        });
        Self {
            addr,
            commands,
            handle,
        }
    }

    fn url(&self) -> ConnectionUrl {
        format!("ftp://127.0.0.1:{}", self.addr.port())
            .parse()
            .unwrap()
    }

    async fn log(&self) -> Vec<String> {
        self.commands.lock().await.clone()
    }
}

impl Drop for SlowFtpServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[test]
fn keepalive_spec_follows_settings() {
    let s = Settings::default();
    assert_eq!(
        keepalive_spec(&s),
        Some((Duration::from_secs(120), "NOOP".to_string()))
    );
    let mut s = Settings::default();
    s.set_str("ftp:nop-interval", "0").unwrap();
    assert_eq!(keepalive_spec(&s), None);
    s.set_str("ftp:nop-interval", "2").unwrap();
    s.set_str("ftp:use-site-idle", "yes").unwrap();
    s.set_str("net:idle", "45").unwrap();
    assert_eq!(
        keepalive_spec(&s),
        Some((Duration::from_secs(2), "SITE IDLE 45".to_string()))
    );
}

async fn fetch_with_settings(settings: Settings) -> Vec<String> {
    let server = SlowFtpServer::start(Duration::from_millis(1200)).await;
    let backend = FtpBackend::connect(server.url(), settings).await.unwrap();
    let mut reader = backend.read_range("slow.txt", 0, None).await.unwrap();
    let mut data = Vec::new();
    reader.read_to_end(&mut data).await.unwrap();
    assert_eq!(data, b"hello");
    let ftp = (reader.as_mut().get_mut() as &mut dyn std::any::Any)
        .downcast_mut::<moftp_ftp::FtpReader>()
        .unwrap();
    FinishableRead::finish(ftp).await.unwrap();
    let log = server.log().await;
    backend.close().await.unwrap();
    log
}

#[tokio::test]
async fn nop_interval_sends_noop_during_idle_transfer() {
    let mut settings = Settings::default();
    settings.set_str("ftp:nop-interval", "1").unwrap();
    let log = fetch_with_settings(settings).await;
    assert!(log.iter().any(|c| c == "NOOP"), "{log:?}");
    assert!(log.iter().any(|c| c.starts_with("RETR ")), "{log:?}");
}

#[tokio::test]
async fn use_site_idle_sends_site_idle_during_idle_transfer() {
    let mut settings = Settings::default();
    settings.set_str("ftp:nop-interval", "1").unwrap();
    settings.set_str("ftp:use-site-idle", "yes").unwrap();
    settings.set_str("net:idle", "30").unwrap();
    let log = fetch_with_settings(settings).await;
    assert!(log.iter().any(|c| c == "SITE IDLE 30"), "{log:?}");
}
