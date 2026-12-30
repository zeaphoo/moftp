//! FTP / FTPS (explicit & implicit) backend built on suppaftp.
//!
//! Implements WBS T2.1–T2.5 and the `RemoteFs` contract (SPEC.md §1, §5.1, §5.2, §8).

pub mod parse;
mod tls;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use moftp_core::error::{Error, Result};
use moftp_core::fs::{BoxFuture, BoxReader, FinishableRead, RemoteFs};
use moftp_core::path::{basename, dirname, join_remote, normalize_remote};
use moftp_core::settings::Settings;
use moftp_core::types::{Caps, ConnectionUrl, Entry, EntryKind, Protocol};
use parse::{parse_lines, parse_mlsd};
use suppaftp::tokio::{AsyncRustlsFtpStream, AsyncRustlsStream, TransferStream};
use suppaftp::types::{FileType, FtpError, FtpResult, Mode, Response};
use suppaftp::Status;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::task::JoinHandle;
use tokio::time::Sleep;
use tracing::debug;

pub type FtpClient = AsyncRustlsFtpStream;
pub type FtpDataStream = TransferStream<AsyncRustlsStream>;

/// Positive FTP replies accepted for `QUOTE`/`SITE` raw commands.
const POSITIVE_STATUS: &[Status] = &[
    Status::RestartMarker,
    Status::ReadyMinute,
    Status::AlreadyOpen,
    Status::AboutToSend,
    Status::CommandOk,
    Status::CommandNotImplemented,
    Status::System,
    Status::Directory,
    Status::File,
    Status::Help,
    Status::Name,
    Status::Ready,
    Status::Closing,
    Status::DataConnectionOpen,
    Status::ClosingDataConnection,
    Status::PassiveMode,
    Status::LongPassiveMode,
    Status::ExtendedPassiveMode,
    Status::LoggedIn,
    Status::LoggedOut,
    Status::LogoutAck,
    Status::AuthOk,
    Status::RequestedFileActionOk,
    Status::PathCreated,
    Status::NeedPassword,
    Status::LoginNeedAccount,
    Status::RequestFilePending,
];

fn make_error(e: FtpError) -> Error {
    match e {
        FtpError::ConnectionError(e) => {
            if e.kind() == std::io::ErrorKind::TimedOut {
                Error::Timeout
            } else {
                Error::Connect(e.to_string())
            }
        }
        FtpError::SecureError(s) => Error::Auth(format!("TLS: {s}")),
        FtpError::UnexpectedResponse(resp) => {
            let code = resp.status.code();
            let body = resp.as_string().unwrap_or_default();
            Error::Remote(format!("{code} {}", body.trim()))
        }
        other => Error::Protocol(other.to_string()),
    }
}

fn is_epsv_unsupported(e: &Error) -> bool {
    match e {
        Error::Remote(msg) => msg.starts_with("522") || msg.to_ascii_uppercase().contains("EPSV"),
        _ => false,
    }
}

fn status_code(resp: &Response) -> u32 {
    resp.status.code()
}

fn setting_timeout(settings: &Settings, key: &str) -> Option<Duration> {
    let secs = settings.int(key);
    (secs > 0).then(|| Duration::from_secs(secs as u64))
}

/// `connect:timeout` when set, otherwise `net:timeout`, otherwise 30s.
fn connect_timeout(settings: &Settings) -> Duration {
    setting_timeout(settings, "connect:timeout")
        .or_else(|| setting_timeout(settings, "net:timeout"))
        .unwrap_or(Duration::from_secs(30))
}

/// Data-channel idle timeout: the smallest positive value of `xfer:timeout`
/// and `net:timeout` (SPEC.md §5.2).
fn idle_timeout(settings: &Settings) -> Duration {
    match (
        setting_timeout(settings, "xfer:timeout"),
        setting_timeout(settings, "net:timeout"),
    ) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => Duration::from_secs(300),
    }
}

fn format_host_port(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn civil_to_utc(
    year: i16,
    month: u32,
    day: u32,
    hour: u32,
    min: u32,
    sec: u32,
    nanos: i32,
) -> Option<DateTime<Utc>> {
    let nanos = u32::try_from(nanos).ok()?;
    NaiveDate::from_ymd_opt(year as i32, month, day)?
        .and_hms_nano_opt(hour, min, sec, nanos)
        .map(|dt| dt.and_utc())
}

/// Guard holding both the transfer slot and the control mutex. Every normal
/// control command acquires it so commands cannot interleave with an active
/// data transfer; keep-alives use [`FtpBackend::control_lock`] instead.
pub struct FtpControlGuard {
    _transfer: OwnedMutexGuard<()>,
    client: OwnedMutexGuard<FtpClient>,
}

impl Deref for FtpControlGuard {
    type Target = FtpClient;

    fn deref(&self) -> &Self::Target {
        &self.client
    }
}

impl DerefMut for FtpControlGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.client
    }
}

/// Resolve the FTP keep-alive command and interval (B1.4):
/// `ftp:nop-interval` gates the interval; `ftp:use-site-idle` switches from
/// `NOOP` to `SITE IDLE <net:idle>`.
pub fn keepalive_spec(settings: &Settings) -> Option<(Duration, String)> {
    let secs = settings.int("ftp:nop-interval");
    if secs <= 0 {
        return None;
    }
    let cmd = if settings.bool("ftp:use-site-idle") {
        format!("SITE IDLE {}", settings.int("net:idle").max(0))
    } else {
        "NOOP".to_string()
    };
    Some((Duration::from_secs(secs as u64), cmd))
}

/// A readable data stream that holds the FTP transfer slot until dropped.
/// Control commands (including `NOOP` / `SITE IDLE` keep-alives) are sent
/// while holding the control mutex, preserving control-channel serialization.
/// An idle read aborts the transfer (when `ftp:use-abor` is enabled) and yields
/// a retryable `io::ErrorKind::TimedOut`. Call [`FtpReader::finish`] after EOF
/// to close the data socket and read the completion reply explicitly.
pub struct FtpReader {
    control: Arc<Mutex<FtpClient>>,
    transfer_guard: Option<OwnedMutexGuard<()>>,
    keep_task: Option<JoinHandle<()>>,
    keep_active: Arc<AtomicBool>,
    stream: Option<FtpDataStream>,
    idle: Duration,
    use_abor: bool,
    limit: Option<u64>,
    timer: Option<Pin<Box<Sleep>>>,
}

