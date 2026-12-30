//! Integration tests for WBS T10.1–T10.4, T9.1 and T9.4 using `file://` URLs,
//! `-c` scripts and the registered `FsCommands` bundle.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use flate2::write::GzEncoder;
use flate2::Compression;
use moftp::commands::{Output as ShellOutput, Runtime};
use moftp::Shell;
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
    home: PathBuf,
    xdg_config: PathBuf,
    xdg_data: PathBuf,
    system_rc: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        let home = root.path().join("home");
        let xdg_config = root.path().join("config");
        let xdg_data = root.path().join("data");
        let system_rc = root.path().join("system-rc.conf");
        for dir in [&home, &xdg_config, &xdg_data] {
            std::fs::create_dir_all(dir).unwrap();
        }
        Self {
            root,
            home,
            xdg_config,
            xdg_data,
            system_rc,
        }
    }

    fn tree(&self) -> PathBuf {
        let p = self.root.path().join("tree");
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn run(&self, script: &str, norc: bool) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_moftp"));
        if norc {
            cmd.arg("--norc");
        }
        cmd.arg("-c")
            .arg(script)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_DATA_HOME", &self.xdg_data)
            .env("MOFTP_SYSTEM_RC", &self.system_rc)
            .env_remove("LFTP_PASSWORD")
            .env_remove("MOFTP_PASSWORD")
            .output()
            .expect("failed to spawn moftp")
    }

    fn c(&self, script: &str) -> Output {
        self.run(script, true)
    }

    fn open(&self, tree: &Path) -> String {
        format!("open file://{}; ", tree.display())
    }

    fn bookmarks_file(&self) -> PathBuf {
        self.xdg_data.join("moftp/bookmarks")
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn assert_ok(out: &Output) {
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        stdout(out),
        stderr(out)
    );
}

#[test]
fn open_navigation_and_listings() {
    let fx = Fixture::new();
    let tree = fx.tree();
    std::fs::create_dir_all(tree.join("sub/deep")).unwrap();
    std::fs::write(tree.join("a.txt"), b"hello\n").unwrap();
    std::fs::write(tree.join("sub/b.txt"), b"world").unwrap();
    std::fs::write(tree.join(".hidden"), b"dot").unwrap();

    let script = format!(
        "{}pwd; ls -1; ls -1a; cls -1aF; nlist; cd sub; pwd; cd -; pwd; cdup; \
         lcd ..; lpwd; lcd -; lpwd; session; slot",
        fx.open(&tree)
    );
    let out = fx.c(&script);
    assert_ok(&out);
    let s = stdout(&out);
    let lines: Vec<&str> = s.lines().collect();
    assert_eq!(lines[0], tree.to_string_lossy());
    assert!(s.contains("a.txt") && s.contains("sub"), "{s}");
    assert!(s.contains(".hidden"), "{s}");
    assert!(s.contains("sub/"), "cls -F classify: {s}");
    // Dotfiles are visible by default (server decides); `ls -1` and `nlist`
    // therefore include `.hidden` on LocalFs.
    assert_eq!(&lines[1..4], &[".hidden", "a.txt", "sub"]);
    assert_eq!(lines[11], "a.txt");
    assert_eq!(lines[12], "sub");
    assert!(s.contains(&tree.join("sub").to_string_lossy().into_owned()));
    assert!(s.contains("[0] file://"), "session listing: {s}");
}

#[test]
fn mkdir_p_rm_r_mv_ln_s_and_rm() {
    let fx = Fixture::new();
    let tree = fx.tree();
    std::fs::write(tree.join("src.txt"), b"payload").unwrap();

    std::fs::create_dir_all(tree.join("doomed/x")).unwrap();
    std::fs::write(tree.join("doomed/x/j.txt"), b"junk").unwrap();
    let script = format!(
        "{}mkdir -p a/b/c; mkdir -p -f a/b/c; mv src.txt a/b/c/moved.txt; \
         ln -s a/b/c/moved.txt link.txt; cls -l link.txt; \
         rm -r doomed; ls -1; cat a/b/c/moved.txt",
        fx.open(&tree)
    );
    let out = fx.c(&script);
    assert_ok(&out);
    assert_eq!(stdout(&out).lines().last(), Some("payload"));
    assert!(tree.join("a/b/c/moved.txt").is_file());
    assert_eq!(
        std::fs::read_link(tree.join("link.txt"))
            .unwrap()
            .to_string_lossy(),
        "a/b/c/moved.txt"
    );
    assert!(!tree.join("doomed").exists());
    let listing = stdout(&out);
    assert!(
        listing.contains("link.txt@ -> a/b/c/moved.txt"),
        "{listing}"
    );

    let out = fx.c(&format!("{}rm src.txt", fx.open(&tree)));
    assert_eq!(out.status.code(), Some(1));
    assert!(!stderr(&out).is_empty());
}

