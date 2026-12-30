//! Command-line startup arguments (WBS T8.4, SPEC §3).

use clap::Parser;
use moftp_core::error::{Error, Result};
use moftp_core::types::{ConnectionUrl, Protocol};

use crate::commands::StartupOverrides;

#[derive(Parser, Debug, Clone)]
#[command(
    name = "moftp",
    version,
    about = "lftp-compatible FTP/FTPS/SFTP client"
)]
pub struct Cli {
    /// Execute a command before entering interactive mode (site -> -e -> interactive).
    #[arg(short = 'e', value_name = "COMMANDS")]
    pub execute: Option<String>,

    /// Execute commands from a string and exit.
    #[arg(short = 'c', value_name = "COMMANDS")]
    pub commands: Option<String>,

    /// Execute commands from a file ('-' reads stdin) and exit.
    #[arg(short = 'f', value_name = "FILE")]
    pub file: Option<String>,

    /// Override the port used by `open`.
    #[arg(short = 'p', value_name = "PORT")]
    pub port: Option<u16>,

    /// Override the user and optional password (`user[,pass]` or `user:pass`).
    #[arg(short = 'u', value_name = "USER[,PASS]")]
    pub user: Option<String>,

    /// Start with debug level 3.
    #[arg(short = 'd')]
    pub debug: bool,

    /// Read the password from LFTP_PASSWORD / MOFTP_PASSWORD on `open`.
    #[arg(long = "env-password")]
    pub env_password: bool,

    /// Do not load rc files (T9.1).
    #[arg(long = "norc")]
    pub norc: bool,

    /// Site to open on startup.
    #[arg(value_name = "SITE")]
    pub site: Option<String>,
}

impl Cli {
    /// True when `-c` or `-f` was given (script mode, non-interactive).
    pub fn is_script_mode(&self) -> bool {
        self.commands.is_some() || self.file.is_some()
    }

    /// Parse `-u user[,pass]` / `-u user:pass` and `-p port` into overrides.
    pub fn startup_overrides(&self) -> Result<StartupOverrides> {
        let mut out = StartupOverrides {
            port: self.port,
            ..Default::default()
        };
        if let Some(spec) = &self.user {
            let (user, password) = match spec.find([',', ':']) {
                Some(idx) => {
                    let (u, p) = spec.split_at(idx);
                    (u, Some(p[1..].to_string()))
                }
                None => (spec.as_str(), None),
            };
            if user.is_empty() {
                return Err(Error::Command("invalid -u argument: empty user".into()));
            }
            out.user = Some(user.to_string());
            out.password = password.filter(|p| !p.is_empty());
        }
        Ok(out)
    }

    /// Build the startup `open` command with `-p`/`-u` overrides applied to
    /// the positional `site`, following the lftp order `site -> -e -> ...`.
    pub fn startup_open(&self, default_protocol: Protocol) -> Result<Option<String>> {
        let Some(site) = &self.site else {
            return Ok(None);
        };
        let overrides = self.startup_overrides()?;
        let mut url = ConnectionUrl::parse_with_default(site, default_protocol)?;
        if let Some(port) = overrides.port {
            url.port = Some(port);
        }
        if let Some(user) = overrides.user {
            url.user = Some(user);
            if let Some(pass) = overrides.password {
                url.password = Some(pass);
            }
        }
        Ok(Some(format!("open {}", format_connection_url(&url))))
    }

    /// Load the script text for `-c` / `-f`; returns `Ok(None)` for interactive mode.
    pub async fn script_text(&self) -> Result<Option<String>> {
        if let Some(commands) = &self.commands {
            return Ok(Some(commands.clone()));
        }
        if let Some(file) = &self.file {
            return if file == "-" {
                let mut buf = String::new();
                tokio::io::AsyncReadExt::read_to_string(&mut tokio::io::stdin(), &mut buf).await?;
                Ok(Some(buf))
            } else {
                let path = moftp_core::path::expand_tilde(file);
                match tokio::fs::read_to_string(&path).await {
                    Ok(text) => Ok(Some(text)),
                    Err(e) => Err(Error::Command(format!(
                        "cannot read script {}: {e}",
                        path.display()
                    ))),
                }
            };
        }
        Ok(None)
    }
}

/// Serialize a [`ConnectionUrl`] including credentials (used only for internal
/// startup command construction, never for user-facing redacted output).
pub fn format_connection_url(url: &ConnectionUrl) -> String {
    let mut s = format!("{}://", url.protocol);
    if let Some(user) = &url.user {
        s.push_str(user);
        if let Some(pass) = &url.password {
            s.push(':');
            s.push_str(pass);
        }
        s.push('@');
    }
    s.push_str(&url.host);
    if let Some(port) = url.port {
        s.push(':');
        s.push_str(&port.to_string());
    }
    if let Some(path) = &url.path {
        s.push_str(path);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_mode_flag() {
        assert!(!Cli::parse_from(["moftp"]).is_script_mode());
        assert!(Cli::parse_from(["moftp", "-c", "echo hi"]).is_script_mode());
        assert!(Cli::parse_from(["moftp", "-f", "script.lftp"]).is_script_mode());
    }

    #[test]
    fn parse_all_options() {
        let cli = Cli::parse_from([
            "moftp",
            "-d",
            "--norc",
            "-p",
            "2121",
            "-u",
            "alice,secret",
            "-e",
            "echo ready",
            "ftp.example.com/dir",
        ]);
        assert_eq!(cli.port, Some(2121));
        assert_eq!(cli.execute.as_deref(), Some("echo ready"));
        assert_eq!(cli.site.as_deref(), Some("ftp.example.com/dir"));
        assert!(cli.debug && cli.norc);
        let overrides = cli.startup_overrides().unwrap();
        assert_eq!(overrides.user.as_deref(), Some("alice"));
        assert_eq!(overrides.password.as_deref(), Some("secret"));
    }

    #[test]
    fn user_colon_separator() {
        let cli = Cli::parse_from(["moftp", "-u", "bob:pw"]);
        let o = cli.startup_overrides().unwrap();
        assert_eq!(o.user.as_deref(), Some("bob"));
        assert_eq!(o.password.as_deref(), Some("pw"));
    }

    #[test]
    fn startup_open_applies_port_and_user() {
        let cli = Cli::parse_from(["moftp", "-p", "2222", "-u", "alice,pw", "example.com/tmp"]);
        let open = cli.startup_open(Protocol::Ftp).unwrap().unwrap();
        assert_eq!(open, "open ftp://alice:pw@example.com:2222/tmp");
    }

    #[test]
    fn startup_open_keeps_explicit_protocol() {
        let cli = Cli::parse_from(["moftp", "-p", "990", "ftps://example.com"]);
        let open = cli.startup_open(Protocol::Ftp).unwrap().unwrap();
        assert_eq!(open, "open ftps://example.com:990");
    }

    #[test]
    fn startup_open_absent_without_site() {
        let cli = Cli::parse_from(["moftp", "-p", "2121"]);
        assert!(cli.startup_open(Protocol::Ftp).unwrap().is_none());
    }
}