impl FtpReader {
    fn stop_keepalive(&mut self) {
        self.keep_active.store(false, Ordering::Relaxed);
        if let Some(task) = self.keep_task.take() {
            task.abort();
        }
    }

    /// Finalize the data transfer: stop keep-alives, close the data connection
    /// and read the server's completion reply under the control mutex.
    ///
    /// For a length-limited read (e.g. a `pget` chunk), the server may report
    /// `426 Transfer aborted` because the client stopped before EOF; that reply
    /// is expected and treated as success.
    pub async fn finish(&mut self) -> Result<()> {
        self.timer = None;
        self.stop_keepalive();
        let limited = self.limit.is_some();
        let result = match self.stream.take() {
            Some(stream) => {
                let guard = tokio::time::timeout(self.idle, Arc::clone(&self.control).lock_owned())
                    .await
                    .map_err(|_| Error::Timeout)?;
                tokio::time::timeout(self.idle, stream.finish())
                    .await
                    .inspect(|_| drop(guard))
            }
            None => return Ok(()),
        };
        // Release the transfer slot just like the control mutex above, so a
        // subsequent transfer can start even while this reader is still in scope.
        self.transfer_guard.take();
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) if limited && is_transfer_aborted(&e) => Ok(()),
            Ok(Err(e)) => Err(make_error(e)),
            Err(_) => Err(Error::Timeout),
        }
    }
}

impl FinishableRead for FtpReader {
    fn finish(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(FtpReader::finish(self))
    }
}

fn is_transfer_aborted(e: &FtpError) -> bool {
    match e {
        FtpError::UnexpectedResponse(resp) => resp.status.code() == Status::TransferAborted.code(),
        _ => false,
    }
}

impl AsyncRead for FtpReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.transfer_guard.is_none() || this.stream.is_none() || this.limit == Some(0) {
            return Poll::Ready(Ok(()));
        }
        if this.timer.is_none() {
            this.timer = Some(Box::pin(tokio::time::sleep(this.idle)));
        }
        if this
            .timer
            .as_mut()
            .expect("timer initialized")
            .as_mut()
            .poll(cx)
            .is_ready()
        {
            this.stop_keepalive();
            let stream = this.stream.take();
            this.timer = None;
            if let Some(stream) = stream {
                if this.use_abor {
                    let control = Arc::clone(&this.control);
                    // ABOR is async; poll_read is sync, so finish cleanup in a task.
                    tokio::spawn(async move {
                        {
                            let mut guard = control.lock_owned().await;
                            let _ =
                                tokio::time::timeout(Duration::from_secs(10), guard.abort(stream))
                                    .await;
                        }
                    });
                }
                // With use_abor=false, dropping the stream closes the data socket;
                // the pending reply is drained by suppaftp on the next command.
            }
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "FTP data channel idle timeout",
            )));
        }
        let before = buf.filled().len();
        let res = match this.limit {
            Some(rem) if rem < (buf.remaining() as u64) => {
                // Clamp the read to the remaining byte budget without reading
                // past the requested range (used by pget chunks / REST ranges).
                let (res, bytes) = {
                    let mut sub = buf.take(rem as usize);
                    let res = Pin::new(this.stream.as_mut().expect("stream present"))
                        .poll_read(cx, &mut sub);
                    let bytes = if matches!(res, Poll::Ready(Ok(()))) {
                        sub.filled().to_vec()
                    } else {
                        Vec::new()
                    };
                    (res, bytes)
                };
                if matches!(res, Poll::Ready(Ok(()))) {
                    buf.put_slice(&bytes);
                    if let Some(rem) = this.limit.as_mut() {
                        *rem -= bytes.len() as u64;
                    }
                }
                res
            }
            _ => {
                let res =
                    Pin::new(this.stream.as_mut().expect("stream present")).poll_read(cx, buf);
                if let Poll::Ready(Ok(())) = &res {
                    if let Some(rem) = this.limit.as_mut() {
                        *rem -= (buf.filled().len() - before) as u64;
                    }
                }
                res
            }
        };
        if res.is_ready() {
            this.timer = None;
        }
        res
    }
}

impl Drop for FtpReader {
    fn drop(&mut self) {
        self.stop_keepalive();
        // Drop the data stream before releasing the transfer slot.
        self.stream.take();
        self.transfer_guard.take();
    }
}

pub struct FtpBackend {
    url: ConnectionUrl,
    settings: Settings,
    inner: Arc<Mutex<FtpClient>>,
    cwd: StdMutex<String>,
    caps: Caps,
    features: BTreeMap<String, Option<String>>,
    /// FEAT indicates POSIX `LIST -l` output (used to cross-check symlinks).
    posix_list: bool,
    mode: StdMutex<Mode>,
    connect_timeout: Duration,
    idle_timeout: Duration,
    /// Serializes data-channel operations while leaving the control mutex free
    /// for keep-alive commands during a transfer.
    transfer_lock: Arc<Mutex<()>>,
    keepalive: Option<(Duration, String)>,
    closed: AtomicBool,
}

impl FtpBackend {
    /// Connect, negotiate TLS (if requested), run FEAT, and log in.
    pub async fn connect(url: ConnectionUrl, settings: Settings) -> Result<Self> {
        let (mut ftp, caps, features, mode, _peer, connect_timeout, idle_timeout) =
            Self::connect_inner(&url, &settings).await?;
        let posix_list = posix_list_from_features(&features);
        let keepalive = keepalive_spec(&settings);
        let cwd = ftp
            .pwd()
            .await
            .ok()
            .map(|p| normalize_remote(&p))
            .unwrap_or_else(|| "/".into());
        debug!(
            "connected to {} (caps: {:?}, features: {:?}, mode: {mode:?})",
            url.redacted(),
            caps,
            features
        );
        Ok(Self {
            url,
            settings,
            inner: Arc::new(Mutex::new(ftp)),
            cwd: StdMutex::new(cwd),
            caps,
            features,
            posix_list,
            mode: StdMutex::new(mode),
            connect_timeout,
            idle_timeout,
            transfer_lock: Arc::new(Mutex::new(())),
            keepalive,
            closed: AtomicBool::new(false),
        })
    }

