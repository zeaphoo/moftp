//! Character-set conversion for command arguments, filenames and output
//! (WBS T11.2, SPEC §8: invalid byte sequences are decoded lossily, never panic).
//!
//! `encoding_rs` provides the actual codec; the CLI treats Rust `String` /
//! stdout as UTF-8 and only converts at the boundary where raw OS bytes enter
//! the process (`cmd:encoding`) or where a protocol/file charset is configured
//! (`ftp:charset`, `sftp:charset`, `file:charset`).

use std::path::{Path, PathBuf};

use encoding_rs::Encoding;
use moftp_core::settings::Settings;
use moftp_core::types::Protocol;

/// Fallback charset when a setting is empty or names an unknown encoding.
pub const DEFAULT_CHARSET: &str = "UTF-8";

/// Which `set` variable defines the charset for a given boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CharsetScope {
    Cmd,
    Ftp,
    Sftp,
    File,
}

impl CharsetScope {
    pub fn key(self) -> &'static str {
        match self {
            Self::Cmd => "cmd:encoding",
            Self::Ftp => "ftp:charset",
            Self::Sftp => "sftp:charset",
            Self::File => "file:charset",
        }
    }

    pub fn from_protocol(protocol: Protocol) -> Self {
        match protocol {
            Protocol::Ftp | Protocol::Ftpes | Protocol::Ftps => Self::Ftp,
            Protocol::Sftp => Self::Sftp,
            Protocol::File => Self::File,
        }
    }

    /// Resolve the configured charset, falling back to UTF-8.
    pub fn resolve(self, settings: &Settings) -> String {
        let value = settings.string(self.key());
        if value.trim().is_empty() {
            DEFAULT_CHARSET.to_string()
        } else {
            value
        }
    }
}

/// Look up an `encoding_rs` codec by label; unknown labels degrade to UTF-8.
pub fn encoding_for(label: &str) -> &'static Encoding {
    Encoding::for_label(label.trim().as_bytes()).unwrap_or(encoding_rs::UTF_8)
}

/// Decode raw filename/protocol bytes into a UTF-8 `String` using `charset`.
/// Invalid or unmappable sequences become U+FFFD instead of panicking.
pub fn decode_filename(bytes: &[u8], charset: &str) -> String {
    let (text, _, _) = encoding_for(charset).decode(bytes);
    text.into_owned()
}

/// Encode a UTF-8 filename into the configured charset (lossy).
pub fn encode_filename(text: &str, charset: &str) -> Vec<u8> {
    let (bytes, _, _) = encoding_for(charset).encode(text);
    bytes.into_owned()
}

/// Normalize bytes for the UTF-8 stdout path; never returns invalid UTF-8.
pub fn to_stdout_utf8(bytes: &[u8], charset: &str) -> String {
    decode_filename(bytes, charset)
}

/// Decode an OS argument/path into UTF-8 using `cmd:encoding` (Unix raw bytes).
#[cfg(unix)]
pub fn os_arg_to_utf8(raw: &std::ffi::OsStr, charset: &str) -> String {
    use std::os::unix::ffi::OsStrExt;
    decode_filename(raw.as_bytes(), charset)
}

#[cfg(not(unix))]
pub fn os_arg_to_utf8(raw: &std::ffi::OsStr, _charset: &str) -> String {
    raw.to_string_lossy().into_owned()
}

/// Convert a UTF-8 path string into an OS path for the configured charset.
#[cfg(unix)]
pub fn utf8_to_os_path(text: &str, charset: &str) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(&encode_filename(text, charset)))
}

#[cfg(not(unix))]
pub fn utf8_to_os_path(text: &str, _charset: &str) -> PathBuf {
    PathBuf::from(text)
}

/// Best-effort check that a path string is valid UTF-8 (stdout contract).
pub fn ensure_utf8(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Read `cmd:encoding` from rc files before clap parses `argv`, so that
/// non-UTF-8 command-line arguments (e.g. GBK filenames) are decoded with the
/// user's configured encoding rather than rejected by `std::env::args`.
pub fn cmd_encoding_from_rc(paths: &[PathBuf]) -> String {
    for path in paths {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let mut found = None;
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed
                .strip_prefix("set ")
                .or_else(|| trimmed.strip_prefix("set\t"))
            {
                let mut words = rest.split_whitespace();
                if words
                    .next()
                    .is_some_and(|k| k.eq_ignore_ascii_case("cmd:encoding"))
                {
                    if let Some(val) = words.next() {
                        found = Some(val.to_string());
                    }
                }
            }
        }
        if let Some(val) = found {
            return val;
        }
    }
    DEFAULT_CHARSET.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gbk_filename_roundtrip() {
        let name = "中文-测试.txt";
        let bytes = encode_filename(name, "GBK");
        assert_eq!(decode_filename(&bytes, "GBK"), name);
        let as_utf8 = decode_filename(&bytes, "UTF-8");
        assert_ne!(as_utf8, name);
        assert!(std::str::from_utf8(as_utf8.as_bytes()).is_ok());
    }

    #[test]
    fn invalid_bytes_and_unknown_charset_degrade_lossily() {
        let _ = decode_filename(&[0xff, 0xfe], "GBK");
        let fallback = decode_filename(&[0xff, 0xfe], "no-such-charset");
        assert!(std::str::from_utf8(fallback.as_bytes()).is_ok());
        assert_eq!(encoding_for("GBK").name().to_ascii_lowercase(), "gbk");
    }

    #[test]
    fn charset_scopes_read_settings() {
        let mut s = Settings::default();
        assert_eq!(CharsetScope::Ftp.resolve(&s), "UTF-8");
        s.set_str("ftp:charset", "GBK").unwrap();
        s.set_str("sftp:charset", "Shift_JIS").unwrap();
        s.set_str("file:charset", "GB18030").unwrap();
        s.set_str("cmd:encoding", "GBK").unwrap();
        assert_eq!(CharsetScope::Ftp.resolve(&s), "GBK");
        assert_eq!(CharsetScope::Sftp.resolve(&s), "Shift_JIS");
        assert_eq!(CharsetScope::File.resolve(&s), "GB18030");
        assert_eq!(CharsetScope::Cmd.resolve(&s), "GBK");
        assert_eq!(
            CharsetScope::from_protocol(Protocol::Ftp),
            CharsetScope::Ftp
        );
        assert_eq!(
            CharsetScope::from_protocol(Protocol::Sftp),
            CharsetScope::Sftp
        );
        assert_eq!(
            CharsetScope::from_protocol(Protocol::File),
            CharsetScope::File
        );
    }

    #[test]
    fn stdout_text_is_always_valid_utf8() {
        let gbk = encode_filename("中文", "GBK");
        let text = to_stdout_utf8(&gbk, "GBK");
        assert_eq!(text, "中文");
        let lossy = to_stdout_utf8(&[0x80, 0x81], "UTF-8");
        assert!(std::str::from_utf8(lossy.as_bytes()).is_ok());
    }
}