#[test]
fn chmod_octal_and_symbolic_modes() {
    let fx = Fixture::new();
    let tree = fx.tree();
    std::fs::write(tree.join("f1"), b"1").unwrap();
    std::fs::write(tree.join("f2"), b"2").unwrap();
    std::fs::write(tree.join("f3"), b"3").unwrap();

    let script = format!(
        "{}chmod 0600 f1; chmod u+x,go-w f2; chmod u=rw,g=r,o= f3",
        fx.open(&tree)
    );
    let out = fx.c(&script);
    assert_ok(&out);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(tree.join("f1"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(tree.join("f2"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o744
    );
    assert_eq!(
        std::fs::metadata(tree.join("f3"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o640
    );

    let out = fx.c(&format!("{}chmod bogus f1", fx.open(&tree)));
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("invalid mode"));
}

#[test]
fn cat_zcat_and_cache_control() {
    let fx = Fixture::new();
    let tree = fx.tree();
    std::fs::write(tree.join("plain.txt"), b"abc").unwrap();
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(b"compressed-data").unwrap();
    std::fs::write(tree.join("data.gz"), gz.finish().unwrap()).unwrap();

    let script = format!(
        "{}cat plain.txt; zcat data.gz; cat data.gz; cache on; \
         ls -1; cache stat; cache off; cache flush; cache expire 10; cache expire; cache stat; rels -1",
        fx.open(&tree)
    );
    let out = fx.c(&script);
    assert_ok(&out);
    let s = stdout(&out);
    assert_eq!(s.matches("abc").count(), 1);
    assert_eq!(s.matches("compressed-data").count(), 2);
    assert!(s.contains("cache:") && s.contains("expire 10s"), "{s}");
    assert!(s.lines().any(|l| l == "10"), "cache expire query: {s}");
}

#[test]
fn du_find_size_mdtm_and_list_options() {
    let fx = Fixture::new();
    let tree = fx.tree();
    std::fs::create_dir_all(tree.join("sub/empty")).unwrap();
    std::fs::write(tree.join("a.txt"), b"12345").unwrap();
    std::fs::write(tree.join("sub/b.txt"), b"1234567890").unwrap();

    let script = format!(
        "{}du -ab -c; du -s; du -d 0 -c; du --exclude=*.txt -ab; \
         find -d 2; find -d 1; find -l -d 0; \
         size a.txt; mdtm a.txt; \
         cls -lhF --sort=size; ls -l --time-style=long-iso",
        fx.open(&tree)
    );
    let out = fx.c(&script);
    assert_ok(&out);
    let s = stdout(&out);
    assert!(s.contains("5\t"), "du bytes: {s}");
    assert!(s.contains("10\t"), "du nested bytes: {s}");
    assert!(s.contains("total\t15"), "du -c total: {s}");
    assert!(
        s.contains(&format!("{}\n", tree.join("sub/b.txt").display())),
        "find full path: {s}"
    );
    assert!(s.contains("5 a.txt"), "size output: {s}");
    assert!(s.lines().any(|l| l.contains("202")), "mdtm output: {s}");
    assert!(s.contains("drwx"), "long listing perms: {s}");
    assert!(s.contains("sub/"), "classify: {s}");
}

#[test]
fn find_depth_and_long_format() {
    let fx = Fixture::new();
    let tree = fx.tree();
    std::fs::create_dir_all(tree.join("sub/deep")).unwrap();
    std::fs::write(tree.join("a.txt"), b"12345").unwrap();
    std::fs::write(tree.join("sub/b.txt"), b"1234567890").unwrap();
    std::fs::write(tree.join("sub/deep/c.txt"), b"x").unwrap();
    let out = fx.c(&format!(
        "{}find -d 2; echo ---; find -d 4 -l",
        fx.open(&tree)
    ));
    assert_ok(&out);
    assert!(stderr(&out).is_empty(), "stderr={}", stderr(&out));
    let s = stdout(&out);
    let (shallow, deep) = s.split_once("---\n").unwrap();
    let shallow: Vec<&str> = shallow.lines().collect();
    assert_eq!(shallow.len(), 3, "{shallow:?}");
    assert!(!shallow.iter().any(|l| l.contains("deep")), "{shallow:?}");
    assert!(
        deep.contains(&format!("{}/sub/deep/c.txt", tree.display())),
        "{deep}"
    );
    assert!(deep.contains("-rw"), "long find format: {deep}");
}

#[test]
fn quote_site_and_debug_errors() {
    let fx = Fixture::new();
    let tree = fx.tree();
    std::fs::write(tree.join("a"), b"a").unwrap();

    let out = fx.c(&format!(
        "{}debug 2; debug; debug off; quote NOOP; site CHMOD 644 a",
        fx.open(&tree)
    ));
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert_eq!(
        err.matches("not supported by this backend").count(),
        2,
        "quote/site error hint: {err}"
    );
    assert_eq!(stdout(&out), "2\n");

    let out = fx.c(&format!(
        "{}quote \"NOOP real_newline\nPASS secret\"",
        fx.open(&tree)
    ));
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("CR or LF"));
    assert!(!stderr(&out).contains("secret"));
}

#[test]
fn bookmarks_add_list_open_bm_path_and_no_password_persisted() {
    let fx = Fixture::new();
    let tree = fx.tree();
    std::fs::create_dir_all(tree.join("sub")).unwrap();
    std::fs::write(tree.join("sub/x.txt"), b"x").unwrap();
    let url = format!("sftp://alice:topsecret@127.0.0.1:2222{}", tree.display());
    let safe_url = format!("sftp://alice@127.0.0.1:2222{}", tree.display());

    let script = format!(
        "bookmark add secret '{url}'; bookmark list; bookmark add local file://{}; \
         bookmark; bookmark del local; bookmark list",
        tree.display()
    );
    let out = fx.c(&script);
    assert_ok(&out);
    let text = std::fs::read_to_string(fx.bookmarks_file()).unwrap();
    assert!(
        !text.contains("topsecret"),
        "password must not be persisted: {text}"
    );
    assert!(
        text.contains("secret\tsftp://alice@127.0.0.1:2222"),
        "{text}"
    );
    assert!(
        stdout(&out).contains("secret\tsftp://alice@"),
        "bookmark listing: {}",
        stdout(&out)
    );

    // `open <bookmark-name>` resolves the bookmark, and `bm:` appends subpaths.
    let out = fx.c("bookmark add home file:///tmp; open home; pwd; bookmark edit home file:///var; bookmark list");
    assert_ok(&out);
    assert!(stdout(&out).contains("/tmp"));
    assert!(stdout(&out).contains("home\tfile:///var"));

    let out = fx.c(&format!(
        "bookmark add t '{}'; open bm:t/sub; pwd",
        safe_url
    ));
    // Safe URL points to 127.0.0.1:2222 (no SFTP server) -> connection error.
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("connection failed") || stderr(&out).contains("auth"),
        "{:?}",
        stderr(&out)
    );

    // Verify `bm:` URL path appending via config helper directly.
    let mut store = moftp::config::BookmarkStore::from_path(fx.bookmarks_file()).unwrap();
    store
        .set("bmtest", "sftp://alice@127.0.0.1:2222/base/dir")
        .unwrap();
    assert_eq!(
        moftp::config::resolve_bm_scheme("bm:bmtest/sub", &store)
            .unwrap()
            .unwrap(),
        "sftp://alice@127.0.0.1:2222/base/dir/sub"
    );
}

#[test]
fn rc_loading_order_and_norc() {
    let fx = Fixture::new();
    std::fs::write(
        &fx.system_rc,
        "set cmd:trace yes\nalias sysrc echo SYSTEM\n",
    )
    .unwrap();
    std::fs::write(
        fx.home.join(".moftrc"),
        "alias hrc echo HOME\nalias sysrc echo HOME_OVERRIDE\n",
    )
    .unwrap();
    let xdg_rc = fx.xdg_config.join("moftp/rc");
    std::fs::create_dir_all(xdg_rc.parent().unwrap()).unwrap();
    std::fs::write(&xdg_rc, "alias xrc echo XDG\n").unwrap();

    let out = fx.run("sysrc; hrc; xrc; set cmd:trace", false);
    assert_ok(&out);
    assert_eq!(
        stdout(&out),
        "HOME_OVERRIDE\nHOME\nXDG\nset cmd:trace true\n"
    );

    let out = fx.run("sysrc; hrc; xrc", true);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("unknown command 'sysrc'"));
}

#[test]
fn mrm_mmv_mkdir_and_nlist_flags() {
    let fx = Fixture::new();
    let tree = fx.tree();
    std::fs::create_dir_all(tree.join("dest")).unwrap();
    for name in ["a1.log", "a2.log", "keep.txt"] {
        std::fs::write(tree.join(name), b"x").unwrap();
    }
    let script = format!(
        "{}mmv -O dest '*.log'; nlist; mrm 'dest/*.log'; nlist dest",
        fx.open(&tree)
    );
    let out = fx.c(&script);
    assert_ok(&out);
    assert!(!tree.join("dest/a1.log").exists());
    assert!(tree.join("keep.txt").exists());
}

#[test]
fn open_e_and_user_and_close_reopen() {
    let fx = Fixture::new();
    let tree = fx.tree();
    std::fs::write(tree.join("f"), b"data").unwrap();
    let script = format!(
        "open -e 'pwd; cat f' file://{}; user bob,pw; user; close; reopen; pwd; close -a; session",
        tree.display()
    );
    let out = fx.c(&script);
    assert_ok(&out);
    let s = stdout(&out);
    assert!(s.contains("data"), "{s}");
    assert!(s.contains("set user to bob"), "{s}");
    assert!(s.contains("no sessions"), "{s}");
}

#[test]
fn cls_glob_case_insensitivity_and_cache_size() {
    let fx = Fixture::new();
    let tree = fx.tree();
    std::fs::write(tree.join("A.TXT"), b"a").unwrap();
    std::fs::write(tree.join("b.txt"), b"b").unwrap();
    let script = format!(
        "{}cls -1 '*.txt'; cls -1i '*.txt'; cache size 32K; cache size; cache stat",
        fx.open(&tree)
    );
    let out = fx.c(&script);
    assert_ok(&out);
    let s = stdout(&out);
    let (first, rest) = s.split_once("A.TXT").unwrap();
    assert_eq!(first, "b.txt\n");
    assert!(rest.contains("b.txt"), "{s}");
    assert!(s.contains("32768"), "cache size limit: {s}");
}

#[test]
fn env_password_and_bye_alias() {
    let fx = Fixture::new();
    let tree = fx.tree();
    let out = Command::new(env!("CARGO_BIN_EXE_moftp"))
        .arg("--norc")
        .args(["-u", "alice", "--env-password", "-c", "user"])
        .env("LFTP_PASSWORD", "env-secret")
        .env("HOME", &fx.home)
        .env("XDG_CONFIG_HOME", &fx.xdg_config)
        .env("XDG_DATA_HOME", &fx.xdg_data)
        .env("MOFTP_SYSTEM_RC", &fx.system_rc)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("set user to alice"));

    let out = fx.c(&format!("{}open -s 0; slot; bye 0", fx.open(&tree)));
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("* [0] file://"));
}