    /// Spawn a periodic keep-alive task that acquires the control mutex only
    /// between its own commands, so control-channel serialization is preserved.
    fn spawn_keepalive(&self, active: Arc<AtomicBool>) -> Option<JoinHandle<()>> {
        let (interval, cmd) = self.keepalive.clone()?;
        let control = Arc::clone(&self.inner);
        let timeout = self.connect_timeout;
        let flag = Arc::clone(&active);
        Some(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await; // consume the immediate first tick
            loop {
                ticker.tick().await;
                if !flag.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut guard) =
                    tokio::time::timeout(timeout, Arc::clone(&control).lock_owned()).await
                else {
                    break;
                };
                let res = tokio::time::timeout(timeout, async {
                    if cmd == "NOOP" {
                        guard.noop().await.map(|_| ())
                    } else {
                        guard
                            .custom_command(&cmd, &[Status::CommandOk])
                            .await
                            .map(|_| ())
                    }
                })
                .await;
                drop(guard);
                if !matches!(res, Ok(Ok(()))) {
                    break;
                }
            }
        }))
    }

    async fn connect_inner(
        url: &ConnectionUrl,
        settings: &Settings,
    ) -> Result<(
        FtpClient,
        Caps,
        BTreeMap<String, Option<String>>,
        Mode,
        IpAddr,
        Duration,
        Duration,
    )> {
        let connect_timeout = connect_timeout(settings);
        let idle_timeout = idle_timeout(settings);
        let addr = format_host_port(&url.host, url.port_or_default());
        let domain = url.host.clone();
        let tcp = tokio::time::timeout(connect_timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(|e| Error::Connect(format!("{addr}: {e}")))?;
        let peer = tcp
            .peer_addr()
            .map_err(|e| Error::Connect(e.to_string()))?
            .ip();

        let fix_pasv = settings.bool("ftp:fix-pasv-address");
        let passive_builder = move |address: SocketAddr| {
            let target = if address.ip() != peer {
                if fix_pasv {
                    debug!(
                        "PASV address {} differs from control peer {}; reconnecting to control host",
                        address.ip(),
                        peer
                    );
                    SocketAddr::new(peer, address.port())
                } else {
                    return Box::pin(async move {
                        Err(FtpError::ConnectionError(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            format!(
                                "PASV address {} does not match control connection peer {} (ftp:fix-pasv-address=false)",
                                address.ip(),
                                peer
                            ),
                        )))
                    })
                        as Pin<Box<dyn Future<Output = FtpResult<TcpStream>> + Send + Sync>>;
                }
            } else {
                address
            };
            Box::pin(async move {
                tokio::time::timeout(connect_timeout, TcpStream::connect(target))
                    .await
                    .map_err(|_| {
                        FtpError::ConnectionError(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "data connection timeout",
                        ))
                    })?
                    .map_err(FtpError::ConnectionError)
            }) as Pin<Box<dyn Future<Output = FtpResult<TcpStream>> + Send + Sync>>
        };

        let mut ftp = if url.protocol == Protocol::Ftps {
            let connector = tls::tls_connector(settings)?;
            tokio::time::timeout(
                connect_timeout,
                FtpClient::connect_secure_implicit_with_stream(tcp, connector, &domain),
            )
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(make_error)?
            .passive_stream_builder(passive_builder)
        } else {
            let mut plain =
                tokio::time::timeout(connect_timeout, FtpClient::connect_with_stream(tcp))
                    .await
                    .map_err(|_| Error::Timeout)?
                    .map_err(make_error)?
                    .passive_stream_builder(passive_builder);

            let mut pre_features = BTreeMap::new();
            if settings.bool("ftp:use-feat") {
                if let Ok(Ok(feat)) = tokio::time::timeout(connect_timeout, plain.feat()).await {
                    insert_features(&mut pre_features, feat);
                }
            }
            let want_tls = url.protocol == Protocol::Ftpes || settings.bool("ftp:ssl-force");
            let ftp = if want_tls {
                if url.protocol == Protocol::Ftp && settings.bool("ftp:ssl-force") {
                    let has_auth_tls = pre_features
                        .get("AUTH")
                        .and_then(|v| v.as_deref())
                        .is_some_and(|v| v.to_ascii_uppercase().contains("TLS"));
                    if !has_auth_tls {
                        return Err(Error::Auth(
                            "ftp:ssl-force requires AUTH TLS but the server does not advertise it"
                                .into(),
                        ));
                    }
                }
                if !settings.bool("ftp:ssl-allow") && url.protocol != Protocol::Ftpes {
                    return Err(Error::Auth(
                        "FTPS requested but disabled by ftp:ssl-allow".into(),
                    ));
                }
                let connector = tls::tls_connector(settings)?;
                tokio::time::timeout(connect_timeout, plain.into_secure(connector, &domain))
                    .await
                    .map_err(|_| Error::Timeout)?
                    .map_err(make_error)?
            } else {
                plain
            };
            ftp
        };

        // FEAT on the active (possibly secured) control connection is authoritative.
        let mut features = BTreeMap::new();
        if settings.bool("ftp:use-feat") {
            if let Ok(Ok(feat)) = tokio::time::timeout(connect_timeout, ftp.feat()).await {
                insert_features(&mut features, feat);
            }
        }

        let mode = if !settings.bool("ftp:passive-mode") {
            Mode::Active
        } else if peer.is_ipv6() || settings.bool("ftp:prefer-epsv") {
            Mode::ExtendedPassive
        } else {
            Mode::Passive
        };
        ftp = ftp.active_mode(connect_timeout);
        ftp.set_mode(mode);

        let anon_user = settings.string("ftp:anon-user");
        let anon_pass = settings.string("ftp:anon-pass");
        let user = url.user.as_deref().unwrap_or(&anon_user).to_string();
        let pass = url
            .password
            .as_deref()
            .unwrap_or(if user == anon_user { &anon_pass } else { "" })
            .to_string();
        tokio::time::timeout(connect_timeout, ftp.login(user, pass))
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(|e| Error::Auth(e.to_string()))?;

        tokio::time::timeout(connect_timeout, ftp.transfer_type(FileType::Binary))
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(make_error)?;
        if settings.bool("ftp:use-utf8") && (features.contains_key("UTF8") || features.is_empty()) {
            let _ = tokio::time::timeout(connect_timeout, ftp.opts("UTF8", Some("ON"))).await;
        }

        let tls_active = url.protocol != Protocol::Ftp || settings.bool("ftp:ssl-force");
        let caps = caps_from_features(&features, settings, tls_active);
        Ok((
            ftp,
            caps,
            features,
            mode,
            peer,
            connect_timeout,
            idle_timeout,
        ))
    }

    fn cwd(&self) -> String {
        self.cwd.lock().unwrap().clone()
    }

    fn set_cwd(&self, p: String) {
        *self.cwd.lock().unwrap() = normalize_remote(&p);
    }

    fn abs(&self, path: &str) -> String {
        join_remote(&self.cwd(), path)
    }

    /// Acquire the control mutex only (used by keep-alives and by transfer
    /// methods that already hold `transfer_lock`).
    async fn control_lock(&self) -> Result<OwnedMutexGuard<FtpClient>> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::NotConnected("FTP connection closed".into()));
        }
        Ok(Arc::clone(&self.inner).lock_owned().await)
    }

    /// Acquire both the transfer slot and the control mutex, serializing all
    /// control commands against in-flight data transfers.
    async fn lock(&self) -> Result<FtpControlGuard> {
        let transfer = Arc::clone(&self.transfer_lock).lock_owned().await;
        let client = self.control_lock().await?;
        Ok(FtpControlGuard {
            _transfer: transfer,
            client,
        })
    }

    /// Retry a data-channel operation once with PASV if EPSV is refused (522).
    async fn data_with_fallback<T, F>(&self, ftp: &mut FtpClient, op: F) -> Result<T>
    where
        T: 'static,
        F: for<'b> Fn(&'b mut FtpClient) -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'b>>,
    {
        let res = op(ftp).await;
        match res {
            Err(e)
                if is_epsv_unsupported(&e)
                    && *self.mode.lock().unwrap() == Mode::ExtendedPassive =>
            {
                debug!("EPSV unsupported; falling back to PASV");
                ftp.set_mode(Mode::Passive);
                *self.mode.lock().unwrap() = Mode::Passive;
                op(ftp).await
            }
            other => other,
        }
    }

    /// Perform a control-channel command, rejecting CR/LF (SPEC.md §8) and
    /// returning the complete (possibly multi-line) response.
    async fn raw_with_lock(&self, ftp: &mut FtpClient, cmd: &str) -> Result<String> {
        let cmd = cmd.trim();
        if cmd.is_empty() || cmd.contains(['\r', '\n']) {
            return Err(Error::Command(
                "FTP command must be non-empty and must not contain CR or LF".into(),
            ));
        }
        let verb = cmd
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        if verb == "FEAT" {
            // suppaftp's `feat()` reads the full RFC 2389 multiline reply;
            // `custom_command` would stop at the `211-` opener.
            let feat = tokio::time::timeout(self.connect_timeout, ftp.feat())
                .await
                .map_err(|_| Error::Timeout)?
                .map_err(make_error)?;
            let mut out = String::from("211-Features:\n");
            for (key, value) in feat {
                match value {
                    Some(v) => out.push_str(&format!(" {key} {v}\n")),
                    None => out.push_str(&format!(" {key}\n")),
                }
            }
            out.push_str("211 END");
            return Ok(out);
        }
        let resp = tokio::time::timeout(
            self.connect_timeout,
            ftp.custom_command(cmd, POSITIVE_STATUS),
        )
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(make_error)?;
        let body = resp.as_string().unwrap_or_default().trim().to_string();
        if verb == "CWD" || verb == "CDUP" {
            if let Ok(pwd) = ftp.pwd().await {
                self.set_cwd(pwd);
            }
        }
        Ok(body)
    }

    /// `ftp:list-options` tokens, with `-la` merged when `long_all` is set.
    fn list_option_tokens(&self, long_all: bool) -> Vec<String> {
        let raw: Vec<String> = self
            .settings
            .string("ftp:list-options")
            .split_whitespace()
            .filter(|t| !t.contains(['\r', '\n']))
            .map(str::to_string)
            .collect();
        if !long_all {
            return raw;
        }
        let mut tokens = vec!["-la".to_string()];
        tokens.extend(raw.into_iter().filter(|t| {
            let t = t.trim_start_matches('-');
            !t.is_empty() && t.chars().all(|c| matches!(c, 'a' | 'l'))
        }));
        tokens
    }

    fn list_arg(options: &[String], path: Option<&str>) -> Option<String> {
        let mut parts: Vec<&str> = options.iter().map(String::as_str).collect();
        if let Some(p) = path {
            parts.push(p);
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }

    /// Run MLSD (preferred) or LIST with the SPEC.md §5.1 path fallbacks.
    async fn list_lines_with_fallback(
        &self,
        ftp: &mut FtpClient,
        dir: &str,
    ) -> Result<(Vec<String>, String)> {
        let mut last_err = None;
        let mut candidates = Vec::new();
        candidates.push(dir.to_string());
        if dir.ends_with('/') && dir.len() > 1 {
            candidates.push(dir.trim_end_matches('/').to_string());
        }
        for candidate in &candidates {
            match self.list_lines(ftp, Some(candidate.as_str()), false).await {
                Ok(lines) => return Ok((lines, candidate.clone())),
                Err(e) => last_err = Some(e),
            }
        }
        // Absolute path: CWD <dir> + MLSD/LIST "" + restore original cwd.
        if dir.starts_with('/') && dir != "/" {
            if let Ok(orig) = ftp.pwd().await {
                match ftp.cwd(dir).await {
                    Ok(()) => {
                        let lines = self.list_lines(ftp, None, false).await;
                        let _ = ftp.cwd(&orig).await;
                        if let Ok(lines) = lines {
                            return Ok((lines, dir.to_string()));
                        }
                    }
                    Err(e) => last_err = Some(make_error(e)),
                }
            }
        }
        Err(last_err.unwrap_or_else(|| Error::Remote(format!("cannot list {dir}"))))
    }

    /// Issue MLSD (unless `long_all` requests POSIX LIST -la) or LIST with
    /// `ftp:list-options` appended (A2), retrying without options if rejected.
    async fn list_lines(
        &self,
        ftp: &mut FtpClient,
        path: Option<&str>,
        long_all: bool,
    ) -> Result<Vec<String>> {
        let path = path.map(str::to_string);
        let options = self.list_option_tokens(long_all);
        let has_opts = !options.is_empty();
        let arg = Self::list_arg(&options, path.as_deref());
        let use_mlsd = self.caps.mlsd && !long_all;
        self.data_with_fallback(ftp, move |ftp| {
            let arg = arg.clone();
            let path = path.clone();
            Box::pin(async move {
                if use_mlsd {
                    match ftp.mlsd(path.as_deref()).await {
                        Ok(lines) => return Ok(lines),
                        Err(e) if !mlsd_unsupported(&e) => return Err(make_error(e)),
                        Err(_) => {} // fall back to LIST
                    }
                }
                match ftp.list(arg.as_deref()).await {
                    Ok(lines) => Ok(lines),
                    Err(_) if has_opts && !long_all => {
                        // Some servers (including pyftpdlib) reject LIST flags
                        // combined with an explicit path.
                        ftp.list(path.as_deref()).await.map_err(make_error)
                    }
                    Err(e) => Err(make_error(e)),
                }
            })
        })
        .await
    }

    /// Cross-check MLSD entries with POSIX `LIST -la` symlink facts (A5).
    /// Only triggered when FEAT suggests POSIX LIST support and no MLSD entry
    /// already carries a symlink fact; failures are silently ignored.
    async fn cross_check_symlinks(&self, ftp: &mut FtpClient, dir: &str, entries: &mut [Entry]) {
        if !self.posix_list
            || entries.is_empty()
            || entries.iter().any(|e| e.kind == EntryKind::Link)
        {
            return;
        }
        let tz = self.settings.string("ftp:timezone");
        let lines = match self.list_lines(ftp, Some(dir), true).await {
            Ok(lines) => lines,
            Err(_) => {
                // Servers such as pyftpdlib only accept `LIST -la` relative to
                // the current working directory, not with an explicit path.
                let orig = ftp.pwd().await.ok();
                if ftp.cwd(dir).await.is_err() {
                    return;
                }
                let lines = self.list_lines(ftp, None, true).await;
                if let Some(orig) = orig {
                    let _ = ftp.cwd(&orig).await;
                }
                match lines {
                    Ok(lines) => lines,
                    Err(_) => return,
                }
            }
        };
        parse::merge_posix_symlinks(entries, &lines, dir, &tz);
    }

    /// Open a data stream, handling `REST` for 64-bit offsets and EPSV→PASV fallback.
    async fn open_transfer(
        &self,
        ftp: &mut FtpClient,
        kind: TransferKind,
        path: &str,
        offset: u64,
    ) -> Result<FtpDataStream> {
        let path = path.to_string();
        self.data_with_fallback(ftp, move |ftp| {
            let path = path.clone();
            Box::pin(async move {
                match kind {
                    TransferKind::Retr => {
                        if offset > 0 {
                            match send_rest(ftp, offset, "RETR", &path).await? {
                                RestOutcome::Opened(stream) => return Ok(stream),
                                RestOutcome::Deferred => {}
                            }
                        }
                        ftp.retr_as_stream(&path).await.map_err(make_error)
                    }
                    TransferKind::Stor => {
                        if offset > 0 {
                            match send_rest(ftp, offset, "STOR", &path).await? {
                                RestOutcome::Opened(stream) => return Ok(stream),
                                RestOutcome::Deferred => {}
                            }
                        }
                        ftp.put_with_stream(&path).await.map_err(make_error)
                    }
                    TransferKind::Appe => ftp.append_with_stream(&path).await.map_err(make_error),
                }
            })
        })
        .await
    }
}

