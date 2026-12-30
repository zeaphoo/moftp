//! Range IO helpers and SFTP error mapping (T3.3).
//!
//! `russh-sftp 4` exposes concurrency and packet-size knobs through
//! `russh_sftp::client::Config`:
//! - `sftp:size-read` → `max_packet_len = size_read + 13` (cap each SSH_FXP_READ payload)
//! - `sftp:size-write` → `max_write_packet_len = size_write + overhead` (cap each SSH_FXP_WRITE payload)
//! - `sftp:max-packets-in-flight` → `max_concurrent_reads` / `max_concurrent_writes`
//!
//! Writes additionally read the source stream in `sftp:size-write`-sized chunks.
//! There is no separate per-request token API in russh-sftp 4; the config
//! limits above provide equivalent in-flight packet control.

use std::sync::Arc;

use moftp_core::error::{Error, Result};
use moftp_core::fs::BoxReader;
use moftp_core::settings::Settings;
use russh_sftp::client::{error::Error as SftpError, Config as SftpConfig, SftpSession};
use russh_sftp::protocol::{OpenFlags, StatusCode};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

/// Build `russh-sftp` client configuration from lftp-compatible settings.
pub fn sftp_config(settings: &Settings) -> SftpConfig {
    let size_read = (settings.int("sftp:size-read").max(1024) as u32).min(4 * 1024 * 1024);
    let size_write = (settings.int("sftp:size-write").max(1024) as u32).min(4 * 1024 * 1024);
    let in_flight = (settings.int("sftp:max-packets-in-flight").max(1) as usize).min(1024);
    let timeout = settings.int("net:timeout").max(1) as u64;

    SftpConfig {
        // SSH_FXP_READ data packet overhead: len(4) + type(1) + id(4) + data_len(4).
        max_packet_len: size_read.saturating_add(13),
        max_concurrent_reads: in_flight,
        max_concurrent_writes: in_flight,
        // SSH_FXP_WRITE packet overhead: 25 bytes + handle length (allow up to 128).
        max_write_packet_len: size_write.saturating_add(25 + 128),
        request_timeout_secs: timeout,
    }
}

/// Open `path` read-only, seek to `offset`, and return a stream limited to `limit` bytes.
pub(crate) async fn open_range(
    sftp: &Arc<SftpSession>,
    path: &str,
    offset: u64,
    limit: Option<u64>,
) -> Result<BoxReader> {
    let mut file = sftp
        .open_with_flags(path, OpenFlags::READ)
        .await
        .map_err(|e| map_sftp_error(e, path))?;
    file.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|e| map_io_error(e, path))?;
    Ok(Box::pin(file.take(limit.unwrap_or(u64::MAX))))
}

/// Write all bytes of `reader` at `offset` (truncating when `offset == 0`),
/// returning the number of bytes written by this call.
pub(crate) async fn write_from(
    sftp: &Arc<SftpSession>,
    path: &str,
    offset: u64,
    mut reader: BoxReader,
    settings: &Settings,
) -> Result<u64> {
    let mut flags = OpenFlags::WRITE | OpenFlags::CREATE;
    if offset == 0 {
        flags |= OpenFlags::TRUNCATE;
    }
    let mut file = sftp
        .open_with_flags(path, flags)
        .await
        .map_err(|e| map_sftp_error(e, path))?;
    file.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|e| map_io_error(e, path))?;

    let chunk = (settings.int("sftp:size-write").max(1024) as usize).min(1024 * 1024);
    let mut buf = vec![0u8; chunk];
    let mut total = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| map_io_error(e, path))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .await
            .map_err(|e| map_io_error(e, path))?;
        total += n as u64;
    }
    file.flush().await.map_err(|e| map_io_error(e, path))?;
    file.shutdown().await.map_err(|e| map_io_error(e, path))?;
    Ok(total)
}

/// Map a high-level `russh-sftp` error into `moftp_core::Error`.
pub(crate) fn map_sftp_error(err: SftpError, path: &str) -> Error {
    match err {
        SftpError::Status(status) => map_status(status.status_code, &status.error_message, path),
        SftpError::Timeout => Error::Timeout,
        SftpError::IO(msg) => map_status_text(&msg, path),
        SftpError::Limited(msg) => Error::Remote(format!("SFTP limit exceeded: {msg}")),
        SftpError::UnexpectedPacket => Error::Remote("SFTP unexpected packet".into()),
        SftpError::UnexpectedBehavior(msg) => {
            let lower = msg.to_ascii_lowercase();
            if lower.contains("closed")
                || lower.contains("dropped")
                || lower.contains("recverror")
                || lower.contains("senderror")
            {
                Error::Connect(format!("SFTP session lost: {msg}"))
            } else {
                Error::Remote(format!("SFTP protocol error: {msg}"))
            }
        }
    }
}

