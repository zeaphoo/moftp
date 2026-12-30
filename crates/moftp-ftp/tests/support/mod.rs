//! Self-contained minimal async FTP/FTPS server used by the contract tests.
//! No external daemon or Python dependency is required.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, UNIX_EPOCH};

use chrono::{DateTime, Datelike, Timelike, Utc};
use rcgen::generate_simple_self_signed;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_rustls::TlsAcceptor;
use tracing::debug;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsMode {
    Explicit,
    Implicit,
}

#[derive(Debug, Clone)]
pub struct TestServerConfig {
    pub root: PathBuf,
    pub user: String,
    pub pass: String,
    pub tls: Option<TlsMode>,
    pub allow_mlsd: bool,
    /// Advertise MLST `perm*` in FEAT (POSIX LIST -l capability).
    pub posix_list_feat: bool,
    /// Emit `type=OS.unix=slink:*` in MLSD (false emulates pyftpdlib).
    pub mlsd_slink_facts: bool,
    pub allow_rest: bool,
    pub epsv_supported: bool,
    /// Override the IP printed in PASV (to exercise `ftp:fix-pasv-address`).
    pub pasv_ip_override: Option<IpAddr>,
    pub site_chmod: bool,
    pub site_symlink: bool,
}

impl Default for TestServerConfig {
    fn default() -> Self {
        Self {
            root: std::env::temp_dir().join("moftp-ftp-test-default"),
            user: "testuser".into(),
            pass: "testpass".into(),
            tls: None,
            allow_mlsd: true,
            posix_list_feat: false,
            mlsd_slink_facts: true,
            allow_rest: true,
            epsv_supported: true,
            pasv_ip_override: None,
            site_chmod: true,
            site_symlink: false,
        }
    }
}

pub struct TestServer {
    pub addr: SocketAddr,
    pub cert_pem: Option<Vec<u8>>,
    pub commands: Arc<Mutex<Vec<String>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl TestServer {
    pub async fn start(cfg: TestServerConfig) -> Result<Self, String> {
        std::fs::create_dir_all(&cfg.root).map_err(|e| e.to_string())?;
        let bind_ip = if cfg.root.to_string_lossy().contains("ipv6") {
            IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        } else {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        };
        let listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))
            .await
            .map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;

        let (cert_pem, acceptor) = match cfg.tls {
            Some(_) => {
                let key = generate_simple_self_signed(vec![
                    "localhost".into(),
                    "127.0.0.1".into(),
                    "::1".into(),
                ])
                .map_err(|e| e.to_string())?;
                let cert_der = CertificateDer::from(key.cert.der().to_vec());
                let key_der = PrivateKeyDer::try_from(key.signing_key.serialize_der())
                    .map_err(|e| format!("key: {e}"))?;
                let mut roots = rustls::RootCertStore::empty();
                roots.add(cert_der.clone()).map_err(|e| e.to_string())?;
                #[allow(deprecated)]
                let mut server_cfg = ServerConfig::builder()
                    .with_no_client_auth()
                    .with_single_cert(vec![cert_der], key_der)
                    .map_err(|e| e.to_string())?;
                // FTPS clients may not resume TLS sessions for data channels.
                server_cfg.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
                (
                    Some(key.cert.pem().into_bytes()),
                    Some(TlsAcceptor::from(Arc::new(server_cfg))),
                )
            }
            None => (None, None),
        };

        let commands = Arc::new(Mutex::new(Vec::new()));
        let cfg = Arc::new(cfg);
        let commands_clone = Arc::clone(&commands);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let cfg = Arc::clone(&cfg);
                let commands = Arc::clone(&commands_clone);
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_client(stream, cfg, commands, acceptor).await {
                        debug!("ftp test server session ended: {e}");
                    }
                });
            }
        });
        Ok(Self {
            addr,
            cert_pem,
            commands,
            handle,
        })
    }

    pub fn url(&self, protocol: &str, user: Option<&str>, pass: Option<&str>) -> String {
        let mut s = format!("{protocol}://");
        if let Some(u) = user {
            s.push_str(u);
            if let Some(p) = pass {
                s.push(':');
                s.push_str(p);
            }
            s.push('@');
        }
        if self.addr.is_ipv6() {
            s.push_str(&format!("[{}]:{}", self.addr.ip(), self.addr.port()));
        } else {
            s.push_str(&self.addr.to_string());
        }
        s
    }

    pub async fn command_log(&self) -> Vec<String> {
        self.commands.lock().await.clone()
    }

    pub fn shutdown(self) {
        self.handle.abort();
    }
}

