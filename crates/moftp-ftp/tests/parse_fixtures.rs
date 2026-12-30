//! Real-world FTP LIST / MLSD / EPLF output samples (WBS T2.2).
//! At least 5 samples per format, including symlinks, spaces, Chinese names,
//! DOS `<DIR>`, EPLF and unparseable lines degrading to `EntryKind::Unknown`.

use chrono::DateTime;
use moftp_core::types::EntryKind;
use moftp_ftp::parse::{
    parse_dos, parse_eplf, parse_fallback, parse_line, parse_mlsd, parse_posix, ListFormat,
};

fn utc(s: &str) -> DateTime<chrono::Utc> {
    DateTime::parse_from_rfc3339(s)
        .unwrap()
        .with_timezone(&chrono::Utc)
}

#[test]
fn mlsd_fixtures() {
    // 1. pyftpdlib MLSD
    let e = parse_mlsd(
        "type=file;size=12;modify=20260101000000;UNIX.mode=0644; README.txt",
        "/root",
    )
    .unwrap();
    assert_eq!(e.name, "README.txt");
    assert_eq!(e.path, "/root/README.txt");
    assert_eq!(e.kind, EntryKind::File);
    assert_eq!(e.size, Some(12));
    assert_eq!(e.perms, Some(0o100644));
    assert_eq!(e.modified, Some(utc("2026-01-01T00:00:00Z")));

    // 2. vsftpd MLSD with fractional modify and perm fact
    let e = parse_mlsd(
        "type=file;size=1048576;modify=20260601123456.500;perm=rw-r--r--;UNIX.mode=0644; resume.bin",
        "/pub",
    )
    .unwrap();
    assert_eq!(e.size, Some(1048576));
    assert_eq!(e.perms, Some(0o100644));
    assert_eq!(e.modified, Some(utc("2026-06-01T12:34:56.500Z")));

    // 3. Directory with spaces and Chinese characters (FileZilla Server MLSD)
    let e = parse_mlsd(
        "type=dir;modify=20260101000000;UNIX.mode=0755; 中文 目录 with spaces",
        "/",
    )
    .unwrap();
    assert_eq!(e.name, "中文 目录 with spaces");
    assert_eq!(e.path, "/中文 目录 with spaces");
    assert_eq!(e.kind, EntryKind::Dir);
    assert_eq!(e.perms, Some(0o040755));

    // 4. UNIX symlink fact (ProFTPD)
    let e = parse_mlsd(
        "type=OS.unix=slink:README.txt;size=10;modify=20260101000000;UNIX.mode=0777; link.txt",
        "/root",
    )
    .unwrap();
    assert_eq!(e.kind, EntryKind::Link);
    assert_eq!(e.link_target.as_deref(), Some("README.txt"));
    assert_eq!(e.perms, Some(0o120777));

    // 5. MLST absolute pathname with leading blank (RFC 3659 §7.2)
    let e = parse_mlsd(
        " type=dir;modify=20260101000000;UNIX.mode=0755; /sub1/",
        "/root",
    )
    .unwrap();
    assert_eq!(e.name, "sub1");
    assert_eq!(e.path, "/root/sub1");
    assert_eq!(e.kind, EntryKind::Dir);

    // 6. MLSD escaped semicolon and space in name
    let e = parse_mlsd(
        "type=file;size=7;modify=20260101000000; a\\;b\\ c.txt",
        "/root",
    )
    .unwrap();
    assert_eq!(e.name, "a;b c.txt");
    assert_eq!(e.size, Some(7));

    // cdir/pdir are skipped
    assert!(parse_mlsd("type=cdir;modify=20260101000000; .", "/").is_none());
    assert!(parse_mlsd("type=pdir;modify=20260101000000; ..", "/").is_none());
}

