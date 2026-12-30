//! Control-flow executor for the moftp script language (WBS T8.3).
//!
//! `&&` / `||` short-circuit on exit codes, `&` submits a re-interpreted script
//! to [`JobManager`] with cancellation propagation, `( ... )` runs in a child
//! runtime context, and `>` / `>>` / `|` implement output redirection and
//! pipelines (A3).

use std::fs::OpenOptions;
use std::io;
use std::process::Stdio;

use tokio::io::AsyncReadExt;
use tokio::process::Command as TokioCommand;

use crate::commands::jobs::{captured_exec, captured_runtime};
use crate::commands::{ExecOpts, OutputHandle, PipeStdin, PipeStdinWriter, Runtime};
use crate::lang::ast::{quote_word, Node, Script};
use crate::lang::parser::parse;

/// Parse and execute a script string, returning the final exit code.
/// Lexical/syntax errors report their line and column and return exit code 2.
pub async fn execute_script(rt: &Runtime, text: &str) -> i32 {
    let script = match parse(text) {
        Ok(script) => script,
        Err(err) => {
            let _ = rt.stderr().write_line(&err.to_string());
            return err.code();
        }
    };
    let code = execute_node(rt, &Node::Seq(script.nodes)).await;
    if rt.exit_requested() {
        rt.exit_code()
    } else {
        code
    }
}

/// Execute one AST node in `rt`, updating `rt.last_exit_code`.
pub async fn execute_node(rt: &Runtime, node: &Node) -> i32 {
    if rt.exit_requested() {
        return rt.exit_code();
    }
    if rt.cancel_token().is_cancelled() {
        rt.set_last_exit_code(130);
        return 130;
    }
    match node {
        Node::Simple { argv, .. } => {
            if argv.is_empty() {
                return 0;
            }
            // `!` / `local` explicitly invoke a local shell command.
            let code = if let Some(cmdline) = explicit_external_cmdline(argv) {
                run_external_stage(rt, &cmdline, None, &StageSink::Direct).await
            } else {
                // Output and errors are emitted by the shell dispatcher.
                rt.run_argv(argv.clone(), ExecOpts::default()).await.code
            };
            rt.set_last_exit_code(code);
            if code != 0
                && !rt.interactive()
                && rt
                    .settings()
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .bool("cmd:fail-exit")
            {
                rt.request_exit(code);
            }
            code
        }
        Node::Seq(nodes) => {
            let mut code = rt.last_exit_code();
            for child in nodes {
                if rt.exit_requested() {
                    return rt.exit_code();
                }
                if rt.cancel_token().is_cancelled() {
                    rt.set_last_exit_code(130);
                    return 130;
                }
                code = Box::pin(execute_node(rt, child)).await;
                rt.set_last_exit_code(code);
            }
            code
        }
        Node::And(left, right) => {
            let code = Box::pin(execute_node(rt, left)).await;
            if code == 0 && !rt.exit_requested() {
                Box::pin(execute_node(rt, right)).await
            } else {
                code
            }
        }
        Node::Or(left, right) => {
            let code = Box::pin(execute_node(rt, left)).await;
            if code != 0 && !rt.exit_requested() {
                Box::pin(execute_node(rt, right)).await
            } else {
                code
            }
        }
        Node::Group(script) => {
            let child = rt.child();
            let code = Box::pin(execute_node(&child, &Node::Seq(script.nodes.clone()))).await;
            // `exit` inside `( ... )` terminates only the sub-context.
            rt.set_last_exit_code(code);
            code
        }
        Node::Background(inner) => Box::pin(background(rt, inner)).await,
        Node::Redirect {
            inner,
            target,
            append,
        } => Box::pin(execute_redirect(rt, inner, target, *append)).await,
        Node::Pipe(parts) => Box::pin(execute_pipe(rt, parts)).await,
    }
}

/// Open `target` for `>` (truncate) or `>>` (append).
fn open_redirect(rt: &Runtime, target: &str, append: bool) -> Option<std::fs::File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true);
    if append {
        opts.append(true);
    } else {
        opts.truncate(true);
    }
    match opts.open(target) {
        Ok(file) => Some(file),
        Err(e) => {
            let _ = rt
                .stderr()
                .write_line(&format!("redirection: cannot open '{target}': {e}"));
            rt.set_last_exit_code(1);
            None
        }
    }
}