enum Io {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
}

impl Io {
    fn local_addr(&self) -> Option<SocketAddr> {
        match self {
            Io::Plain(s) => s.local_addr().ok(),
            Io::Tls(s) => s.get_ref().0.local_addr().ok(),
        }
    }
}

impl AsyncRead for Io {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Io::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Io::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Io {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match &mut *self {
            Io::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Io::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Io::Plain(s) => Pin::new(s).poll_flush(cx),
            Io::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Io::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Io::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

struct Session {
    user: Option<String>,
    cwd: String,
    rest: Option<u64>,
    passive: Option<TcpListener>,
    active: Option<SocketAddr>,
    data_tls: bool,
    rnfr: Option<String>,
    logged_in: bool,
}

fn resolve_path(root: &Path, cwd: &str, arg: &str) -> Result<(String, PathBuf), String> {
    let combined = if arg.starts_with('/') {
        arg.to_string()
    } else if arg.is_empty() || arg == "." {
        cwd.to_string()
    } else {
        format!("{}/{}", cwd.trim_end_matches('/'), arg)
    };
    let mut parts = Vec::new();
    for seg in combined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let virtual_path = format!("/{}", parts.join("/"));
    let mut fs_path = root.to_path_buf();
    for seg in &parts {
        if seg.contains('/') || seg.contains('\\') {
            return Err("553 invalid path".into());
        }
        fs_path.push(seg);
    }
    Ok((virtual_path, fs_path))
}

fn mtime_utc(meta: &std::fs::Metadata) -> DateTime<Utc> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| DateTime::<Utc>::from_timestamp(d.as_secs() as i64, 0))
        .unwrap_or_else(Utc::now)
}

fn mdtm_string(t: DateTime<Utc>) -> String {
    format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}",
        t.year(),
        t.month(),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

fn perms_of(meta: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        if meta.is_dir() {
            0o755
        } else {
            0o644
        }
    }
}

fn mlsd_line(
    name: &str,
    meta: &std::fs::Metadata,
    target: Option<&str>,
    slink_facts: bool,
) -> String {
    let kind = if let Some(t) = target.filter(|_| slink_facts) {
        format!("type=OS.unix=slink:{t}")
    } else if meta.is_dir() {
        "type=dir".into()
    } else {
        "type=file".into()
    };
    let size = if meta.is_dir() {
        String::new()
    } else {
        format!("size={};", meta.len())
    };
    format!(
        "{kind};{size}modify={};UNIX.mode={:04o}; {name}\r\n",
        mdtm_string(mtime_utc(meta)),
        perms_of(meta)
    )
}

fn posix_line(name: &str, meta: &std::fs::Metadata, target: Option<&str>) -> String {
    let (kind, perms) = if let Some(_t) = target {
        ('l', 0o120777u32)
    } else if meta.is_dir() {
        ('d', 0o040000 | perms_of(meta))
    } else {
        ('-', 0o100000 | perms_of(meta))
    };
    let mode: String = (0..9)
        .map(|i| {
            let bit = 1 << (8 - i);
            let c = match (i % 3, perms & bit != 0) {
                (0, true) => 'r',
                (1, true) => 'w',
                (2, true) => 'x',
                _ => '-',
            };
            if perms & 0o4000 != 0 && i == 2 {
                return if c == 'x' { 's' } else { 'S' };
            }
            c
        })
        .collect();
    let size = if meta.is_dir() { 4096 } else { meta.len() };
    let t = mtime_utc(meta);
    let name = match target {
        Some(t) => format!("{name} -> {t}"),
        None => name.to_string(),
    };
    format!(
        "{kind}{mode} 1 owner group {size} {:04}-{:02}-{:02} {:02}:{:02} {name}\r\n",
        t.year(),
        t.month(),
        t.day(),
        t.hour(),
        t.minute()
    )
}

