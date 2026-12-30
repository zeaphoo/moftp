//! Interpreter integration tests: `-c` / `-f` scripts, control flow, built-ins,
//! aliases, startup options and background jobs (WBS T8.1–T8.5).

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use tempfile::TempDir;

use async_trait::async_trait;
use moftp::commands::{
    Command as ShellCommand, CommandCtx, CommandResult, Output as ShellOutput, Runtime,
};
use moftp::lang::exec;
use moftp::Shell;

fn run_c(script: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_moftp"))
        .arg("-c")
        .arg(script)
        .output()
        .expect("failed to spawn moftp")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn echo_flags_quotes_and_escapes() {
    let out = run_c(r#"echo hello world; echo -n "no newline"; echo 'a;b&c'; echo foo\ bar"#);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "hello world\nno newlinea;b&c\nfoo bar\n");
}

#[test]
fn and_or_short_circuit_by_exit_code() {
    let out = run_c("set unknown_var && echo should-not-run || echo recovered");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "recovered\n");
    assert!(stderr(&out).contains("unknown variable"));

    let out = run_c("echo first && echo second || echo third");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "first\nsecond\n");
}

#[test]
fn sequence_newlines_and_trailing_semicolon() {
    let out = run_c("echo one\necho two;\necho three;");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "one\ntwo\nthree\n");
}

#[test]
fn group_runs_in_subcontext() {
    let out = run_c("(echo g1; set bogus || echo inner-fail); echo outer");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "g1\ninner-fail\nouter\n");
}

#[test]
fn background_simple_waits_for_completion() {
    let out = run_c("echo bg &; echo fg");
    assert_eq!(out.status.code(), Some(0));
    let s = stdout(&out);
    assert!(s.contains("fg"), "stdout={s}");
    assert!(s.contains("bg"), "stdout={s}");
}

#[test]
fn background_group_and_compound() {
    let out = run_c("(echo g1; echo g2) &; echo main");
    assert_eq!(out.status.code(), Some(0));
    let s = stdout(&out);
    assert!(
        s.contains("main") && s.contains("g1") && s.contains("g2"),
        "{s}"
    );

    let out = run_c("set bogus && echo nope &; echo after");
    assert_eq!(out.status.code(), Some(0));
    let s = stdout(&out);
    assert!(s.contains("after") && !s.contains("nope"), "{s}");
}

#[test]
fn alias_expansion_and_command_skip() {
    let out = run_c("alias greet echo hello; greet world; command greet ignored");
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(stdout(&out), "hello world\n");
    assert!(stderr(&out).contains("unknown command 'greet'"));
}

#[test]
fn alias_listing_and_unalias() {
    let out = run_c("alias zzz 'echo bye'; alias; unalias zzz; zzz");
    assert_eq!(out.status.code(), Some(2));
    assert!(stdout(&out).contains("alias zzz echo bye"));
    assert!(stderr(&out).contains("unknown command 'zzz'"));
}

#[test]
fn alias_loop_reports_error() {
    let out = run_c("alias a b; alias b a; a");
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("alias loop"));
}

#[test]
fn command_prefix_abbreviation_and_ambiguity() {
    let out = run_c("vers");
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("moftp"));

    let out = run_c("e");
    assert_eq!(out.status.code(), Some(2));
    let err = stderr(&out);
    assert!(err.contains("ambiguous command 'e'"), "{err}");
    assert!(err.contains("echo") && err.contains("eval") && err.contains("exit"));
}

#[test]
fn eval_plain_and_format() {
    let out = run_c("eval echo hello world");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "hello world\n");

    let out = run_c(r#"eval -f "echo $0 $@" alpha beta"#);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "alpha alpha beta\n");
}

#[test]
fn source_file_and_external_command() {
    let path = std::env::temp_dir().join(format!("moftp-source-{}.lftp", std::process::id()));
    std::fs::write(&path, "echo from-file\necho second-line\n").unwrap();
    let out = run_c(&format!("source {}", path.display()));
    std::fs::remove_file(&path).unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "from-file\nsecond-line\n");

    let out = run_c(r#"source -e "echo echo from-external""#);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "from-external\n");
}

#[test]
fn set_unset_and_fail_exit() {
    let out = run_c("set cmd:trace yes; echo traced; set cmd:trace no; echo quiet");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "traced\nquiet\n");
    assert_eq!(stderr(&out), "+ echo traced\n+ set cmd:trace no\n");

    let out = run_c("set -a");
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("set cmd:debug 0"));

    let out = run_c("set -d");
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("set net:timeout 300"));

    let out = run_c("set cmd:debug 2; set cmd:debug; unset cmd:debug; set cmd:debug");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "set cmd:debug 2\nset cmd:debug 0\n");

    let out = run_c("set cmd:fail-exit yes; set bogus; echo should-not-run");
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(stdout(&out), "");
}