#[test]
fn posix_list_fixtures() {
    // 1. GNU coreutils `ls -l` with ISO datetime
    let e = parse_posix(
        "-rw-r--r-- 1 user group 12 2026-01-01 00:00 README.txt",
        "/root",
        "UTC",
    )
    .unwrap();
    assert_eq!(e.kind, EntryKind::File);
    assert_eq!(e.size, Some(12));
    assert_eq!(e.perms, Some(0o100644));
    assert_eq!(e.modified, Some(utc("2026-01-01T00:00:00Z")));

    // 2. vsftpd classic month/day/time + symlink target
    let e = parse_posix(
        "lrwxrwxrwx    2 ftp      ftp            11 Jan  1 00:00 link.txt -> README.txt",
        "/root",
        "UTC",
    )
    .unwrap();
    assert_eq!(e.kind, EntryKind::Link);
    assert_eq!(e.name, "link.txt");
    assert_eq!(e.link_target.as_deref(), Some("README.txt"));
    assert_eq!(e.perms, Some(0o120777));

    // 3. Directory with spaces and Chinese name
    let e = parse_posix(
        "drwxr-xr-x   3 alice    staff        4096 2026-01-01 00:00 中文 目录 name",
        "/root",
        "UTC",
    )
    .unwrap();
    assert_eq!(e.name, "中文 目录 name");
    assert_eq!(e.path, "/root/中文 目录 name");
    assert_eq!(e.kind, EntryKind::Dir);
    assert_eq!(e.perms, Some(0o040755));

    // 4. ProFTPD with unknown ('?') permission bits and ACL '+'
    let e = parse_posix(
        "-rw?r--r--+ 1 ftp ftp 37 2026-01-01 00:00 hello world.txt",
        "/root",
        "UTC",
    )
    .unwrap();
    assert_eq!(e.name, "hello world.txt");
    assert_eq!(e.size, Some(37));
    assert_eq!(e.perms, Some(0o100644));

    // 5. Month/day/year (no clock) + setuid / executable
    let e = parse_posix(
        "-rwsr-xr-x 1 root root 45 Jan  1  2026 exec.sh",
        "/root",
        "UTC",
    )
    .unwrap();
    assert_eq!(e.perms, Some(0o104755));
    assert_eq!(e.size, Some(45));
    assert_eq!(e.modified, Some(utc("2026-01-01T00:00:00Z")));

    // 6. Timezone offset (+0800) applied to POSIX timestamp
    let e = parse_posix(
        "-rw-r--r-- 1 u g 100 2026-01-01 08:00 file#.txt",
        "/root",
        "+0800",
    )
    .unwrap();
    assert_eq!(e.name, "file#.txt");
    assert_eq!(e.modified, Some(utc("2026-01-01T00:00:00Z")));

    // `total N` is not an entry
    assert!(parse_posix("total 1024", "/root", "UTC").is_none());
}

#[test]
fn dos_list_fixtures() {
    // 1. IIS 12-hour AM with <DIR>
    let e = parse_dos(
        "01-01-26  12:00AM       <DIR>          sub1",
        "/root",
        "UTC",
    )
    .unwrap();
    assert_eq!(e.name, "sub1");
    assert_eq!(e.kind, EntryKind::Dir);
    assert_eq!(e.size, None);
    assert_eq!(e.modified, Some(utc("2026-01-01T00:00:00Z")));

    // 2. IIS 12-hour PM
    let e = parse_dos(
        "01-01-26  01:00PM                 12 README.txt",
        "/root",
        "UTC",
    )
    .unwrap();
    assert_eq!(e.kind, EntryKind::File);
    assert_eq!(e.size, Some(12));
    assert_eq!(e.modified, Some(utc("2026-01-01T13:00:00Z")));

    // 3. 24-hour with ISO date, space and Chinese filename
    let e = parse_dos(
        "2026-01-01  00:00              128 中文 测试.txt",
        "/root",
        "UTC",
    )
    .unwrap();
    assert_eq!(e.name, "中文 测试.txt");
    assert_eq!(e.size, Some(128));
    assert_eq!(e.modified, Some(utc("2026-01-01T00:00:00Z")));

    // 4. Thousands separator in size
    let e = parse_dos(
        "01-01-26  00:00            1,048,576 resume.bin",
        "/root",
        "UTC",
    )
    .unwrap();
    assert_eq!(e.size, Some(1048576));

    // 5. Midnight 12:00PM / 12:00AM edge case + directory with spaces
    let e = parse_dos(
        "01-01-26  12:00PM       <DIR>          my dir",
        "/root",
        "UTC",
    )
    .unwrap();
    assert_eq!(e.name, "my dir");
    assert_eq!(e.kind, EntryKind::Dir);
    assert_eq!(e.modified, Some(utc("2026-01-01T12:00:00Z")));

    // 6. Timezone applied to DOS time
    let e = parse_dos(
        "01-01-26  08:00                   0 empty.bin",
        "/root",
        "-0500",
    )
    .unwrap();
    assert_eq!(e.size, Some(0));
    assert_eq!(e.modified, Some(utc("2026-01-01T13:00:00Z")));
}

