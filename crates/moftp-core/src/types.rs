use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Protocol {
    Ftp,
    Ftps,  // implicit TLS (ftps://, port 990)
    Ftpes, // explicit AUTH TLS (ftpes://, port 21)
    Sftp,
    File,
}

impl Protocol {
    pub fn default_port(self) -> u16 {
        match self {
            Protocol::Ftp | Protocol::Ftpes => 21,
            Protocol::Ftps => 990,
            Protocol::Sftp => 22,
            Protocol::File => 0,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Protocol::Ftp => "ftp",
            Protocol::Ftps => "ftps",
            Protocol::Ftpes => "ftpes",
            Protocol::Sftp => "sftp",
            Protocol::File => "file",
        }
    }

    pub fn is_ftp(self) -> bool {
        matches!(self, Protocol::Ftp | Protocol::Ftps | Protocol::Ftpes)
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "ftp" => Some(Protocol::Ftp),
            "ftps" => Some(Protocol::Ftps),
            "ftpes" => Some(Protocol::Ftpes),
            "sftp" => Some(Protocol::Sftp),
            "file" => Some(Protocol::File),
            _ => None,
        }
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Parsed remote URL, e.g. `sftp://user:pass@host:2222/var/www`, `ftpes://host/dir`.
/// Bare `user@host:port/path` is resolved using `cmd:default-protocol`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionUrl {
    pub protocol: Protocol,
    pub user: Option<String>,
    pub password: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    pub path: Option<String>,
}

impl ConnectionUrl {
    /// Parse a URL, resolving bare host specs with `default_protocol`.
    pub fn parse_with_default(s: &str, default_protocol: Protocol) -> Result<Self> {
        let s = s.trim();
        let (scheme, rest) = match s.split_once("://") {
            Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
            None => (None, s),
        };
        let protocol = match scheme {
            None if rest.starts_with('/') || rest.starts_with("~/") => Protocol::File,
            None => default_protocol,
            Some(ref p) => Protocol::from_str_opt(p)
                .ok_or_else(|| Error::Path(format!("unknown protocol '{p}'")))?,
        };
        parse_authority(rest, protocol)
    }

    pub fn port_or_default(&self) -> u16 {
        self.port.unwrap_or_else(|| self.protocol.default_port())
    }

    /// `host:port`, bracketing IPv6 literals as required by RFC 3986.
    pub fn host_port(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port_or_default())
        } else {
            format!("{}:{}", self.host, self.port_or_default())
        }
    }

    /// Display form with any password replaced by `***`; never leaks credentials.
    pub fn redacted(&self) -> String {
        let mut s = format!("{}://", self.protocol);
        if self.user.is_some() || self.password.is_some() {
            s.push_str(self.user.as_deref().unwrap_or(""));
            s.push_str(":***@");
        }
        s.push_str(&self.host_port());
        if let Some(p) = &self.path {
            s.push_str(p);
        }
        s
    }

    /// URL used as bookmark / session key (without password or path).
    pub fn key(&self) -> String {
        let mut s = format!("{}://", self.protocol);
        if let Some(u) = &self.user {
            s.push_str(u);
            s.push('@');
        }
        s.push_str(&self.host_port());
        s
    }
}

impl FromStr for ConnectionUrl {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse_with_default(s, Protocol::Ftp)
    }
}

fn parse_authority(rest: &str, protocol: Protocol) -> Result<ConnectionUrl> {
    // Bare local path or home-relative path is a file:// URL.
    if (rest.starts_with('/') || rest.starts_with("~/")) && protocol == Protocol::File {
        return Ok(ConnectionUrl {
            protocol,
            user: None,
            password: None,
            host: "localhost".into(),
            port: None,
            path: Some(percent_decode(rest)),
        });
    }

    // Authority ends at the first '/', '?' or '#'.
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let path = if auth_end < rest.len() && rest.as_bytes()[auth_end] == b'/' {
        let raw = &rest[auth_end..];
        let end = raw.find(['?', '#']).unwrap_or(raw.len());
        Some(percent_decode(&raw[..end]))
    } else {
        None
    };

    // Use rsplit_once('@') so percent-encoded '@' in userinfo does not confuse us.
    let (user, password, hostport) = match authority.rsplit_once('@') {
        Some((uinfo, h)) => {
            let (user, password) = match uinfo.split_once(':') {
                Some((u, p)) => (Some(percent_decode(u)), Some(percent_decode(p))),
                None => (Some(percent_decode(uinfo)), None),
            };
            (user, password, h)
        }
        None => (None, None, authority),
    };

    let (host, port) = split_host_port(hostport, protocol)?;
    Ok(ConnectionUrl {
        protocol,
        user,
        password,
        host,
        port,
        path,
    })
}