#[test]
fn glob_flags_and_command_expansion() {
    let out = run_c("glob --exist Cargo.toml && echo found");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "found\n");

    let out = run_c("glob --not-exist definitely_missing_xyz_123 && echo absent");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "absent\n");

    let out = run_c("glob --exist definitely_missing_xyz_123");
    assert_eq!(out.status.code(), Some(1));

    let out = run_c("glob echo Cargo.toml");
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("Cargo.toml"));

    let out = run_c("glob -d echo 's*'");
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("src"));
}

#[test]
fn exit_uses_last_exit_code_and_explicit_code() {
    let out = run_c("set bogus; exit; echo never");
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(stdout(&out), "");

    let out = run_c("exit 7; echo never");
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(stdout(&out), "");

    let out = run_c("(exit 5; echo never); echo outer");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "outer\n");
}

#[test]
fn exit_bg_does_not_wait_for_sleeping_job() {
    let out = run_c("sleep 30 &; exit bg");
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn exit_kill_cancels_background_jobs() {
    let out = run_c("sleep 30 &; exit kill 3");
    assert_eq!(out.status.code(), Some(3));
}

#[test]
fn syntax_error_has_line_column_and_stops_script() {
    let out = run_c("echo ok; echo \"unterminated");
    assert_eq!(out.status.code(), Some(2));
    // Whole-script parse errors abort before any command executes.
    assert_eq!(stdout(&out), "");
    let err = stderr(&out);
    assert!(err.contains("line 1, column 15"), "{err}");
    assert!(err.contains("unterminated double quote"), "{err}");
}

#[test]
fn stdin_script_with_f_dash() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_moftp"))
        .arg("-f")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"echo from-stdin\necho second\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "from-stdin\nsecond\n");
}

#[test]
fn startup_site_e_and_script_order() {
    let out = Command::new(env!("CARGO_BIN_EXE_moftp"))
        .args(["--norc", "-d", "file:///tmp"])
        .args(["-e", "echo from-e"])
        .args(["-c", "pwd; echo from-c"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "from-e\n/tmp\nfrom-c\n");
}

#[test]
fn startup_interactive_placeholder() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_moftp"))
        .arg("--norc")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("ready"));
}

#[test]
fn help_history_version_sleep() {
    let out = run_c("help sleep");
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("sleep <time>"));

    let out = run_c("history");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "");

    let out = run_c("version");
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("moftp"));

    let out = run_c("sleep 10ms; echo woke");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "woke\n");
}

#[test]
fn version_and_help_flags() {
    let out = Command::new(env!("CARGO_BIN_EXE_moftp"))
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("moftp"));

    let out = Command::new(env!("CARGO_BIN_EXE_moftp"))
        .arg("--help")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("--norc"));
    assert!(stdout(&out).contains("-e <COMMANDS>"));
}

// ---------------------------------------------------------------------------
// Library-level tests: registry extensibility, job cancellation, sub-context
// ---------------------------------------------------------------------------

struct DemoCmd;

#[async_trait]
impl ShellCommand for DemoCmd {
    fn name(&self) -> &'static str {
        "demofoo"
    }
    fn aliases(&self) -> &'static [&'static str] {
        &["dfa"]
    }
    fn help(&self) -> &'static str {
        "demofoo - demo bundle command\nlong help body"
    }
    async fn run(&self, _ctx: &mut CommandCtx, _args: &[String]) -> CommandResult {
        CommandResult::with_output(0, "demo ok")
    }
}

struct DemoBundle;

#[async_trait]
impl ShellCommand for DemoBundle {
    fn name(&self) -> &'static str {
        "demobundle"
    }
    fn help(&self) -> &'static str {
        "demobundle - demo command bundle"
    }
    async fn run(&self, _ctx: &mut CommandCtx, _args: &[String]) -> CommandResult {
        CommandResult::ok()
    }
    fn subcommands(&self) -> Vec<Arc<dyn ShellCommand>> {
        vec![Arc::new(DemoCmd)]
    }
}