#[derive(Debug, Clone, Copy)]
enum TransferKind {
    Retr,
    Stor,
    Appe,
}

enum RestOutcome {
    /// `REST` armed on the control channel; the following `*_with_stream` call sends it.
    Deferred,
    /// For offsets > `usize::MAX`, the transfer stream was opened directly.
    Opened(FtpDataStream),
}

/// Arm `REST <u64>` without `usize` truncation (32-bit safe).
/// When the offset fits `usize`, use suppaftp's `resume_transfer` so `REST` is
/// emitted immediately before the transfer command (RFC 3659 §5.3).
async fn send_rest(
    ftp: &mut FtpClient,
    offset: u64,
    verb: &str,
    path: &str,
) -> Result<RestOutcome> {
    if let Ok(off) = usize::try_from(offset) {
        ftp.resume_transfer(off).await.map_err(make_error)?;
        Ok(RestOutcome::Deferred)
    } else {
        debug!("offset {offset} exceeds usize; sending explicit REST {offset}");
        let cmd = format!("REST {offset}");
        let resp = ftp
            .custom_command(&cmd, &[Status::RequestFilePending])
            .await
            .map_err(make_error)?;
        if status_code(&resp) != 350 {
            return Err(make_error(FtpError::UnexpectedResponse(resp)));
        }
        let cmd = format!("{verb} {path}");
        let (_, stream) = ftp
            .custom_data_command(&cmd, &[Status::AboutToSend, Status::AlreadyOpen])
            .await
            .map_err(make_error)?;
        Ok(RestOutcome::Opened(stream))
    }
}