#[test]
fn eplf_fixtures() {
    // 1. Typical pure-ftpd EPLF file
    let e = parse_eplf(
        "+i8388621.48594,m825718503,r,s607,u1005,g100,README.txt",
        "/root",
    )
    .unwrap();
    assert_eq!(e.kind, EntryKind::File);
    assert_eq!(e.size, Some(607));
    assert_eq!(e.name, "README.txt");
    assert_eq!(e.modified, Some(utc("1996-03-01T22:15:03Z")));

    // 2. EPLF directory (leading '/')
    let e = parse_eplf(
        "+/i8388621.48594,m1767225600,r,s4096,u1005,g100,sub1",
        "/root",
    )
    .unwrap();
    assert_eq!(e.kind, EntryKind::Dir);
    assert_eq!(e.size, None);
    assert_eq!(e.path, "/root/sub1");
    assert_eq!(e.modified, Some(utc("2026-01-01T00:00:00Z")));

    // 3. EPLF filename with spaces
    let e = parse_eplf("+i1,m1767225600,r,s37,hello world.txt", "/root").unwrap();
    assert_eq!(e.name, "hello world.txt");
    assert_eq!(e.size, Some(37));

    // 4. EPLF fractional mtime
    let e = parse_eplf("+i1,m1767225600.250,r,s12,a.txt", "/root").unwrap();
    assert_eq!(e.modified, Some(utc("2026-01-01T00:00:00.250Z")));

    // 5. EPLF minimal line without facts except name
    let e = parse_eplf("+unknown.txt", "/root").unwrap();
    assert_eq!(e.name, "unknown.txt");
    assert_eq!(e.kind, EntryKind::Unknown);
    assert_eq!(e.size, None);
}

#[test]
fn fallback_fixtures_never_panic() {
    let lines = [
        "VMS file;1                 12-JAN-2026 00:00",
        "some custom server output :: weird::entry",
        "?!? unparseable \u{fffd} \t line",
        "total 4096",
        "",
        ".",
        "..",
    ];
    let mut results = Vec::new();
    for line in lines {
        let (entry, fmt) = parse_line(line, "/root", "UTC");
        assert!(fmt == ListFormat::Fallback || entry.is_none(), "{line:?}");
        if let Some(e) = entry {
            assert_eq!(e.kind, EntryKind::Unknown, "{line:?}");
            assert!(e.path.starts_with("/root/"), "{}", e.path);
            results.push(e);
        }
    }
    assert_eq!(results.len(), 3);
    assert!(parse_fallback("total 4096", "/root").is_none());
    assert!(parse_fallback("", "/root").is_none());
}

#[test]
fn priority_detection() {
    let (_, fmt) = parse_line("type=file;size=1;modify=20260101000000; a.txt", "/", "UTC");
    assert_eq!(fmt, ListFormat::Mlsd);
    let (_, fmt) = parse_line("-rw-r--r-- 1 u g 1 2026-01-01 00:00 a.txt", "/", "UTC");
    assert_eq!(fmt, ListFormat::Posix);
    let (_, fmt) = parse_line("01-01-26  12:00AM                  1 a.txt", "/", "UTC");
    assert_eq!(fmt, ListFormat::Dos);
    let (_, fmt) = parse_line("+i1,m1767225600,r,s1,a.txt", "/", "UTC");
    assert_eq!(fmt, ListFormat::Eplf);
}