#[tokio::test]
async fn registry_bundle_and_prefix_lookup() {
    let rt = Runtime::default_script();
    let shell = Shell::new(rt.clone());
    shell.registry.register(Arc::new(DemoBundle));

    assert_eq!(shell.registry.lookup("demof").unwrap().name(), "demofoo");
    assert!(shell.registry.lookup("dem").is_err());
    assert_eq!(shell.registry.lookup("dfa").unwrap().name(), "demofoo");
    assert!(shell.registry.lookup("demobundle").is_ok());
    let help = shell.registry.help(Some("demof")).unwrap();
    assert!(help.contains("long help body"));
    let all = shell.registry.help(None).unwrap();
    assert!(all.contains("demofoo - demo bundle command"));
}

#[tokio::test]
async fn background_job_wait_and_cancellation() {
    let (output, out, _err) = ShellOutput::buffered();
    let rt = Runtime::default_script();
    // Replace output with a buffered handle.
    let rt = Runtime::new(
        rt.sessions(),
        rt.jobs(),
        rt.queue(),
        rt.scheduler(),
        output,
        false,
    );
    let shell = Shell::new(rt.clone());

    let code = shell
        .execute_script("sleep 20ms; echo bg-done &; echo fg-done")
        .await;
    assert_eq!(code, 0);
    assert_eq!(rt.jobs().wait(None).await.unwrap(), 0);
    let text = String::from_utf8(out.lock().unwrap().clone()).unwrap();
    assert!(
        text.contains("fg-done") && text.contains("bg-done"),
        "{text}"
    );

    // A cancelled job terminates promptly and propagates its token.
    let code = shell.execute_script("sleep 30 &").await;
    assert_eq!(code, 0);
    assert_eq!(rt.jobs().active_count(), 1);
    rt.jobs().cancel_all();
    let _ = rt.jobs().wait(None).await;
    assert_eq!(rt.jobs().active_count(), 0);
}

#[tokio::test]
async fn execute_script_alias_loop_and_exit_propagation() {
    let rt = Runtime::default_script();
    let _shell = Shell::new(rt.clone());
    assert_eq!(
        exec::execute_script(&rt, "alias x y; alias y x; x").await,
        2
    );
    assert_eq!(exec::execute_script(&rt, "exit 9; echo nope").await, 9);
    assert!(rt.exit_requested());
    assert_eq!(rt.exit_code(), 9);
}

// ---------------------------------------------------------------------------
// A3: output redirection (`>`, `>>`) and pipelines (`|`)
// ---------------------------------------------------------------------------

fn run_in(script: &str, dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_moftp"))
        .arg("--norc")
        .arg("-c")
        .arg(script)
        .current_dir(dir)
        .env("HOME", dir)
        .output()
        .expect("failed to spawn moftp")
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap()
}

#[test]
fn redirect_create_truncate_and_append() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    let out = run_in(
        "echo first > a.txt; echo second >> a.txt; echo third > a.txt; ! cat a.txt",
        p,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "third\n");
    assert_eq!(read(p, "a.txt"), "third\n");
}

#[test]
fn redirect_keeps_stderr_on_terminal() {
    let dir = TempDir::new().unwrap();
    let out = run_in("set bogus > out.txt; echo visible", dir.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "visible\n");
    assert!(
        stderr(&out).contains("unknown variable 'bogus'"),
        "{}",
        stderr(&out)
    );
    assert_eq!(read(dir.path(), "out.txt"), "");
}

#[test]
fn pipe_to_external_command() {
    let dir = TempDir::new().unwrap();
    let out = run_in("! printf 'alpha\nbeta\ngamma\n' | grep bet", dir.path());
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "beta\n");
}

#[test]
fn multi_stage_pipe_left_to_right() {
    let dir = TempDir::new().unwrap();
    let out = run_in("! printf 'c\na\nb\n' | sort | head -2 | wc -l", dir.path());
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out).trim(), "2");
}

#[test]
fn pipe_exit_code_is_last_stage() {
    let dir = TempDir::new().unwrap();
    let out = run_in("echo hi | false", dir.path());
    assert_eq!(out.status.code(), Some(1));

    let out = run_in("echo hi | false | wc -l", dir.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out).trim(), "0");

    let out = run_in(
        "! printf 'x\n' | grep nomatch || echo recovered",
        dir.path(),
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "recovered\n");
}

#[test]
fn pipe_and_redirection_with_and_or() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    let out = run_in("! printf 'foo\nbar\n' | grep foo && echo ok", p);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "foo\nok\n");

    let out = run_in(
        "! printf 'c\na\nb\n' | sort > sorted.txt && ! cat sorted.txt",
        p,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "a\nb\nc\n");
    assert_eq!(read(p, "sorted.txt"), "a\nb\nc\n");
}