fn insert_features(map: &mut BTreeMap<String, Option<String>>, feat: suppaftp::types::Features) {
    for (key, value) in feat {
        let key = key.trim().to_ascii_uppercase();
        if !key.is_empty() {
            map.insert(key, value.map(|v| v.trim().to_ascii_uppercase()));
        }
    }
}

fn mlsd_unsupported(e: &FtpError) -> bool {
    match e {
        FtpError::UnexpectedResponse(resp) => {
            matches!(resp.status.code(), 500 | 502 | 504)
                || resp
                    .as_string()
                    .map(|s| s.to_ascii_uppercase().contains("MLSD"))
                    .unwrap_or(false)
        }
        _ => false,
    }
}

/// FEAT advertises POSIX-style `LIST -l` output (RFC 3659 `perm`/`unix.mode`
/// facts in MLST, or an explicit `UNIX` feature).  Servers in this category
/// usually emit `name -> target` for symlinks in `LIST -la` even when MLSD
/// omits `type=OS.unix=slink:*`.
fn posix_list_from_features(features: &BTreeMap<String, Option<String>>) -> bool {
    if features.contains_key("UNIX") {
        return true;
    }
    features
        .get("MLST")
        .and_then(|v| v.as_deref())
        .is_some_and(|facts| facts.to_ascii_lowercase().contains("perm"))
}

