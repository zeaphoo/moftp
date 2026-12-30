use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("not connected: {0}")]
    NotConnected(String),
    #[error("connection failed: {0}")]
    Connect(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("path error: {0}")]
    Path(String),
    #[error("operation not supported by this backend: {0}")]
    Unsupported(String),
    #[error("remote error: {0}")]
    Remote(String),
    #[error("timeout")]
    Timeout,
    #[error("aborted by user")]
    Aborted,
    #[error("command error: {0}")]
    Command(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Whether a failed operation may be retried (possibly after reconnecting).
    /// Classification follows SPEC.md §8: transport/4xx errors are retryable;
    /// auth, permission, unsupported, path and command errors are fatal.
    pub fn is_retryable(&self) -> bool {
        match self {
            Error::Timeout | Error::Connect(_) => true,
            Error::Io(e) => matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::Other
            ),
            Error::Remote(msg) => remote_retryable(msg),
            Error::Auth(_)
            | Error::PermissionDenied(_)
            | Error::Unsupported(_)
            | Error::Path(_)
            | Error::Command(_)
            | Error::Protocol(_)
            | Error::NotConnected(_)
            | Error::Aborted
            | Error::Other(_) => false,
        }
    }

    /// Script exit code (SPEC.md §3): 1 for execution errors, 2 for
    /// command-line / script parse errors, unknown or ambiguous commands.
    pub fn exit_code(&self) -> i32 {
        match self {
            Error::Command(_) => 2,
            _ => 1,
        }
    }

    /// Alias for [`Error::exit_code`] used by WBS §2 API naming.
    pub fn code(&self) -> i32 {
        self.exit_code()
    }
}

/// Recognize 4xx FTP reply codes embedded in `Remote` messages (retryable),
/// while 5xx (including permission/not found) stays fatal.
fn remote_retryable(msg: &str) -> bool {
    msg.trim_start()
        .chars()
        .take(3)
        .collect::<String>()
        .parse::<u16>()
        .map(|code| (400..500).contains(&code))
        .unwrap_or(false)
}

impl From<url::ParseError> for Error {
    fn from(e: url::ParseError) -> Self {
        Error::Path(format!("invalid URL: {e}"))
    }
}

impl From<globset::Error> for Error {
    fn from(e: globset::Error) -> Self {
        Error::Path(format!("invalid glob: {e}"))
    }
}

pub trait ResultExt<T> {
    fn err_context(self, ctx: impl Into<String>) -> Result<T>;
}

impl<T, E: std::fmt::Display> ResultExt<T> for std::result::Result<T, E> {
    fn err_context(self, ctx: impl Into<String>) -> Result<T> {
        self.map_err(|e| Error::Other(format!("{}: {e}", ctx.into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error as IoError, ErrorKind};

    #[test]
    fn retryable_errors() {
        assert!(Error::Timeout.is_retryable());
        assert!(Error::Connect("refused".into()).is_retryable());
        for kind in [
            ErrorKind::ConnectionReset,
            ErrorKind::BrokenPipe,
            ErrorKind::UnexpectedEof,
            ErrorKind::TimedOut,
            ErrorKind::Other,
        ] {
            assert!(
                Error::Io(IoError::new(kind, "net")).is_retryable(),
                "{kind:?}"
            );
        }
        assert!(Error::Remote("421 Service not available".into()).is_retryable());
        assert!(Error::Remote("450 Requested file action not taken".into()).is_retryable());
    }

    #[test]
    fn fatal_errors() {
        assert!(!Error::Auth("bad pass".into()).is_retryable());
        assert!(!Error::PermissionDenied("550 denied".into()).is_retryable());
        assert!(!Error::Unsupported("chown".into()).is_retryable());
        assert!(!Error::Path("missing".into()).is_retryable());
        assert!(!Error::Command("ambiguous".into()).is_retryable());
        assert!(!Error::Protocol("bad".into()).is_retryable());
        assert!(!Error::NotConnected("closed".into()).is_retryable());
        assert!(!Error::Aborted.is_retryable());
        assert!(!Error::Other("x".into()).is_retryable());
        assert!(!Error::Io(IoError::new(ErrorKind::NotFound, "no file")).is_retryable());
        assert!(!Error::Remote("550 No such file".into()).is_retryable());
        assert!(!Error::Remote("530 Not logged in".into()).is_retryable());
    }

    #[test]
    fn exit_codes() {
        assert_eq!(Error::Command("unknown command".into()).exit_code(), 2);
        assert_eq!(Error::Command("ambiguous".into()).code(), 2);
        assert_eq!(Error::Timeout.exit_code(), 1);
        assert_eq!(Error::Auth("x".into()).exit_code(), 1);
        assert_eq!(Error::Path("x".into()).exit_code(), 1);
        assert_eq!(Error::PermissionDenied("x".into()).exit_code(), 1);
        assert_eq!(Error::Unsupported("x".into()).exit_code(), 1);
    }
}