#[test]
fn group_redirection_and_background_redirection() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    let out = run_in(
        "(echo g1; echo g2) > group.txt; echo bgreg > bg.txt &; echo fg; wait",
        p,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "fg\n");
    assert_eq!(read(p, "group.txt"), "g1\ng2\n");
    assert_eq!(read(p, "bg.txt"), "bgreg\n");
}

#[test]
fn get_then_pipe_to_head_and_redirect() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    std::fs::write(p.join("x.txt"), "l1\nl2\nl3\nl4\nl5\n").unwrap();
    let out = run_in(
        &format!(
            "open file://{}; get x.txt -o got.txt && cat got.txt | head -3 > head.txt; ! cat head.txt",
            p.display()
        ),
        p,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "l1\nl2\nl3\n");
    assert_eq!(read(p, "head.txt"), "l1\nl2\nl3\n");
}

#[test]
fn redirect_error_on_invalid_and_readonly_targets() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    let out = run_in("echo hi > missing_dir/f.txt; echo after", p);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "after\n");
    assert!(
        stderr(&out).contains("redirection: cannot open"),
        "{}",
        stderr(&out)
    );

    let ro = p.join("readonly");
    std::fs::create_dir(&ro).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
    }
    let out = run_in(
        &format!("echo hi > {}/denied.txt; echo still-alive", ro.display()),
        p,
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "still-alive\n");
    assert!(
        stderr(&out).contains("redirection: cannot open"),
        "{}",
        stderr(&out)
    );
    assert!(!ro.join("denied.txt").exists());
}

#[test]
fn pipe_failure_respects_fail_exit() {
    let dir = TempDir::new().unwrap();
    let out = run_in(
        "set cmd:fail-exit yes; echo hi | false; echo never",
        dir.path(),
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "");
}

#[test]
fn parse_errors_for_incomplete_redirections_and_pipes() {
    let dir = TempDir::new().unwrap();
    for script in [
        "echo hi >",
        "echo hi >> ; echo next",
        "echo hi | > out.txt",
        "echo hi > | cat",
        "echo a | | echo b",
        "echo a >>> out.txt",
    ] {
        let out = run_in(script, dir.path());
        assert_eq!(out.status.code(), Some(2), "script={script}");
        assert_eq!(stdout(&out), "", "script={script}");
        assert!(
            stderr(&out).contains("line 1,"),
            "script={script}: {}",
            stderr(&out)
        );
    }
}

#[test]
fn quoted_special_character_redirection_targets() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    let out = run_in(
        r#"echo 'a > b | c' > 'file name.txt'; echo second >> "it's #1.txt"; echo 中文 > 文\ 件.txt; ! cat 'file name.txt'; ! cat "it's #1.txt"; ! cat '文 件.txt'"#,
        p,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "a > b | c\nsecond\n中文\n");
    assert_eq!(read(p, "file name.txt"), "a > b | c\n");
    assert_eq!(read(p, "it's #1.txt"), "second\n");
    assert_eq!(read(p, "文 件.txt"), "中文\n");
}

#[test]
fn builtin_cat_reads_pipe_stdin() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    let out = run_in("echo piped | cat", p);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "piped\n");

    let out = run_in("echo piped | cat > copy.txt; ! cat copy.txt", p);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "piped\n");
    assert_eq!(read(p, "copy.txt"), "piped\n");
}

#[test]
fn large_pipe_output_spills_without_oom_or_temp_leaks() {
    let dir = TempDir::new().unwrap();
    let out = run_in("! seq 1 150000 | wc -l", dir.path());
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out).trim(), "150000");

    let out = run_in(
        &format!(
            "! seq 1 150000 | sort -r | head -2 > {}/big.txt; ! cat {}/big.txt",
            dir.path().display(),
            dir.path().display()
        ),
        dir.path(),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "99999\n99998\n");
    let leaked: Vec<_> = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".moftp-pipe-"))
        .collect();
    assert!(leaked.is_empty(), "leaked spill files: {leaked:?}");
}

#[test]
fn external_stderr_inherited_when_stdout_redirected() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    let out = run_in(
        "! sh -c 'echo out-line; echo err-line >&2' > captured.txt; echo done",
        p,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "done\n");
    assert_eq!(read(p, "captured.txt"), "out-line\n");
    assert!(stderr(&out).contains("err-line"), "{}", stderr(&out));
}