fn caps_from_features(
    features: &BTreeMap<String, Option<String>>,
    settings: &Settings,
    tls_active: bool,
) -> Caps {
    let rest_allows_resume = features
        .get("REST")
        .and_then(|v| v.as_deref())
        .is_some_and(|v| v.contains("STREAM") || v.contains("STOR"));
    let has_feat = !features.is_empty();
    Caps {
        mlsd: settings.bool("ftp:use-mlsd") && features.contains_key("MLSD"),
        rest_download: rest_allows_resume,
        rest_upload: settings.bool("ftp:rest-stor") && rest_allows_resume,
        append: true,
        size: settings.bool("ftp:use-size") && (!has_feat || features.contains_key("SIZE")),
        mdtm: settings.bool("ftp:use-mdtm") && (!has_feat || features.contains_key("MDTM")),
        chmod: settings.bool("ftp:use-site-chmod"),
        chown: false,
        // SITE SYMLINK is non-standard; the method still attempts it.
        symlink: false,
        utf8: settings.bool("ftp:use-utf8") && (!has_feat || features.contains_key("UTF8")),
        tls: tls_active,
        parallel: true,
        raw_command: true,
    }
}

/// Copy from a reader to a data stream with an idle timeout on both I/O directions.
async fn copy_to_data(
    mut reader: BoxReader,
    writer: &mut FtpDataStream,
    idle: Duration,
) -> Result<u64> {
    let mut total = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = tokio::time::timeout(idle, reader.read(&mut buf))
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(Error::Io)?;
        if n == 0 {
            break;
        }
        tokio::time::timeout(idle, writer.write_all(&buf[..n]))
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(Error::Io)?;
        total += n as u64;
    }
    tokio::time::timeout(idle, writer.flush())
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(Error::Io)?;
    Ok(total)
}

async fn abort_stream(
    mut guard: impl DerefMut<Target = FtpClient>,
    stream: FtpDataStream,
    use_abor: bool,
    idle: Duration,
) -> bool {
    if !use_abor {
        drop(stream);
        drop(guard);
        return true;
    }
    tokio::time::timeout(idle.min(Duration::from_secs(10)), guard.abort(stream))
        .await
        .is_ok_and(|r| r.is_ok())
}

fn is_dir_already_exists(e: &FtpError) -> bool {
    match e {
        FtpError::UnexpectedResponse(resp) => {
            resp.status.code() == 550
                || resp
                    .as_string()
                    .map(|s| {
                        let s = s.to_ascii_lowercase();
                        s.contains("exist") || s.contains("already") || s.contains("mkdir")
                    })
                    .unwrap_or(false)
        }
        _ => false,
    }
}

#[async_trait]
impl RemoteFs for FtpBackend {
    fn url(&self) -> &ConnectionUrl {
        &self.url
    }

    fn caps(&self) -> Caps {
        self.caps.clone()
    }

    async fn pwd(&self) -> Result<String> {
        let mut ftp = self.lock().await?;
        let p = tokio::time::timeout(self.connect_timeout, ftp.pwd())
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(make_error)?;
        self.set_cwd(p.clone());
        Ok(normalize_remote(&p))
    }

    async fn cwd(&self, path: &str) -> Result<String> {
        let target = self.abs(path);
        let mut ftp = self.lock().await?;
        match ftp.cwd(&target).await {
            Ok(()) => {}
            Err(e) => {
                // SPEC §5.1 step 1: strip trailing slash (except root).
                if target.ends_with('/') && target.len() > 1 {
                    ftp.cwd(target.trim_end_matches('/'))
                        .await
                        .map_err(make_error)?;
                } else {
                    return Err(make_error(e));
                }
            }
        }
        let p = ftp.pwd().await.map_err(make_error)?;
        self.set_cwd(p.clone());
        Ok(normalize_remote(&p))
    }

    async fn cdup(&self) -> Result<String> {
        let mut ftp = self.lock().await?;
        ftp.cdup().await.map_err(make_error)?;
        let p = ftp.pwd().await.map_err(make_error)?;
        let normalized = normalize_remote(&p);
        self.set_cwd(normalized.clone());
        Ok(normalized)
    }

    async fn list(&self, path: Option<&str>) -> Result<Vec<Entry>> {
        let dir = match path {
            Some(p) => self.abs(p),
            None => self.cwd(),
        };
        let _transfer = Arc::clone(&self.transfer_lock).lock_owned().await;
        let mut ftp = self.control_lock().await?;
        // SPEC §1.1: listing a file must fail.  RFC 959 servers such as
        // pyftpdlib accept `LIST <file>` and return a single line instead.
        if self.caps.size && self.size_with_lock(&mut ftp, &dir).await.is_ok() {
            return Err(Error::Path(format!("not a directory: {dir}")));
        }
        let (lines, listed_dir) = self.list_lines_with_fallback(&mut ftp, &dir).await?;
        let tz = self.settings.string("ftp:timezone");
        let mut entries = parse_lines(&lines, &listed_dir, &tz);
        if !self.caps.size && entries.len() == 1 {
            let expected =
                normalize_remote(&format!("{}/{}", dir.trim_end_matches('/'), basename(&dir)));
            if entries[0].path == expected && entries[0].kind != EntryKind::Dir {
                return Err(Error::Path(format!("not a directory: {dir}")));
            }
        }
        self.cross_check_symlinks(&mut ftp, &listed_dir, &mut entries)
            .await;
        Ok(entries)
    }