/// Open `target` (truncating for `>`, appending for `>>`) and run `inner` in a
/// child runtime whose stdout is that file. Stderr stays untouched.
async fn execute_redirect(rt: &Runtime, inner: &Node, target: &str, append: bool) -> i32 {
    let Some(file) = open_redirect(rt, target, append) else {
        return 1;
    };
    let handle = OutputHandle::from_writer(Box::new(file));
    let child = rt.with_stdout(handle);
    let code = Box::pin(execute_node(&child, inner)).await;
    // `cmd:fail-exit` inside the redirected child mirrors onto the parent.
    if child.exit_requested() && !rt.exit_requested() {
        rt.request_exit(child.exit_code());
    }
    rt.set_last_exit_code(code);
    code
}

/// Where the output of one pipeline stage goes.
#[derive(Clone)]
enum StageSink {
    /// Last stage: write to the current stdout (which may itself be redirected).
    Direct,
    /// Intermediate stage: capture into a bounded buffer for the next stage.
    Capture(PipeStdin),
}

/// Execute a pipeline left to right. Each stage's stdout becomes the next
/// stage's stdin; the exit code is that of the last stage (lftp semantics).
async fn execute_pipe(rt: &Runtime, parts: &[Node]) -> i32 {
    if parts.is_empty() {
        return 0;
    }
    if parts.len() == 1 {
        return Box::pin(execute_node(rt, &parts[0])).await;
    }
    let mut stdin: Option<PipeStdin> = None;
    let mut code = 0;
    let last = parts.len() - 1;
    for (idx, part) in parts.iter().enumerate() {
        if rt.cancel_token().is_cancelled() {
            rt.set_last_exit_code(130);
            return 130;
        }
        if rt.exit_requested() {
            return code;
        }
        let sink = if idx == last {
            StageSink::Direct
        } else {
            StageSink::Capture(PipeStdin::new())
        };
        let next_stdin = match &sink {
            StageSink::Capture(buf) => Some(buf.clone()),
            StageSink::Direct => None,
        };
        code = Box::pin(execute_stage(rt, part, stdin, &sink)).await;
        rt.set_last_exit_code(code);
        if idx == last
            && code != 0
            && !rt.interactive()
            && rt
                .settings()
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .bool("cmd:fail-exit")
        {
            rt.request_exit(code);
        }
        stdin = next_stdin;
    }
    code
}

async fn execute_stage(
    rt: &Runtime,
    part: &Node,
    stdin: Option<PipeStdin>,
    sink: &StageSink,
) -> i32 {
    // Unknown command names in a simple pipeline stage are local external
    // commands: run them via `/bin/sh -c` with the previous stage as stdin.
    // A `>` / `>>` on that stage redirects its file handle before spawning.
    let (simple, redirect) = match part {
        Node::Simple { argv, .. } => (Some(argv.as_slice()), None),
        Node::Redirect {
            inner,
            target,
            append,
        } => match inner.as_ref() {
            Node::Simple { argv, .. } => (Some(argv.as_slice()), Some((target.as_str(), *append))),
            _ => (None, None),
        },
        _ => (None, None),
    };
    if let Some(argv) = simple {
        if let Some(cmdline) = external_cmdline(rt, argv) {
            if let Some((target, append)) = redirect {
                let Some(file) = open_redirect(rt, target, append) else {
                    return 1;
                };
                let redirected = rt.with_stdout(OutputHandle::from_writer(Box::new(file)));
                return run_external_stage(&redirected, &cmdline, stdin, &StageSink::Direct).await;
            }
            return run_external_stage(rt, &cmdline, stdin, sink).await;
        }
    }
    let child = match sink {
        StageSink::Direct => rt.child(),
        StageSink::Capture(buf) => {
            rt.with_stdout(OutputHandle::from_writer(Box::new(PipeStdinWriter {
                pipe: buf.clone(),
            })))
        }
    };
    child.set_pipe_stdin(stdin);
    let code = Box::pin(execute_node(&child, part)).await;
    if child.exit_requested() && !rt.exit_requested() {
        rt.request_exit(child.exit_code());
    }
    code
}