fn split_host_port(hostport: &str, protocol: Protocol) -> Result<(String, Option<u16>)> {
    if hostport.is_empty() {
        if protocol == Protocol::File {
            return Ok(("localhost".into(), None));
        }
        return Err(Error::Path("missing host".into()));
    }
    if let Some(inner) = hostport.strip_prefix('[') {
        let (host, rest) = inner
            .split_once(']')
            .ok_or_else(|| Error::Path("unclosed IPv6 literal".into()))?;
        if host.is_empty() {
            return Err(Error::Path("empty IPv6 host".into()));
        }
        let port = match rest {
            "" => None,
            _ => {
                let p = rest
                    .strip_prefix(':')
                    .ok_or_else(|| Error::Path("invalid IPv6 authority".into()))?;
                Some(parse_port(p)?)
            }
        };
        return Ok((percent_decode(host), port));
    }
    // An unbracketed IPv6 literal (more than one colon) is not a valid authority.
    if hostport.matches(':').count() > 1 {
        return Err(Error::Path(format!(
            "invalid host '{hostport}' (IPv6 needs brackets)"
        )));
    }
    match hostport.rsplit_once(':') {
        Some((host, p)) => {
            if host.is_empty() {
                return Err(Error::Path("missing host".into()));
            }
            Ok((percent_decode(host), Some(parse_port(p)?)))
        }
        None => Ok((percent_decode(hostport), None)),
    }
}

fn parse_port(s: &str) -> Result<u16> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Path(format!("invalid port '{s}'")));
    }
    s.parse::<u16>()
        .map_err(|_| Error::Path(format!("invalid port '{s}'")))
}