    async fn stat(&self, path: &str) -> Result<Entry> {
        let target = self.abs(path);
        // FTP servers such as pyftpdlib cannot MLST/SIZE the root itself.
        if target == "/" {
            let mut root = Entry::new("/", "/", EntryKind::Dir);
            root.perms = Some(0o755);
            return Ok(root);
        }
        let mut ftp = self.lock().await?;
        if self.caps.mlsd {
            if let Ok(line) = ftp.mlst(Some(&target)).await {
                debug!("MLST {target}: {line:?}");
                if let Some(mut entry) = parse_mlsd(&line, &dirname(&target)) {
                    entry.path = normalize_remote(&target);
                    return Ok(entry);
                }
            }
        }
        // Parent listing yields size/mtime/perms/kind even without MLST.
        let parent = dirname(&target);
        let name = basename(&target);
        if let Ok((lines, listed_dir)) = self.list_lines_with_fallback(&mut ftp, &parent).await {
            let tz = self.settings.string("ftp:timezone");
            if let Some(mut found) = parse_lines(&lines, &listed_dir, &tz)
                .into_iter()
                .find(|entry| entry.name == name)
            {
                found.path = normalize_remote(&target);
                return Ok(found);
            }
        }
        // Fallback: SIZE + MDTM (SPEC §1.1).
        match self.size_with_lock(&mut ftp, &target).await {
            Ok(size) => {
                let mut e = Entry::new(name, normalize_remote(&target), EntryKind::File);
                e.size = Some(size);
                e.modified = self.mdtm_with_lock(&mut ftp, &target).await;
                Ok(e)
            }
            Err(_) if path.ends_with('/') => {
                let mut entry = Entry::new(name, normalize_remote(&target), EntryKind::Dir);
                entry.modified = self.mdtm_with_lock(&mut ftp, &target).await;
                Ok(entry)
            }
            Err(e) => Err(e),
        }
    }

    async fn mkdir(&self, path: &str, parents: bool) -> Result<()> {
        let target = self.abs(path);
        let mut ftp = self.lock().await?;
        if !parents {
            return ftp.mkdir(&target).await.map_err(make_error);
        }
        // Try the full path first; on failure create components one by one.
        if ftp.mkdir(&target).await.is_ok() {
            return Ok(());
        }
        let orig_cwd = ftp.pwd().await.ok();
        let mut cur = String::new();
        for seg in target.split('/').filter(|s| !s.is_empty()) {
            cur.push('/');
            cur.push_str(seg);
            match ftp.mkdir(&cur).await {
                Ok(()) => {}
                Err(e) if is_dir_already_exists(&e) => {
                    // Confirm it really is a directory before treating as success.
                    if ftp.cwd(&cur).await.is_err() {
                        return Err(make_error(e));
                    }
                    // Restore the original working directory (CDUP only goes one level).
                    match &orig_cwd {
                        Some(orig) => {
                            let _ = ftp.cwd(orig).await;
                        }
                        None => {
                            let _ = ftp.cdup().await;
                        }
                    }
                }
                Err(e) => return Err(make_error(e)),
            }
        }
        Ok(())
    }

    async fn rmdir(&self, path: &str) -> Result<()> {
        let mut ftp = self.lock().await?;
        ftp.rmdir(&self.abs(path)).await.map_err(make_error)
    }

    async fn remove(&self, path: &str) -> Result<()> {
        let mut ftp = self.lock().await?;
        ftp.rm(&self.abs(path)).await.map_err(make_error)
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let mut ftp = self.lock().await?;
        ftp.rename(&self.abs(from), &self.abs(to))
            .await
            .map_err(make_error)
    }

    async fn chmod(&self, path: &str, mode: u32) -> Result<()> {
        if !self.caps.chmod {
            return Err(Error::Unsupported("SITE CHMOD disabled".into()));
        }
        let mut ftp = self.lock().await?;
        let cmd = format!("SITE CHMOD {:03o} {}", mode & 0o7777, self.abs(path));
        self.raw_with_lock(&mut ftp, &cmd).await.map(|_| ())
    }

    async fn chown(&self, _path: &str, _uid: Option<u32>, _gid: Option<u32>) -> Result<()> {
        Err(Error::Unsupported("chown is not available over FTP".into()))
    }

    async fn symlink(&self, target: &str, link: &str) -> Result<()> {
        let mut ftp = self.lock().await?;
        let cmd = format!("SITE SYMLINK {} {}", self.abs(target), self.abs(link));
        self.raw_with_lock(&mut ftp, &cmd).await.map(|_| ())
    }

    async fn readlink(&self, path: &str) -> Result<String> {
        Err(Error::Unsupported(format!(
            "readlink not supported over FTP ({path})"
        )))
    }

    async fn size(&self, path: &str) -> Result<u64> {
        let mut ftp = self.lock().await?;
        let target = self.abs(path);
        self.size_with_lock(&mut ftp, &target).await
    }

    async fn mdtm(&self, path: &str) -> Result<Option<DateTime<Utc>>> {
        let mut ftp = self.lock().await?;
        let target = self.abs(path);
        Ok(self.mdtm_with_lock(&mut ftp, &target).await)
    }

    async fn read_range(&self, path: &str, offset: u64, limit: Option<u64>) -> Result<BoxReader> {
        let transfer_guard = Arc::clone(&self.transfer_lock).lock_owned().await;
        let mut guard = self.control_lock().await?;
        let target = self.abs(path);
        // RFC 3659 servers (e.g. pyftpdlib) reject REST beyond EOF with 554.
        // SPEC §1.1 requires an empty stream instead of sending that REST.
        if offset > 0 && self.caps.size {
            if let Ok(size) = self.size_with_lock(&mut guard, &target).await {
                if offset >= size {
                    drop(guard);
                    return Ok(Box::pin(tokio::io::empty()));
                }
            }
        }
        let stream = self
            .open_transfer(&mut guard, TransferKind::Retr, &target, offset)
            .await?;
        drop(guard);
        let keep_active = Arc::new(AtomicBool::new(true));
        let keep_task = self.spawn_keepalive(Arc::clone(&keep_active));
        let reader = FtpReader {
            control: Arc::clone(&self.inner),
            transfer_guard: Some(transfer_guard),
            keep_task,
            keep_active,
            stream: Some(stream),
            idle: self.idle_timeout,
            use_abor: self.settings.bool("ftp:use-abor"),
            limit,
            timer: None,
        };
        Ok(Box::pin(reader))
    }