/// Render an explicit `! <cmd>` / `local <cmd>` as a `/bin/sh -c` command line.
fn explicit_external_cmdline(argv: &[String]) -> Option<String> {
    let (first, rest) = argv.split_first()?;
    if first != "!" && first != "local" {
        return None;
    }
    if rest.is_empty() {
        return None;
    }
    Some(
        rest.iter()
            .map(|w| quote_word(w))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// If `argv` is not a moftp command, render it as a `/bin/sh -c` command line.
fn external_cmdline(rt: &Runtime, argv: &[String]) -> Option<String> {
    if let Some(line) = explicit_external_cmdline(argv) {
        return Some(line);
    }
    let (first, ..) = argv.split_first()?;
    if first.is_empty() || rt.registry().lookup(first).is_ok() {
        return None;
    }
    Some(
        argv.iter()
            .map(|w| quote_word(w))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Run an external local command with `stdin` piped in and `stdout` streamed
/// into `sink`; stderr is inherited (or forwarded to a buffered stderr handle).
async fn run_external_stage(
    rt: &Runtime,
    cmdline: &str,
    stdin: Option<PipeStdin>,
    sink: &StageSink,
) -> i32 {
    let mut cmd = TokioCommand::new("/bin/sh");
    cmd.arg("-c")
        .arg(cmdline)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let pipe_stderr = rt.stderr().is_buffered();
    if pipe_stderr {
        cmd.stderr(Stdio::piped());
    } else {
        cmd.stderr(Stdio::inherit());
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            let _ = rt
                .stderr()
                .write_line(&format!("pipe: cannot spawn local command: {e}"));
            return 1;
        }
    };
    let mut child_stdin = child.stdin.take();
    let mut child_stdout = child.stdout.take();
    let mut child_stderr = child.stderr.take();
    let sink = sink.clone();
    let rt_out = rt.stdout();
    let rt_err = rt.stderr();
    let cancel = rt.cancel_token();

    let feed = async move {
        if let Some(mut si) = child_stdin.take() {
            if let Some(input) = stdin {
                input.feed_to(&mut si).await?;
            }
            drop(si);
        }
        Ok::<_, io::Error>(())
    };
    let drain_out = async move {
        if let Some(mut out) = child_stdout.take() {
            let mut chunk = [0u8; 8192];
            loop {
                let n = out.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                match &sink {
                    StageSink::Direct => rt_out.write_bytes(&chunk[..n])?,
                    StageSink::Capture(pipe) => pipe.write_bytes(&chunk[..n])?,
                }
            }
        }
        Ok::<_, io::Error>(())
    };
    let drain_err = async move {
        if let Some(mut err) = child_stderr.take() {
            let mut buf = [0u8; 8192];
            loop {
                let n = err.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                rt_err.write_bytes(&buf[..n])?;
            }
        }
        Ok::<_, io::Error>(())
    };
    let io_result = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            return 130;
        }
        res = async { tokio::try_join!(feed, drain_out, drain_err) } => res,
    };
    if let Err(e) = io_result {
        let _ = rt.stderr().write_line(&format!("pipe: {e}"));
    }
    match child.wait().await {
        Ok(status) => status.code().unwrap_or(1),
        Err(_) => 1,
    }
}

/// Submit `inner` to the shared [`JobManager`], re-running its source text
/// through the interpreter in a captured child context and propagating
/// cancellation (SPEC §6.1/§6.2).
async fn background(rt: &Runtime, inner: &Node) -> i32 {
    let label = inner.to_source();
    let text = label.clone();
    let child = captured_runtime(rt).await;
    let exec = captured_exec(child, text);
    let id = rt.jobs().spawn_background(label, exec);
    rt.set_last_job_id(id);
    rt.set_last_exit_code(0);
    0
}

/// Convenience wrapper for callers holding an AST [`Script`].
pub async fn execute_parsed(rt: &Runtime, script: &Script) -> i32 {
    Box::pin(execute_node(rt, &Node::Seq(script.nodes.clone()))).await
}