#[test]
fn bookmark_import() {
    let fx = Fixture::new();
    let file = fx.root.path().join("imported-bookmarks");
    std::fs::write(&file, "imported\tsftp://bob:secret@host.example/pub\n").unwrap();
    let out = fx.c(&format!("bookmark import {}", file.display()));
    assert_ok(&out);
    assert!(stdout(&out).contains("imported 1 bookmark"));
    let text = std::fs::read_to_string(fx.bookmarks_file()).unwrap();
    assert!(
        text.contains("imported\tsftp://bob@host.example/pub"),
        "{text}"
    );
    assert!(!text.contains("secret"));
}

#[tokio::test]
async fn runtime_run_script_with_registered_fs_commands() {
    let fx = Fixture::new();
    let tree = fx.tree();
    let (output, out, _err) = ShellOutput::buffered();
    let rt = Runtime::default_script();
    let rt = Runtime::new(
        rt.sessions(),
        rt.jobs(),
        rt.queue(),
        rt.scheduler(),
        output,
        false,
    );
    let shell = Shell::new(rt.clone());
    let script = format!(
        "{}cat x/hello.txt; size x/hello.txt; ls -1 x",
        fx.open(&tree)
    );
    std::fs::create_dir_all(tree.join("x")).unwrap();
    std::fs::write(tree.join("x/hello.txt"), b"hi\n").unwrap();
    let code = shell.execute_script(&script).await;
    assert_eq!(code, 0);
    let text = String::from_utf8(out.lock().unwrap().clone()).unwrap();
    assert!(text.contains("hi\n3 x/hello.txt"), "{text}");
}