    async fn write_from(&self, path: &str, offset: u64, reader: BoxReader) -> Result<u64> {
        let _transfer = Arc::clone(&self.transfer_lock).lock_owned().await;
        let mut guard = self.control_lock().await?;
        let target = self.abs(path);
        let kind = if offset > 0 && self.caps.rest_upload {
            TransferKind::Stor
        } else if offset > 0 {
            TransferKind::Appe
        } else {
            TransferKind::Stor
        };
        let mut stream = self
            .open_transfer(&mut guard, kind, &target, offset)
            .await?;
        drop(guard);
        let keep_active = Arc::new(AtomicBool::new(true));
        let keep_task = self.spawn_keepalive(Arc::clone(&keep_active));
        let res = copy_to_data(reader, &mut stream, self.idle_timeout).await;
        keep_active.store(false, Ordering::Relaxed);
        if let Some(task) = keep_task {
            task.abort();
        }
        let guard = Arc::clone(&self.inner).lock_owned().await;
        match res {
            Ok(written) => {
                match tokio::time::timeout(self.idle_timeout, stream.finish()).await {
                    Ok(Ok(())) => Ok(written),
                    Ok(Err(e)) => Err(make_error(e)),
                    Err(_) => {
                        // `finish()` owned the stream; its future was dropped on timeout,
                        // so close the data connection with a bare ABOR and mark the
                        // control channel as needing reconnect.
                        if self.settings.bool("ftp:use-abor") {
                            let mut g = guard;
                            let _ = g
                                .custom_command(
                                    "ABOR",
                                    &[
                                        Status::ClosingDataConnection,
                                        Status::TransferAborted,
                                        Status::CommandOk,
                                    ],
                                )
                                .await;
                        }
                        self.closed.store(true, Ordering::Relaxed);
                        Err(Error::Timeout)
                    }
                }
            }
            Err(e) => {
                if matches!(e, Error::Timeout) {
                    let _ = abort_stream(
                        guard,
                        stream,
                        self.settings.bool("ftp:use-abor"),
                        self.idle_timeout,
                    )
                    .await;
                } else {
                    drop(stream);
                    drop(guard);
                }
                Err(e)
            }
        }
    }

    async fn raw_command(&self, cmd: &str) -> Result<String> {
        let mut ftp = self.lock().await?;
        self.raw_with_lock(&mut ftp, cmd).await
    }

    async fn noop(&self) -> Result<()> {
        let mut ftp = self.lock().await?;
        tokio::time::timeout(self.connect_timeout, ftp.noop())
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(make_error)
    }

    async fn close(&self) -> Result<()> {
        if self.closed.swap(true, Ordering::Relaxed) {
            return Ok(());
        }
        let mut ftp = Arc::clone(&self.inner).lock_owned().await;
        let _ = tokio::time::timeout(self.connect_timeout, ftp.quit()).await;
        Ok(())
    }

    async fn reconnect(&self) -> Result<()> {
        let old_cwd = self.cwd();
        let new = Self::connect(self.url.clone(), self.settings.clone()).await?;
        // A fresh FTP control connection starts in the server's home directory;
        // restore the backend's logical cwd so `pwd` is preserved (SPEC §1.1).
        if old_cwd != new.cwd() {
            let mut ftp = new.inner.lock().await;
            ftp.cwd(&old_cwd).await.map_err(make_error)?;
            drop(ftp);
            new.set_cwd(old_cwd.clone());
        }
        let cwd = new.cwd();
        let mode = *new.mode.lock().unwrap();
        let mut guard = self.inner.lock().await;
        *guard = Arc::try_unwrap(new.inner)
            .map_err(|_| Error::Other("reconnect incomplete".into()))?
            .into_inner();
        drop(guard);
        self.set_cwd(cwd);
        *self.mode.lock().unwrap() = mode;
        self.closed.store(false, Ordering::Relaxed);
        Ok(())
    }
}

impl FtpBackend {
    /// `SIZE` returning `u64` (avoids suppaftp's `usize` truncation on 32-bit).
    async fn size_with_lock(&self, ftp: &mut FtpClient, path: &str) -> Result<u64> {
        if !self.caps.size {
            return Err(Error::Unsupported("SIZE not supported".into()));
        }
        let cmd = format!("SIZE {path}");
        let resp = ftp
            .custom_command(&cmd, &[Status::File])
            .await
            .map_err(make_error)?;
        let raw = resp.as_string().unwrap_or_default();
        let body = raw.trim_start();
        let body = if body.len() >= 4 && body.as_bytes()[..3].iter().all(u8::is_ascii_digit) {
            &body[3..]
        } else {
            body
        };
        body.split_whitespace()
            .find_map(|s| s.parse::<u64>().ok())
            .ok_or_else(|| Error::Protocol(format!("invalid SIZE response: {raw}")))
    }

    /// `MDTM` → UTC `chrono::DateTime<Utc>` via suppaftp's jiff civil DateTime.
    async fn mdtm_with_lock(&self, ftp: &mut FtpClient, path: &str) -> Option<DateTime<Utc>> {
        if !self.caps.mdtm {
            return None;
        }
        let t = ftp.mdtm(path).await.ok()?;
        civil_to_utc(
            t.year(),
            t.month() as u32,
            t.day() as u32,
            t.hour() as u32,
            t.minute() as u32,
            t.second() as u32,
            t.subsec_nanosecond(),
        )
    }
}

/// Exposed for tests and callers wanting to inspect the FEAT table.
pub fn known_features(backend: &FtpBackend) -> BTreeSet<String> {
    backend.features.keys().cloned().collect()
}