fn list_dir_lines(
    root: &Path,
    vdir: &str,
    mlsd: bool,
    slink_facts: bool,
) -> Result<String, String> {
    let fs_dir = root.join(vdir.trim_start_matches('/'));
    let mut items = Vec::new();
    for entry in std::fs::read_dir(&fs_dir).map_err(|e| format!("550 {e}"))? {
        let entry = entry.map_err(|e| format!("550 {e}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = match std::fs::symlink_metadata(entry.path()) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let target = if meta.file_type().is_symlink() {
            std::fs::read_link(entry.path())
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        } else {
            None
        };
        items.push((name, meta, target));
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::new();
    for (name, meta, target) in items {
        if mlsd {
            out.push_str(&mlsd_line(&name, &meta, target.as_deref(), slink_facts));
        } else {
            out.push_str(&posix_line(&name, &meta, target.as_deref()));
        }
    }
    Ok(out)
}

async fn handle_client(
    stream: TcpStream,
    cfg: Arc<TestServerConfig>,
    commands: Arc<Mutex<Vec<String>>>,
    acceptor: Option<TlsAcceptor>,
) -> Result<(), String> {
    let mut io = Io::Plain(stream);
    if cfg.tls == Some(TlsMode::Implicit) {
        let acc = acceptor.as_ref().ok_or("missing TLS acceptor")?;
        let plain = match io {
            Io::Plain(s) => s,
            Io::Tls(_) => return Err("already TLS".into()),
        };
        io = Io::Tls(Box::new(
            acc.accept(plain).await.map_err(|e| e.to_string())?,
        ));
    }

    let mut session = Session {
        user: None,
        cwd: "/".into(),
        rest: None,
        passive: None,
        active: None,
        data_tls: cfg.tls == Some(TlsMode::Implicit),
        rnfr: None,
        logged_in: false,
    };

    // Greeting
    send(&mut io, "220 moftp test server ready\r\n").await?;

    let mut line_buf = Vec::new();
    loop {
        let n = read_control_line(&mut io, &mut line_buf)
            .await
            .map_err(|e| format!("control read: {e}"))?;
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&line_buf)
            .trim_end_matches(['\r', '\n'])
            .to_string();
        commands.lock().await.push(line.to_string());
        let (verb, arg) = match line.split_once(' ') {
            Some((v, a)) => (v.to_ascii_uppercase(), a.trim()),
            None => (line.to_ascii_uppercase(), ""),
        };
        debug!("test server <- {verb} {arg}");

        match verb.as_str() {
            "QUIT" => {
                send(&mut io, "221 Goodbye\r\n").await?;
                break;
            }
            "AUTH" => {
                if cfg.tls != Some(TlsMode::Explicit) || !arg.eq_ignore_ascii_case("TLS") {
                    send(&mut io, "502 AUTH not available\r\n").await?;
                    continue;
                }
                send(&mut io, "234 AUTH TLS OK\r\n").await?;
                let acc = acceptor.as_ref().ok_or("missing TLS acceptor")?;
                let plain = match io {
                    Io::Plain(s) => s,
                    Io::Tls(_) => return Err("already TLS".into()),
                };
                io = Io::Tls(Box::new(
                    acc.accept(plain).await.map_err(|e| e.to_string())?,
                ));
            }
            "PBSZ" => send(&mut io, "200 PBSZ=0\r\n").await?,
            "PROT" => {
                session.data_tls = arg.eq_ignore_ascii_case("P");
                send(&mut io, "200 Data protection level set\r\n").await?;
            }
            "USER" => {
                session.user = Some(arg.to_string());
                send(&mut io, "331 Password required\r\n").await?;
            }
            "PASS" => {
                if session.user.as_deref() == Some(cfg.user.as_str()) && arg == cfg.pass {
                    session.logged_in = true;
                    send(&mut io, "230 Logged in\r\n").await?;
                } else {
                    send(&mut io, "530 Login incorrect\r\n").await?;
                }
            }
            "FEAT" => {
                let mut feat = String::from("211-Features:\r\n");
                if cfg.allow_mlsd {
                    feat.push_str(" MLSD\r\n");
                    if cfg.posix_list_feat {
                        feat.push_str(" MLST perm*;size*;modify*;UNIX.mode*;type*\r\n");
                    } else {
                        feat.push_str(" MLST size*;modify*;UNIX.mode*;type*\r\n");
                    }
                }
                feat.push_str(" SIZE\r\n MDTM\r\n UTF8\r\n");
                if cfg.allow_rest {
                    feat.push_str(" REST STREAM\r\n");
                }
                if cfg.epsv_supported {
                    feat.push_str(" EPSV\r\n");
                }
                feat.push_str(" EPRT\r\n");
                if cfg.tls == Some(TlsMode::Explicit) {
                    feat.push_str(" AUTH TLS\r\n PBSZ\r\n PROT\r\n");
                }
                feat.push_str("211 END\r\n");
                send(&mut io, &feat).await?;
            }
            "SYST" => send(&mut io, "215 UNIX Type: L8\r\n").await?,
            "OPTS" => send(&mut io, "200 OK\r\n").await?,
            "TYPE" => send(&mut io, "200 Type set\r\n").await?,
            "NOOP" => send(&mut io, "200 NOOP ok\r\n").await?,
            "ABOR" => send(&mut io, "226 Abort successful\r\n").await?,
            "PWD" => {
                send(
                    &mut io,
                    &format!("257 \"{}\" is current directory\r\n", session.cwd),
                )
                .await?
            }
            "CWD" => match resolve_path(&cfg.root, &session.cwd, arg) {
                Ok((vpath, fpath)) if fpath.is_dir() => {
                    session.cwd = vpath;
                    send(&mut io, "250 Directory changed\r\n").await?;
                }
                _ => send(&mut io, "550 No such directory\r\n").await?,
            },
            "CDUP" => {
                let parent = resolve_path(&cfg.root, &session.cwd, "..")
                    .map(|(v, _)| v)
                    .unwrap_or_else(|_| "/".into());
                session.cwd = parent;
                send(&mut io, "250 Directory changed\r\n").await?;
            }
            "MKD" => match resolve_path(&cfg.root, &session.cwd, arg) {
                Ok((_, fpath)) if std::fs::create_dir(&fpath).is_ok() => {
                    send(&mut io, "257 Directory created\r\n").await?;
                }
                _ => send(&mut io, "550 Create directory failed\r\n").await?,
            },
            "RMD" => match resolve_path(&cfg.root, &session.cwd, arg) {
                Ok((_, fpath)) if std::fs::remove_dir(&fpath).is_ok() => {
                    send(&mut io, "250 Directory removed\r\n").await?;
                }
                _ => send(&mut io, "550 Remove directory failed\r\n").await?,
            },
            "DELE" => match resolve_path(&cfg.root, &session.cwd, arg) {
                Ok((_, fpath)) if fpath.is_file() && std::fs::remove_file(&fpath).is_ok() => {
                    send(&mut io, "250 File removed\r\n").await?;
                }
                _ => send(&mut io, "550 Delete failed\r\n").await?,
            },
            "RNFR" => match resolve_path(&cfg.root, &session.cwd, arg) {
                Ok((_, fpath)) if fpath.exists() => {
                    session.rnfr = Some(fpath.to_string_lossy().into_owned());
                    send(&mut io, "350 Ready for RNTO\r\n").await?;
                }
                _ => send(&mut io, "550 File not found\r\n").await?,
            },
            "RNTO" => match session.rnfr.take() {
                Some(from) => match resolve_path(&cfg.root, &session.cwd, arg) {
                    Ok((_, to)) if std::fs::rename(&from, &to).is_ok() => {
                        send(&mut io, "250 Rename successful\r\n").await?;
                    }
                    _ => send(&mut io, "550 Rename failed\r\n").await?,
                },
                None => send(&mut io, "503 RNFR required\r\n").await?,
            },
            "SIZE" => match resolve_path(&cfg.root, &session.cwd, arg) {
                Ok((_, fpath)) if fpath.is_file() => {
                    let len = std::fs::metadata(&fpath).map_err(|e| e.to_string())?.len();
                    send(&mut io, &format!("213 {len}\r\n")).await?;
                }
                _ => send(&mut io, "550 SIZE not possible\r\n").await?,
            },
            "MDTM" => match resolve_path(&cfg.root, &session.cwd, arg) {
                Ok((_, fpath)) => match std::fs::metadata(&fpath) {
                    Ok(meta) => {
                        send(
                            &mut io,
                            &format!("213 {}\r\n", mdtm_string(mtime_utc(&meta))),
                        )
                        .await?;
                    }
                    Err(_) => send(&mut io, "550 MDTM not possible\r\n").await?,
                },
                Err(_) => send(&mut io, "550 MDTM not possible\r\n").await?,
            },
            "REST" => {
                if cfg.allow_rest {
                    match arg.parse::<u64>() {
                        Ok(off) => {
                            session.rest = Some(off);
                            send(&mut io, &format!("350 Restarting at {off}\r\n")).await?;
                        }
                        Err(_) => send(&mut io, "501 Invalid offset\r\n").await?,
                    }
                } else {
                    send(&mut io, "502 REST not implemented\r\n").await?;
                }
            }
            "EPSV" => {
                if !cfg.epsv_supported {
                    send(&mut io, "522 EPSV not supported\r\n").await?;
                    continue;
                }
                let local_ip = io.local_addr().map(|a| a.ip());
                let ip = local_ip.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
                let listener = TcpListener::bind(SocketAddr::new(ip, 0))
                    .await
                    .map_err(|e| format!("EPSV bind: {e}"))?;
                let port = listener.local_addr().map_err(|e| e.to_string())?.port();
                session.passive = Some(listener);
                send(
                    &mut io,
                    &format!("229 Entering Extended Passive Mode (|||{port}|)\r\n"),
                )
                .await?;
            }
            "PASV" => {
                let listener =
                    TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                        .await
                        .map_err(|e| format!("PASV bind: {e}"))?;
                let port = listener.local_addr().map_err(|e| e.to_string())?.port();
                session.passive = Some(listener);
                let ip = match cfg.pasv_ip_override {
                    Some(IpAddr::V4(v)) => v,
                    _ => Ipv4Addr::LOCALHOST,
                };
                let o = ip.octets();
                send(
                    &mut io,
                    &format!(
                        "227 Entering Passive Mode ({},{},{},{},{},{})\r\n",
                        o[0],
                        o[1],
                        o[2],
                        o[3],
                        port / 256,
                        port % 256
                    ),
                )
                .await?;
            }
            "EPRT" => {
                // |2|::1|port|
                let parts: Vec<&str> = arg.split('|').collect();
                if parts.len() >= 5 {
                    if let (Ok(ip), Ok(port)) =
                        (parts[2].parse::<IpAddr>(), parts[3].parse::<u16>())
                    {
                        session.active = Some(SocketAddr::new(ip, port));
                        send(&mut io, "200 EPRT OK\r\n").await?;
                        continue;
                    }
                }
                send(&mut io, "501 Invalid EPRT\r\n").await?;
            }
            "PORT" => {
                let nums: Vec<u16> = arg
                    .split(',')
                    .map(|s| s.trim().parse::<u16>())
                    .collect::<Result<_, _>>()
                    .unwrap_or_default();
                if nums.len() == 6 {
                    let ip =
                        Ipv4Addr::new(nums[0] as u8, nums[1] as u8, nums[2] as u8, nums[3] as u8);
                    let port = (nums[4] << 8) | nums[5];
                    session.active = Some(SocketAddr::new(IpAddr::V4(ip), port));
                    send(&mut io, "200 PORT OK\r\n").await?;
                } else {
                    send(&mut io, "501 Invalid PORT\r\n").await?;
                }
            }
            "MLSD" | "LIST" => {
                let mlsd = verb == "MLSD" && cfg.allow_mlsd;
                if verb == "MLSD" && !cfg.allow_mlsd {
                    send(&mut io, "502 MLSD not implemented\r\n").await?;
                    continue;
                }
                // Allow POSIX LIST option flags such as `-la` or `-a`.
                let arg = arg
                    .split_whitespace()
                    .rev()
                    .find(|tok| !tok.starts_with('-'))
                    .unwrap_or("");
                let (vdir, _) = match resolve_path(&cfg.root, &session.cwd, arg) {
                    Ok(v) => v,
                    Err(e) => {
                        send(&mut io, &format!("{e}\r\n")).await?;
                        continue;
                    }
                };
                let fdir = cfg.root.join(vdir.trim_start_matches('/'));
                if !fdir.is_dir() {
                    send(&mut io, "550 Not a directory\r\n").await?;
                    continue;
                }
                let body = match list_dir_lines(&cfg.root, &vdir, mlsd, cfg.mlsd_slink_facts) {
                    Ok(b) => b,
                    Err(e) => {
                        send(&mut io, &format!("{e}\r\n")).await?;
                        continue;
                    }
                };
                send(&mut io, "150 Opening data connection\r\n").await?;
                let mut data = match open_data(&mut session, &cfg, &acceptor).await {
                    Ok(d) => d,
                    Err(e) => {
                        send(&mut io, &format!("425 {e}\r\n")).await?;
                        continue;
                    }
                };
                let res = data.write_all(body.as_bytes()).await;
                let res = if res.is_ok() {
                    data.shutdown().await
                } else {
                    res
                };
                send(&mut io, "226 Transfer complete\r\n").await?;
                if let Err(e) = res {
                    debug!("list data write: {e}");
                }
            }
            "MLST" => {
                if !cfg.allow_mlsd {
                    send(&mut io, "502 MLST not implemented\r\n").await?;
                    continue;
                }
                match resolve_path(&cfg.root, &session.cwd, arg) {
                    Ok((vpath, fpath)) => match std::fs::symlink_metadata(&fpath) {
                        Ok(meta) => {
                            let target = if meta.file_type().is_symlink() {
                                std::fs::read_link(&fpath)
                                    .ok()
                                    .map(|p| p.to_string_lossy().into_owned())
                            } else {
                                None
                            };
                            let name = fpath
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            send(
                                &mut io,
                                &format!(
                                    "250-Listing\r\n {}\r\n250 End\r\n",
                                    mlsd_line(
                                        &name,
                                        &meta,
                                        target.as_deref(),
                                        cfg.mlsd_slink_facts,
                                    )
                                    .trim_end()
                                ),
                            )
                            .await?;
                            let _ = vpath;
                        }
                        Err(_) => send(&mut io, "550 No such file\r\n").await?,
                    },
                    Err(e) => send(&mut io, &format!("{e}\r\n")).await?,
                }
            }
            "RETR" => {
                let rest = session.rest.take().unwrap_or(0);
                match resolve_path(&cfg.root, &session.cwd, arg) {
                    Ok((_, fpath)) if fpath.is_file() => {
                        send(&mut io, "150 Opening data connection\r\n").await?;
                        let mut data = match open_data(&mut session, &cfg, &acceptor).await {
                            Ok(d) => d,
                            Err(e) => {
                                send(&mut io, &format!("425 {e}\r\n")).await?;
                                continue;
                            }
                        };
                        let mut f = tokio::fs::File::open(&fpath)
                            .await
                            .map_err(|e| e.to_string())?;
                        use tokio::io::AsyncSeekExt;
                        f.seek(std::io::SeekFrom::Start(rest))
                            .await
                            .map_err(|e| e.to_string())?;
                        let mut buf = vec![0u8; 64 * 1024];
                        let mut ok = true;
                        loop {
                            match f.read(&mut buf).await {
                                Ok(0) => break,
                                Ok(n) => {
                                    if data.write_all(&buf[..n]).await.is_err() {
                                        ok = false;
                                        break;
                                    }
                                }
                                Err(_) => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        let _ = data.shutdown().await;
                        if ok {
                            send(&mut io, "226 Transfer complete\r\n").await?;
                        } else {
                            send(&mut io, "426 Transfer aborted\r\n").await?;
                        }
                    }
                    _ => send(&mut io, "550 File not found\r\n").await?,
                }
            }
            "STOR" | "APPE" => {
                let rest = if verb == "STOR" {
                    session.rest.take()
                } else {
                    None
                };
                match resolve_path(&cfg.root, &session.cwd, arg) {
                    Ok((_, fpath)) => {
                        send(&mut io, "150 Opening data connection\r\n").await?;
                        let mut data = match open_data(&mut session, &cfg, &acceptor).await {
                            Ok(d) => d,
                            Err(e) => {
                                send(&mut io, &format!("425 {e}\r\n")).await?;
                                continue;
                            }
                        };
                        use tokio::io::AsyncSeekExt;
                        let mut opts = tokio::fs::OpenOptions::new();
                        opts.write(true).create(true);
                        if verb == "APPE" {
                            opts.append(true);
                        } else if rest.unwrap_or(0) == 0 {
                            opts.truncate(true);
                        }
                        let mut f = opts.open(&fpath).await.map_err(|e| e.to_string())?;
                        if let Some(off) = rest.filter(|o| *o > 0) {
                            f.seek(std::io::SeekFrom::Start(off))
                                .await
                                .map_err(|e| e.to_string())?;
                        }
                        let mut buf = vec![0u8; 64 * 1024];
                        let mut ok = true;
                        loop {
                            match data.read(&mut buf).await {
                                Ok(0) => break,
                                Ok(n) => {
                                    if f.write_all(&buf[..n]).await.is_err() {
                                        ok = false;
                                        break;
                                    }
                                }
                                Err(_) => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        let _ = f.flush().await;
                        if ok {
                            send(&mut io, "226 Transfer complete\r\n").await?;
                        } else {
                            send(&mut io, "451 Transfer failed\r\n").await?;
                        }
                    }
                    Err(e) => send(&mut io, &format!("{e}\r\n")).await?,
                }
            }
            "SITE" => {
                let (sub, rest) = match arg.split_once(' ') {
                    Some((a, b)) => (a.to_ascii_uppercase(), b.trim()),
                    None => (arg.to_ascii_uppercase(), ""),
                };
                if sub == "CHMOD" && cfg.site_chmod {
                    let mut it = rest.split_whitespace();
                    let parsed = match (it.next(), it.next()) {
                        (Some(m), Some(p)) => Some((u32::from_str_radix(m, 8).ok(), p)),
                        _ => None,
                    };
                    match parsed {
                        Some((Some(mode), path)) => {
                            match resolve_path(&cfg.root, &session.cwd, path) {
                                Ok((_, fpath)) => {
                                    #[cfg(unix)]
                                    {
                                        use std::os::unix::fs::PermissionsExt;
                                        let _ = std::fs::set_permissions(
                                            &fpath,
                                            std::fs::Permissions::from_mode(mode),
                                        );
                                    }
                                    #[cfg(not(unix))]
                                    let _ = mode;
                                    send(&mut io, "200 SITE CHMOD successful\r\n").await?;
                                }
                                Err(e) => send(&mut io, &format!("{e}\r\n")).await?,
                            }
                        }
                        _ => send(&mut io, "501 Invalid SITE CHMOD\r\n").await?,
                    }
                } else if sub == "SYMLINK" && cfg.site_symlink {
                    let mut it = rest.split_whitespace();
                    match (it.next(), it.next()) {
                        (Some(target), Some(link)) => {
                            match resolve_path(&cfg.root, &session.cwd, link) {
                                Ok((_, lpath)) => {
                                    #[cfg(unix)]
                                    {
                                        let _ = std::os::unix::fs::symlink(target, &lpath);
                                    }
                                    send(&mut io, "200 SITE SYMLINK successful\r\n").await?;
                                }
                                Err(e) => send(&mut io, &format!("{e}\r\n")).await?,
                            }
                        }
                        _ => send(&mut io, "501 Invalid SITE SYMLINK\r\n").await?,
                    }
                } else {
                    send(&mut io, "502 SITE command not implemented\r\n").await?;
                }
            }
            "FEAT_DISABLED" => send(&mut io, "502 unknown\r\n").await?,
            _ => send(&mut io, "502 Command not implemented\r\n").await?,
        }
    }
    Ok(())
}

async fn read_control_line(io: &mut Io, buf: &mut Vec<u8>) -> std::io::Result<usize> {
    buf.clear();
    let mut byte = [0u8; 1];
    loop {
        match io.read(&mut byte).await? {
            0 => return Ok(buf.len()),
            _ => {
                buf.push(byte[0]);
                if byte[0] == b'\n' {
                    return Ok(buf.len());
                }
            }
        }
    }
}

async fn send<T: AsyncWrite + Unpin>(io: &mut T, s: &str) -> Result<(), String> {
    io.write_all(s.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    io.flush().await.map_err(|e| e.to_string())
}

async fn open_data(
    session: &mut Session,
    cfg: &TestServerConfig,
    acceptor: &Option<TlsAcceptor>,
) -> Result<Io, String> {
    let stream = if let Some(listener) = session.passive.take() {
        tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .map_err(|_| "passive data connection timeout".to_string())?
            .map_err(|e| e.to_string())?
            .0
    } else if let Some(peer) = session.active.take() {
        tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(peer))
            .await
            .map_err(|_| "active data connection timeout".to_string())?
            .map_err(|e| e.to_string())?
    } else {
        return Err("no passive or active listener".into());
    };
    if session.data_tls {
        if let Some(acc) = acceptor {
            let tls = acc.accept(stream).await.map_err(|e| e.to_string())?;
            Ok(Io::Tls(Box::new(tls)))
        } else {
            Err("TLS requested but no acceptor".into())
        }
    } else {
        let _ = cfg;
        Ok(Io::Plain(stream))
    }
}