fn percent_decode(s: &str) -> String {
    percent_encoding::percent_decode_str(s)
        .decode_utf8_lossy()
        .into_owned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryKind {
    File,
    Dir,
    Link,
    Unknown,
}

impl EntryKind {
    pub fn from_mode(mode: u32) -> Self {
        if mode & 0o170000 == 0o040000 {
            EntryKind::Dir
        } else if mode & 0o170000 == 0o120000 {
            EntryKind::Link
        } else if mode & 0o170000 == 0o100000 || mode > 0 {
            EntryKind::File
        } else {
            EntryKind::Unknown
        }
    }

    pub fn is_dir(self) -> bool {
        self == EntryKind::Dir
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    /// Full remote path for this entry (joined with the listed directory).
    pub path: String,
    pub kind: EntryKind,
    pub size: Option<u64>,
    pub modified: Option<DateTime<Utc>>,
    /// Unix permission bits (e.g. 0o644), including type bits when available.
    pub perms: Option<u32>,
    pub link_target: Option<String>,
    /// Original listing line, for `ls -l` display.
    pub raw: Option<String>,
}

impl Entry {
    pub fn new(name: impl Into<String>, path: impl Into<String>, kind: EntryKind) -> Self {
        Self {
            name: name.into(),
            path: path.into(),
            kind,
            size: None,
            modified: None,
            perms: None,
            link_target: None,
            raw: None,
        }
    }
}

/// Backend capabilities used by mirror / resume / pget to degrade gracefully.
#[derive(Debug, Clone)]
pub struct Caps {
    pub mlsd: bool,
    pub rest_download: bool,
    pub rest_upload: bool,
    pub append: bool,
    pub size: bool,
    pub mdtm: bool,
    pub chmod: bool,
    pub chown: bool,
    pub symlink: bool,
    pub utf8: bool,
    pub tls: bool,
    pub parallel: bool,
    pub raw_command: bool,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            mlsd: false,
            rest_download: true,
            rest_upload: false,
            append: true,
            size: true,
            mdtm: false,
            chmod: false,
            chown: false,
            symlink: false,
            utf8: true,
            tls: false,
            parallel: true,
            raw_command: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<ConnectionUrl> {
        s.parse()
    }

    #[test]
    fn ftp_and_ftpes() {
        let u = parse("ftp://127.0.0.1/pub").unwrap();
        assert_eq!(u.protocol, Protocol::Ftp);
        assert_eq!(u.host, "127.0.0.1");
        assert_eq!(u.port, None);
        assert_eq!(u.port_or_default(), 21);
        assert_eq!(u.path.as_deref(), Some("/pub"));

        let u = parse("ftpes://ftp.example.com:2121/pub/incoming").unwrap();
        assert_eq!(u.protocol, Protocol::Ftpes);
        assert_eq!(u.host, "ftp.example.com");
        assert_eq!(u.port, Some(2121));
        assert_eq!(u.path.as_deref(), Some("/pub/incoming"));
        assert_eq!(u.host_port(), "ftp.example.com:2121");
    }

    #[test]
    fn ftps_implicit_default_port() {
        let u = parse("ftps://secure.example.org").unwrap();
        assert_eq!(u.protocol, Protocol::Ftps);
        assert_eq!(u.port_or_default(), 990);
        assert_eq!(u.path, None);
        assert_eq!(u.key(), "ftps://secure.example.org:990");
    }

    #[test]
    fn user_pass_and_percent_encoding() {
        let u = parse("sftp://alice:p%40ss@127.0.0.1:2222/home/alice").unwrap();
        assert_eq!(u.protocol, Protocol::Sftp);
        assert_eq!(u.user.as_deref(), Some("alice"));
        assert_eq!(u.password.as_deref(), Some("p@ss"));
        assert_eq!(u.host, "127.0.0.1");
        assert_eq!(u.port, Some(2222));
        assert_eq!(u.path.as_deref(), Some("/home/alice"));
        assert!(!u.redacted().contains("p@ss"));
        assert!(!u.key().contains("p@ss"));
        assert!(u.redacted().contains("alice:***@"));
        assert_eq!(u.key(), "sftp://alice@127.0.0.1:2222");
    }

    #[test]
    fn username_only_and_percent_encoded_user() {
        let u = parse("ftp://a%40b@example.com/dir%20name/file%23.txt").unwrap();
        assert_eq!(u.user.as_deref(), Some("a@b"));
        assert_eq!(u.password, None);
        assert_eq!(u.path.as_deref(), Some("/dir name/file#.txt"));
        assert_eq!(
            u.redacted(),
            "ftp://a@b:***@example.com:21/dir name/file#.txt"
        );
    }

    #[test]
    fn ipv6_with_port_and_without() {
        let u = parse("ftps://[::1]:9900/").unwrap();
        assert_eq!(u.host, "::1");
        assert_eq!(u.port, Some(9900));
        assert_eq!(u.host_port(), "[::1]:9900");
        assert_eq!(u.redacted(), "ftps://[::1]:9900/");

        let u = parse("sftp://[2001:db8::1]/pub").unwrap();
        assert_eq!(u.host, "2001:db8::1");
        assert_eq!(u.port, None);
        assert_eq!(u.port_or_default(), 22);
        assert_eq!(u.key(), "sftp://[2001:db8::1]:22");
    }

    #[test]
    fn ipv6_userinfo_and_zone() {
        let u = parse("ftp://bob:secret@[fe80::1%25eth0]:2121/x").unwrap();
        assert_eq!(u.user.as_deref(), Some("bob"));
        assert_eq!(u.password.as_deref(), Some("secret"));
        assert_eq!(u.host, "fe80::1%eth0");
        assert_eq!(u.port, Some(2121));
        assert!(!u.redacted().contains("secret"));
    }

    #[test]
    fn bare_host_specs() {
        let u = parse("user@host.example:2121/incoming").unwrap();
        assert_eq!(u.protocol, Protocol::Ftp);
        assert_eq!(u.user.as_deref(), Some("user"));
        assert_eq!(u.host, "host.example");
        assert_eq!(u.port, Some(2121));
        assert_eq!(u.path.as_deref(), Some("/incoming"));

        let u = parse("host.example").unwrap();
        assert_eq!(u.host, "host.example");
        assert_eq!(u.port, None);
        assert_eq!(u.path, None);

        let u = parse("user:pa%3Ass@[::1]:2222/pub").unwrap();
        assert_eq!(u.password.as_deref(), Some("pa:ss"));
        assert_eq!(u.host, "::1");
        assert_eq!(u.port, Some(2222));
    }

    #[test]
    fn default_protocol_override() {
        let u = ConnectionUrl::parse_with_default("user@host.example/dir", Protocol::Sftp).unwrap();
        assert_eq!(u.protocol, Protocol::Sftp);
        assert_eq!(u.port_or_default(), 22);
        assert_eq!(u.user.as_deref(), Some("user"));
        assert_eq!(u.path.as_deref(), Some("/dir"));
    }

    #[test]
    fn file_urls() {
        let u = parse("file:///tmp/moftp/tree").unwrap();
        assert_eq!(u.protocol, Protocol::File);
        assert_eq!(u.host, "localhost");
        assert_eq!(u.port_or_default(), 0);
        assert_eq!(u.path.as_deref(), Some("/tmp/moftp/tree"));

        let u = parse("file://localhost/tmp/a%20b").unwrap();
        assert_eq!(u.host, "localhost");
        assert_eq!(u.path.as_deref(), Some("/tmp/a b"));

        let u = parse("/tmp/local/path").unwrap();
        assert_eq!(u.protocol, Protocol::File);
        assert_eq!(u.path.as_deref(), Some("/tmp/local/path"));

        let u = parse("~/mydir").unwrap();
        assert_eq!(u.protocol, Protocol::File);
        assert_eq!(u.path.as_deref(), Some("~/mydir"));
    }

    #[test]
    fn case_insensitive_scheme_and_trimming() {
        let u = parse("  SFTP://Example.COM:2222/x  ").unwrap();
        assert_eq!(u.protocol, Protocol::Sftp);
        assert_eq!(u.host, "Example.COM");
        assert_eq!(u.port, Some(2222));
    }

    #[test]
    fn query_and_fragment_ignored() {
        let u = parse("ftp://host/dir?foo=1#frag").unwrap();
        assert_eq!(u.path.as_deref(), Some("/dir"));
    }

    #[test]
    fn invalid_urls() {
        assert!(parse("http://example.com").is_err());
        assert!(parse("ftp://").is_err());
        assert!(parse("ftp://[::1").is_err());
        assert!(parse("ftp://[::1]junk/").is_err());
        assert!(parse("ftp://[::1]:notaport/").is_err());
        assert!(parse("ftp://host:99999/").is_err());
        assert!(parse("ftp://host:0/").is_ok());
        assert!(parse("ftp://host:21a/").is_err());
        assert!(parse("ftp://::1:21/").is_err());
        assert!(parse("ftp://:21/").is_err());
        assert!(parse("").is_err());
    }

    #[test]
    fn redacted_never_leaks_password() {
        let cases = [
            "sftp://u:supersecret@host/dir",
            "ftpes://u:p%40ss%2Fword@[::1]:9900/a/b",
            "ftp://:onlypass@host/",
            "ftps://user@host",
        ];
        for raw in cases {
            let u = parse(raw).unwrap();
            assert!(!u.redacted().contains("supersecret"));
            assert!(!u.redacted().contains("p@ss/word"));
            assert!(!u.redacted().contains("onlypass"));
            assert!(!u.key().contains("***"));
        }
    }

    #[test]
    fn protocol_helpers() {
        assert!(Protocol::Ftp.is_ftp());
        assert!(Protocol::Ftps.is_ftp());
        assert!(Protocol::Ftpes.is_ftp());
        assert!(!Protocol::Sftp.is_ftp());
        assert!(!Protocol::File.is_ftp());
        assert_eq!(Protocol::Ftp.to_string(), "ftp");
        assert_eq!(Protocol::from_str_opt("FILE"), Some(Protocol::File));
        assert_eq!(Protocol::from_str_opt("http"), None);
    }

    #[test]
    fn entry_kind_from_mode() {
        assert_eq!(EntryKind::from_mode(0o100644), EntryKind::File);
        assert_eq!(EntryKind::from_mode(0o040755), EntryKind::Dir);
        assert_eq!(EntryKind::from_mode(0o120777), EntryKind::Link);
        assert_eq!(EntryKind::from_mode(0), EntryKind::Unknown);
        assert!(EntryKind::Dir.is_dir());
    }
}