fn map_status(code: StatusCode, msg: &str, path: &str) -> Error {
    let detail = if msg.is_empty() {
        code.to_string()
    } else {
        format!("{code}: {msg}")
    };
    match code {
        StatusCode::NoSuchFile => Error::Path(format!("{path}: {detail}")),
        StatusCode::PermissionDenied => Error::PermissionDenied(format!("{path}: {detail}")),
        StatusCode::OpUnsupported => Error::Unsupported(format!("SFTP {detail}")),
        StatusCode::NoConnection | StatusCode::ConnectionLost => {
            Error::Connect(format!("SFTP connection lost: {detail}"))
        }
        // SFTP has no dedicated "already exists" status; OpenSSH returns Failure
        // with "Failure" on mkdir of an existing path.
        StatusCode::Failure | StatusCode::BadMessage | StatusCode::Ok | StatusCode::Eof => {
            Error::Remote(format!("{path}: {detail}"))
        }
    }
}

fn map_status_text(msg: &str, path: &str) -> Error {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("no such file") || lower.contains("not found") {
        Error::Path(format!("{path}: {msg}"))
    } else if lower.contains("permission denied") || lower.contains("access denied") {
        Error::PermissionDenied(format!("{path}: {msg}"))
    } else if lower.contains("unsupported") {
        Error::Unsupported(format!("SFTP {msg}"))
    } else if lower.contains("connection")
        || lower.contains("broken pipe")
        || lower.contains("reset")
        || lower.contains("unexpectedeof")
        || lower.contains("eof")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("dropped")
    {
        Error::Connect(format!("SFTP transport error: {msg}"))
    } else {
        Error::Remote(format!("{path}: {msg}"))
    }
}

/// Map `std::io::Error` produced by `russh_sftp::client::fs::File`.
pub(crate) fn map_io_error(err: std::io::Error, path: &str) -> Error {
    match err.kind() {
        std::io::ErrorKind::NotFound => Error::Path(format!("{path}: {err}")),
        std::io::ErrorKind::PermissionDenied => Error::PermissionDenied(format!("{path}: {err}")),
        std::io::ErrorKind::TimedOut => Error::Timeout,
        std::io::ErrorKind::UnexpectedEof
        | std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::BrokenPipe
        | std::io::ErrorKind::ConnectionAborted => Error::Connect(format!("{path}: {err}")),
        _ => map_status_text(&err.to_string(), path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_respects_settings() {
        let mut settings = Settings::default();
        let cfg = sftp_config(&settings);
        assert_eq!(cfg.max_concurrent_reads, 16);
        assert_eq!(cfg.max_concurrent_writes, 16);
        assert_eq!(cfg.max_packet_len, 32768 + 13);

        settings.set_str("sftp:size-read", "64k").unwrap();
        settings.set_str("sftp:size-write", "128k").unwrap();
        settings.set_str("sftp:max-packets-in-flight", "4").unwrap();
        let cfg = sftp_config(&settings);
        assert_eq!(cfg.max_concurrent_reads, 4);
        assert_eq!(cfg.max_concurrent_writes, 4);
        assert_eq!(cfg.max_packet_len, 65536 + 13);
        assert_eq!(cfg.max_write_packet_len, 131072 + 25 + 128);
    }

    #[test]
    fn error_mapping() {
        let status = |c: StatusCode| {
            SftpError::Status(russh_sftp::protocol::Status {
                id: 1,
                status_code: c,
                error_message: "denied".into(),
                language_tag: "en".into(),
            })
        };
        assert!(matches!(
            map_sftp_error(status(StatusCode::NoSuchFile), "/a"),
            Error::Path(_)
        ));
        assert!(matches!(
            map_sftp_error(status(StatusCode::PermissionDenied), "/a"),
            Error::PermissionDenied(_)
        ));
        assert!(matches!(
            map_sftp_error(status(StatusCode::OpUnsupported), "/a"),
            Error::Unsupported(_)
        ));
        let err = map_sftp_error(status(StatusCode::ConnectionLost), "/a");
        assert!(matches!(err, Error::Connect(_)) && err.is_retryable());
        assert!(matches!(
            map_sftp_error(SftpError::Timeout, "/a"),
            Error::Timeout
        ));
    }
}
