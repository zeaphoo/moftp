use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, RwLock};

use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
}

impl Value {
    pub fn as_bool(&self) -> bool {
        match self {
            Value::Bool(b) => *b,
            Value::Int(i) => *i != 0,
            Value::Float(f) => *f != 0.0,
            Value::String(s) => {
                matches!(s.to_ascii_lowercase().as_str(), "true" | "yes" | "on" | "1")
            }
        }
    }

    pub fn as_i64(&self) -> i64 {
        match self {
            Value::Bool(b) => i64::from(*b),
            Value::Int(i) => *i,
            Value::Float(f) => *f as i64,
            Value::String(s) => s.trim().parse().unwrap_or(0),
        }
    }

    pub fn as_str(&self) -> String {
        match self {
            Value::Bool(b) => if *b { "true" } else { "false" }.into(),
            Value::Int(i) => i.to_string(),
            Value::Float(f) => f.to_string(),
            Value::String(s) => s.clone(),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bool,
    Int,
    Float,
    Size,
    Time,
    String,
}

struct VarDef {
    name: &'static str,
    kind: Kind,
    default: &'static str,
    aliases: &'static [&'static str],
}

/// Canonical lftp-style variables and their defaults (SPEC.md §7, PLAN T1.4).
/// Old scaffold names are kept as aliases.
const VARS: &[VarDef] = &[
    // bmk
    VarDef {
        name: "bmk:auto-sync",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "bmk:save-passwords",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    // cache
    VarDef {
        name: "cache:enable",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "cache:expire",
        kind: Kind::Time,
        default: "60m",
        aliases: &[],
    },
    VarDef {
        name: "cache:expire-negative",
        kind: Kind::Time,
        default: "1m",
        aliases: &[],
    },
    VarDef {
        name: "cache:size",
        kind: Kind::Size,
        default: "16M",
        aliases: &[],
    },
    VarDef {
        name: "cache:cache-empty-listings",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    // cmd
    VarDef {
        name: "cmd:default-protocol",
        kind: Kind::String,
        default: "ftp",
        aliases: &["default-protocol"],
    },
    VarDef {
        name: "cmd:prompt",
        kind: Kind::String,
        default: "\\u@\\h:\\p> ",
        aliases: &["prompt"],
    },
    VarDef {
        name: "cmd:interactive",
        kind: Kind::Bool,
        default: "yes",
        aliases: &["interactive"],
    },
    VarDef {
        name: "cmd:trace",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "cmd:history-size",
        kind: Kind::Int,
        default: "5000",
        aliases: &[],
    },
    VarDef {
        name: "cmd:save-rl-history",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "cmd:save-cwd-history",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "cmd:remote-completion",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "cmd:show-status",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "cmd:fail-exit",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "cmd:ls-default",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "cmd:cls-default",
        kind: Kind::String,
        default: "-F",
        aliases: &[],
    },
    VarDef {
        name: "cmd:cls-completion-default",
        kind: Kind::String,
        default: "-FBa",
        aliases: &[],
    },
    VarDef {
        name: "cmd:time-style",
        kind: Kind::String,
        default: "long-iso",
        aliases: &[],
    },
    VarDef {
        name: "cmd:encoding",
        kind: Kind::String,
        default: "UTF-8",
        aliases: &[],
    },
    VarDef {
        name: "cmd:verbose",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "cmd:debug",
        kind: Kind::Int,
        default: "0",
        aliases: &["debug"],
    },
    VarDef {
        name: "cmd:parallel",
        kind: Kind::Int,
        default: "1",
        aliases: &[],
    },
    VarDef {
        name: "cmd:queue-parallel",
        kind: Kind::Int,
        default: "1",
        aliases: &[],
    },
    VarDef {
        name: "cmd:long-running",
        kind: Kind::Time,
        default: "30",
        aliases: &[],
    },
    VarDef {
        name: "cmd:status-interval",
        kind: Kind::Float,
        default: "0.8",
        aliases: &[],
    },
    VarDef {
        name: "cmd:nullglob",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "cmd:verify-host",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "cmd:verify-path",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "cmd:set-term-status",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "cmd:at-exit",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "cmd:at-finish",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "cmd:at-background",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "cmd:at-exit-bg",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "cmd:at-exit-fg",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "cmd:at-queue-finish",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "cmd:at-terminate",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    // dns (minimal compatibility for rc files)
    VarDef {
        name: "dns:order",
        kind: Kind::String,
        default: "inet6 inet",
        aliases: &[],
    },
    // file
    VarDef {
        name: "file:charset",
        kind: Kind::String,
        default: "UTF-8",
        aliases: &[],
    },
    VarDef {
        name: "file:use-fallocate",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "file:use-lock",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    // ftp
    VarDef {
        name: "ftp:anon-user",
        kind: Kind::String,
        default: "anonymous",
        aliases: &[],
    },
    VarDef {
        name: "ftp:anon-pass",
        kind: Kind::String,
        default: "lftp@",
        aliases: &[],
    },
    VarDef {
        name: "ftp:passive-mode",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:prefer-epsv",
        kind: Kind::Bool,
        default: "no",
        aliases: &["ftp:use-epsv"],
    },
    VarDef {
        name: "ftp:use-feat",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:use-mlsd",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:use-size",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:use-mdtm",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:use-utf8",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:use-abor",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:use-site-chmod",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:fix-pasv-address",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:auto-passive-mode",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:rest-stor",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:ssl-allow",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:ssl-force",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "ftp:ssl-protect-data",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:ssl-protect-list",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:ssl-allow-anonymous",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "ftp:ssl-auth",
        kind: Kind::String,
        default: "TLS",
        aliases: &[],
    },
    VarDef {
        name: "ftp:charset",
        kind: Kind::String,
        default: "UTF-8",
        aliases: &[],
    },
    VarDef {
        name: "ftp:timezone",
        kind: Kind::String,
        default: "GMT",
        aliases: &[],
    },
    VarDef {
        name: "ftp:list-options",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "ftp:nop-interval",
        kind: Kind::Time,
        default: "120",
        aliases: &[],
    },
    VarDef {
        name: "ftp:use-site-idle",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "ftp:sync-mode",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ftp:accept-proxy-env",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "ftp:waiting-150-timeout",
        kind: Kind::Time,
        default: "5",
        aliases: &[],
    },
    VarDef {
        name: "ftp:abor-max-wait",
        kind: Kind::Time,
        default: "15",
        aliases: &[],
    },
    // net
    VarDef {
        name: "net:timeout",
        kind: Kind::Time,
        default: "5m",
        aliases: &["ftp:timeout", "sftp:timeout"],
    },
    VarDef {
        name: "net:connection-limit",
        kind: Kind::Int,
        default: "6",
        aliases: &[],
    },
    VarDef {
        name: "net:connection-limit-timer",
        kind: Kind::Time,
        default: "5m",
        aliases: &[],
    },
    VarDef {
        name: "net:max-retries",
        kind: Kind::Int,
        default: "0",
        aliases: &[],
    },
    VarDef {
        name: "net:reconnect-interval-base",
        kind: Kind::Time,
        default: "15",
        aliases: &[],
    },
    VarDef {
        name: "net:reconnect-interval-multiplier",
        kind: Kind::Float,
        default: "1.5",
        aliases: &[],
    },
    VarDef {
        name: "net:reconnect-interval-max",
        kind: Kind::Time,
        default: "300",
        aliases: &[],
    },
    VarDef {
        name: "net:limit-rate",
        kind: Kind::Size,
        default: "0",
        aliases: &["xfer:rate-limit"],
    },
    VarDef {
        name: "net:limit-total-rate",
        kind: Kind::Size,
        default: "0",
        aliases: &[],
    },
    VarDef {
        name: "net:limit-max",
        kind: Kind::Size,
        default: "0",
        aliases: &[],
    },
    VarDef {
        name: "net:limit-total-max",
        kind: Kind::Size,
        default: "0",
        aliases: &[],
    },
    VarDef {
        name: "net:idle",
        kind: Kind::Time,
        default: "3m",
        aliases: &[],
    },
    VarDef {
        name: "net:persist-retries",
        kind: Kind::Int,
        default: "0",
        aliases: &[],
    },
    VarDef {
        name: "net:socket-buffer",
        kind: Kind::Size,
        default: "0",
        aliases: &[],
    },
    // ssl
    VarDef {
        name: "ssl:verify-certificate",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ssl:check-hostname",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "ssl:ca-file",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "ssl:cert-file",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "ssl:key-file",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "ssl:crl-file",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "ssl:priority",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "ssl:use-sni",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    // sftp
    VarDef {
        name: "sftp:auto-confirm",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "sftp:charset",
        kind: Kind::String,
        default: "UTF-8",
        aliases: &[],
    },
    VarDef {
        name: "sftp:connect-program",
        kind: Kind::String,
        default: "ssh -a -x",
        aliases: &[],
    },
    VarDef {
        name: "sftp:server-program",
        kind: Kind::String,
        default: "sftp",
        aliases: &[],
    },
    VarDef {
        name: "sftp:protocol-version",
        kind: Kind::Int,
        default: "6",
        aliases: &[],
    },
    VarDef {
        name: "sftp:max-packets-in-flight",
        kind: Kind::Int,
        default: "16",
        aliases: &[],
    },
    VarDef {
        name: "sftp:size-read",
        kind: Kind::Size,
        default: "32k",
        aliases: &[],
    },
    VarDef {
        name: "sftp:size-write",
        kind: Kind::Size,
        default: "32k",
        aliases: &[],
    },
    VarDef {
        name: "sftp:use-full-path",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    // xfer
    VarDef {
        name: "xfer:parallel",
        kind: Kind::Int,
        default: "1",
        aliases: &[],
    },
    VarDef {
        name: "xfer:timeout",
        kind: Kind::Time,
        default: "1d",
        aliases: &[],
    },
    VarDef {
        name: "xfer:use-temp-file",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "xfer:verify",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "xfer:rate-precise",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "xfer:rate-period",
        kind: Kind::Float,
        default: "15",
        aliases: &[],
    },
    VarDef {
        name: "xfer:eta-period",
        kind: Kind::Time,
        default: "120",
        aliases: &[],
    },
    VarDef {
        name: "xfer:buffer-size",
        kind: Kind::Size,
        default: "64k",
        aliases: &[],
    },
    VarDef {
        name: "xfer:clobber",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "xfer:auto-rename",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "xfer:disk-full-fatal",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "xfer:make-backup",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "xfer:keep-backup",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "xfer:backup-suffix",
        kind: Kind::String,
        default: "~%Y%m%d%H%M%S~",
        aliases: &[],
    },
    VarDef {
        name: "xfer:temp-file-name",
        kind: Kind::String,
        default: ".in.*",
        aliases: &[],
    },
    VarDef {
        name: "xfer:destination-directory",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "xfer:default-remote-dir",
        kind: Kind::String,
        default: ".",
        aliases: &[],
    },
    // pget
    VarDef {
        name: "pget:default-n",
        kind: Kind::Int,
        default: "5",
        aliases: &[],
    },
    VarDef {
        name: "pget:min-chunk-size",
        kind: Kind::Size,
        default: "1M",
        aliases: &[],
    },
    VarDef {
        name: "pget:save-status",
        kind: Kind::Time,
        default: "10",
        aliases: &[],
    },
    // mirror
    VarDef {
        name: "mirror:parallel",
        kind: Kind::Int,
        default: "5",
        aliases: &["mirror:parallel-transfer-count"],
    },
    VarDef {
        name: "mirror:only-newer",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "mirror:ignore-time",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "mirror:delete",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "mirror:dereference",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "mirror:no-empty-dirs",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "mirror:overwrite",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "mirror:sort-by",
        kind: Kind::String,
        default: "name",
        aliases: &[],
    },
    VarDef {
        name: "mirror:use-pget-n",
        kind: Kind::Int,
        default: "0",
        aliases: &[],
    },
    VarDef {
        name: "mirror:set-permissions",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    VarDef {
        name: "mirror:require-source",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "mirror:skip-noaccess",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "mirror:exclude-regex",
        kind: Kind::String,
        default: "(^|/)(\\.in\\.|\\.nfs)",
        aliases: &[],
    },
    VarDef {
        name: "mirror:include-regex",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "mirror:order",
        kind: Kind::String,
        default: "*.sfv *.sig *.md5* *.sum * */",
        aliases: &[],
    },
    VarDef {
        name: "mirror:parallel-directories",
        kind: Kind::Bool,
        default: "yes",
        aliases: &[],
    },
    // log
    VarDef {
        name: "log:enabled",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "log:file",
        kind: Kind::String,
        default: "",
        aliases: &[],
    },
    VarDef {
        name: "log:level",
        kind: Kind::Int,
        default: "9",
        aliases: &[],
    },
    VarDef {
        name: "log:max-size",
        kind: Kind::Size,
        default: "1M",
        aliases: &[],
    },
    VarDef {
        name: "log:show-time",
        kind: Kind::Bool,
        default: "no",
        aliases: &[],
    },
    VarDef {
        name: "log:prefix-error",
        kind: Kind::String,
        default: "**** ",
        aliases: &[],
    },
    VarDef {
        name: "log:prefix-note",
        kind: Kind::String,
        default: "---- ",
        aliases: &[],
    },
    VarDef {
        name: "log:prefix-recv",
        kind: Kind::String,
        default: "<--- ",
        aliases: &[],
    },
    VarDef {
        name: "log:prefix-send",
        kind: Kind::String,
        default: "---> ",
        aliases: &[],
    },
];

fn find_def(name: &str) -> Option<&'static VarDef> {
    VARS.iter().find(|d| d.name == name)
}

fn parse_default(def: &VarDef) -> Value {
    let raw = def.default;
    match def.kind {
        Kind::Bool => Value::Bool(parse_bool(raw).unwrap_or(false)),
        Kind::Int => Value::Int(parse_time(raw) as i64),
        Kind::Float => Value::Float(parse_time(raw)),
        Kind::Size => Value::Int(parse_number(raw).unwrap_or(0.0) as i64),
        Kind::Time => Value::Int(parse_time(raw) as i64),
        Kind::String => Value::String(raw.to_string()),
    }
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "yes" | "on" | "true" | "1" | "auto" => Some(true),
        "no" | "off" | "false" | "0" => Some(false),
        _ => None,
    }
}

/// Parse a size with optional K/M/G suffix (base 1024), e.g. `100K`, `16M`, `1G`.
/// An lftp `up:down` rate pair selects the download (second) component.
pub fn parse_number(s: &str) -> Result<f64> {
    let s = s.trim();
    let s = if let Some((_, down)) = s.split_once(':') {
        down.trim()
    } else {
        s
    };
    let s = s
        .strip_suffix('B')
        .or_else(|| s.strip_suffix('b'))
        .unwrap_or(s);
    let (num, mult): (&str, f64) =
        if let Some(n) = s.strip_suffix('K').or_else(|| s.strip_suffix('k')) {
            (n, 1024.0)
        } else if let Some(n) = s.strip_suffix('M').or_else(|| s.strip_suffix('m')) {
            (n, 1024.0 * 1024.0)
        } else if let Some(n) = s.strip_suffix('G').or_else(|| s.strip_suffix('g')) {
            (n, 1024.0 * 1024.0 * 1024.0)
        } else {
            (s, 1.0)
        };
    let n: f64 = num
        .trim()
        .parse()
        .map_err(|_| Error::Command(format!("invalid number '{s}'")))?;
    Ok(n * mult)
}

/// Parse a duration in seconds with optional `s`/`m`/`h`/`d` suffix.
pub fn parse_time(s: &str) -> f64 {
    let s = s.trim();
    let (num, mult) = if let Some(n) = s.strip_suffix('d').or_else(|| s.strip_suffix('D')) {
        (n, 86400.0)
    } else if let Some(n) = s.strip_suffix('h').or_else(|| s.strip_suffix('H')) {
        (n, 3600.0)
    } else if let Some(n) = s.strip_suffix('m').or_else(|| s.strip_suffix('M')) {
        // Disambiguate `60m` (minutes) from size suffixes: time parser is only
        // called on Time/Float variables, where `m` always means minutes.
        (n, 60.0)
    } else if let Some(n) = s.strip_suffix('s').or_else(|| s.strip_suffix('S')) {
        (n, 1.0)
    } else {
        (s, 1.0)
    };
    num.trim().parse::<f64>().unwrap_or(0.0) * mult
}

fn parse_value(kind: Kind, value: &str) -> Result<Value> {
    let raw = value.trim();
    match kind {
        Kind::Bool => parse_bool(raw)
            .map(Value::Bool)
            .ok_or_else(|| Error::Command(format!("invalid boolean value '{value}'"))),
        Kind::Int => Ok(Value::Int(parse_number(raw)? as i64)),
        Kind::Float => Ok(Value::Float(parse_time(raw))),
        Kind::Size => Ok(Value::Int(parse_number(raw)? as i64)),
        Kind::Time => Ok(Value::Int(parse_time(raw) as i64)),
        Kind::String => Ok(Value::String(value.to_string())),
    }
}

/// Case-insensitive prefix/suffix abbreviation matching for colon-separated names.
fn abbrev_matches(candidate: &str, input: &str) -> bool {
    let c: Vec<String> = candidate.split(':').map(str::to_ascii_lowercase).collect();
    let i: Vec<String> = input.split(':').map(str::to_ascii_lowercase).collect();
    if i.len() == 1 {
        let last = c.last().map(String::as_str).unwrap_or("");
        let q = i[0].as_str();
        return last.starts_with(q) || last.ends_with(q) || candidate.to_ascii_lowercase() == q;
    }
    if c.len() != i.len() {
        return false;
    }
    {
        c.iter()
            .zip(i.iter())
            .all(|(cp, ip)| cp.starts_with(ip.as_str()) || cp.ends_with(ip.as_str()))
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    map: BTreeMap<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        let mut map = BTreeMap::new();
        for def in VARS {
            map.insert(def.name.to_string(), parse_default(def));
        }
        Self { map }
    }
}

impl Settings {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.map.get(&key.to_ascii_lowercase())
    }

    /// Resolve a canonical name, alias or unique prefix/suffix abbreviation.
    /// Unknown names are returned unchanged (allowed for `set`, rejected for queries).
    pub fn resolve_key(&self, key: &str) -> Result<String> {
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(Error::Command("empty variable name".into()));
        }
        let canonical = if let Some(def) = find_def(&key) {
            Some(def.name.to_string())
        } else {
            VARS.iter()
                .find(|d| d.aliases.contains(&key.as_str()))
                .map(|d| d.name.to_string())
        };
        if let Some(c) = canonical {
            return Ok(c);
        }
        if self.map.contains_key(&key) {
            return Ok(key);
        }

        // Gather unique canonical matches from definitions, aliases and user keys.
        let mut matches = BTreeSet::new();
        let mut candidates: Vec<(&str, &str)> = VARS
            .iter()
            .flat_map(|d| {
                std::iter::once(d.name)
                    .chain(d.aliases.iter().copied())
                    .map(move |c| (c, d.name))
            })
            .collect();
        for user_key in self.map.keys() {
            candidates.push((user_key.as_str(), user_key.as_str()));
        }
        for (cand, target) in candidates {
            if abbrev_matches(cand, &key) {
                matches.insert(target.to_string());
            }
        }
        match matches.len() {
            0 => Ok(key),
            1 => Ok(matches.into_iter().next().unwrap_or_default()),
            _ => Err(Error::Command(format!(
                "ambiguous variable '{key}' (matches: {})",
                matches.into_iter().collect::<Vec<_>>().join(", ")
            ))),
        }
    }

    pub fn set(&mut self, key: &str, value: Value) {
        self.map.insert(key.to_ascii_lowercase(), value);
    }

    pub fn set_str(&mut self, key: &str, value: &str) -> Result<()> {
        let resolved = self.resolve_key(key)?;
        let kind = find_def(&resolved).map(|d| d.kind);
        let val = match kind {
            Some(k) => parse_value(k, value)?,
            None => {
                if let Some(b) = parse_bool(value) {
                    Value::Bool(b)
                } else if let Ok(n) = value.trim().parse::<i64>() {
                    Value::Int(n)
                } else if let Ok(f) = value.trim().parse::<f64>() {
                    Value::Float(f)
                } else {
                    Value::String(value.to_string())
                }
            }
        };
        self.map.insert(resolved, val);
        Ok(())
    }

    pub fn unset(&mut self, key: &str) -> Result<()> {
        let resolved = self.resolve_key(key)?;
        if let Some(def) = find_def(&resolved) {
            self.map.insert(resolved, parse_default(def));
        } else {
            self.map.remove(&resolved);
        }
        Ok(())
    }

    pub fn bool(&self, key: &str) -> bool {
        self.get(key).map(Value::as_bool).unwrap_or(false)
    }

    pub fn int(&self, key: &str) -> i64 {
        self.get(key).map(Value::as_i64).unwrap_or(0)
    }

    pub fn string(&self, key: &str) -> String {
        self.get(key).map(Value::as_str).unwrap_or_default()
    }

    pub fn entries(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.map.iter()
    }

    /// Formatted `set` line with quoting when needed.
    pub fn format_entry(key: &str, value: &Value) -> String {
        let v = value.as_str();
        if v.is_empty() || v.contains(char::is_whitespace) {
            format!("set {key} \"{v}\"")
        } else {
            format!("set {key} {v}")
        }
    }

    /// Parse a `set` command argument: `set [-a|-d] [key [value ...]]`.
    pub fn apply_set(&mut self, args: &[String]) -> Result<Option<String>> {
        if args.first().map(String::as_str) == Some("-a")
            || args.first().map(String::as_str) == Some("-d")
        {
            let flag = args[0].as_str();
            if args.len() > 1 {
                return Err(Error::Command(format!("unexpected arguments after {flag}")));
            }
            let mut out = String::new();
            if flag == "-d" {
                for def in VARS {
                    out.push_str(&Self::format_entry(def.name, &parse_default(def)));
                    out.push('\n');
                }
            } else {
                for (k, v) in &self.map {
                    out.push_str(&Self::format_entry(k, v));
                    out.push('\n');
                }
            }
            return Ok(Some(out.trim_end().to_string()));
        }
        if args.is_empty() {
            return self.apply_set(&["-a".to_string()]);
        }
        if args[0].starts_with('-') {
            return Err(Error::Command(format!("unknown set option '{}'", args[0])));
        }
        let key = self.resolve_key(&args[0])?;
        if args.len() == 1 {
            return match self.get(&key) {
                Some(v) => Ok(Some(Self::format_entry(&key, v))),
                None => Err(Error::Command(format!("unknown variable '{}'", args[0]))),
            };
        }
        let value = args[1..].join(" ");
        let value = value
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(&value)
            .to_string();
        self.set_str(&key, &value)?;
        Ok(None)
    }
}

pub type SharedSettings = Arc<RwLock<Settings>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_defaults() {
        let s = Settings::default();
        assert_eq!(s.string("cmd:default-protocol"), "ftp");
        assert_eq!(s.string("cmd:prompt"), "\\u@\\h:\\p> ");
        assert!(!s.bool("cmd:trace"));
        assert!(s.bool("cmd:show-status"));
        assert_eq!(s.int("net:timeout"), 300);
        assert_eq!(s.int("net:limit-rate"), 0);
        assert_eq!(s.int("cache:size"), 16 * 1024 * 1024);
        assert_eq!(s.int("sftp:size-read"), 32 * 1024);
        assert!(!s.bool("bmk:save-passwords"));
        assert!(s.bool("ssl:verify-certificate"));
        assert_eq!(s.int("pget:default-n"), 5);
    }

    #[test]
    fn aliases_preserve_old_keys() {
        let mut s = Settings::default();
        s.set_str("default-protocol", "sftp").unwrap();
        assert_eq!(s.string("cmd:default-protocol"), "sftp");
        s.set_str("prompt", "> ").unwrap();
        assert_eq!(s.string("cmd:prompt"), "> ");
        s.set_str("xfer:rate-limit", "100K").unwrap();
        assert_eq!(s.int("net:limit-rate"), 102400);
        s.set_str("ftp:timeout", "60").unwrap();
        assert_eq!(s.int("net:timeout"), 60);
        assert_eq!(s.resolve_key("interactive").unwrap(), "cmd:interactive");
        assert_eq!(s.resolve_key("debug").unwrap(), "cmd:debug");
    }

    #[test]
    fn case_insensitive() {
        let mut s = Settings::default();
        s.set_str("FTP:PASSIVE-MODE", "off").unwrap();
        assert!(!s.bool("ftp:passive-mode"));
        assert_eq!(s.resolve_key("CMD:PROMPT").unwrap(), "cmd:prompt");
    }

    #[test]
    fn unique_abbreviations() {
        let mut s = Settings::default();
        assert_eq!(s.resolve_key("pas").unwrap(), "ftp:passive-mode");
        s.set_str("pas", "no").unwrap();
        assert!(!s.bool("ftp:passive-mode"));
        assert_eq!(s.resolve_key("ssl-fo").unwrap(), "ftp:ssl-force");
        assert_eq!(s.resolve_key("ss:ver").unwrap(), "ssl:verify-certificate");
        assert_eq!(s.resolve_key("bmk:save").unwrap(), "bmk:save-passwords");
        assert_eq!(s.resolve_key("ocol").unwrap(), "cmd:default-protocol"); // suffix match
    }

    #[test]
    fn ambiguous_abbreviations() {
        let mut s = Settings::default();
        assert!(s.resolve_key("limit").is_err());
        assert!(s.resolve_key("net:limit").is_err());
        assert!(s.set_str("limit", "10").is_err());
        assert!(s.set_str("enable", "no").is_err());
    }

    #[test]
    fn boolean_parsing() {
        let mut s = Settings::default();
        for yes in ["yes", "YES", "on", "On", "true", "1"] {
            s.set_str("ftp:passive-mode", yes).unwrap();
            assert!(s.bool("ftp:passive-mode"), "{yes}");
        }
        for no in ["no", "NO", "off", "Off", "false", "0"] {
            s.set_str("ftp:passive-mode", no).unwrap();
            assert!(!s.bool("ftp:passive-mode"), "{no}");
        }
        assert!(s.set_str("ftp:passive-mode", "maybe").is_err());
    }

    #[test]
    fn size_and_time_parsing() {
        assert_eq!(parse_number("100K").unwrap(), 102400.0);
        assert_eq!(parse_number("2M").unwrap(), 2.0 * 1024.0 * 1024.0);
        assert_eq!(parse_number("1G").unwrap(), 1024.0 * 1024.0 * 1024.0);
        assert_eq!(parse_number("32k").unwrap(), 32768.0);
        assert_eq!(parse_number("0:100K").unwrap(), 102400.0);
        assert!(parse_number("nonsense").is_err());
        assert_eq!(parse_time("60m"), 3600.0);
        assert_eq!(parse_time("0.8s"), 0.8);
        assert_eq!(parse_time("1d"), 86400.0);
        assert_eq!(parse_time("30"), 30.0);

        let mut s = Settings::default();
        s.set_str("net:limit-rate", "250K").unwrap();
        assert_eq!(s.int("net:limit-rate"), 256000);
        s.set_str("net:timeout", "2m").unwrap();
        assert_eq!(s.int("net:timeout"), 120);
    }

    #[test]
    fn unknown_variable_set_but_query_errors() {
        let mut s = Settings::default();
        assert!(s.get("custom:flag").is_none());
        s.set_str("custom:flag", "hello").unwrap();
        assert_eq!(s.string("custom:flag"), "hello");
        assert!(s.set_str("unknown:var", "yes").is_ok());
        assert_eq!(
            s.apply_set(&["never:set".into()]).unwrap_err().exit_code(),
            2
        );
    }

    #[test]
    fn apply_set_listing_and_query() {
        let mut s = Settings::default();
        let all = s.apply_set(&["-a".into()]).unwrap().unwrap();
        assert!(all.contains("set cmd:default-protocol ftp"));
        assert!(!all.contains("set default-protocol "));
        let defs = s.apply_set(&["-d".into()]).unwrap().unwrap();
        assert!(defs.contains("set net:limit-rate 0"));
        s.apply_set(&["cmd:trace".into(), "yes".into()]).unwrap();
        assert_eq!(
            s.apply_set(&["cmd:trace".into()]).unwrap().unwrap(),
            "set cmd:trace true"
        );
        assert!(s.apply_set(&["cmd:trace".into(), "maybe".into()]).is_err());
        assert!(s.apply_set(&["-x".into()]).is_err());
        s.unset("cmd:trace").unwrap();
        assert!(!s.bool("cmd:trace"));
    }
}
