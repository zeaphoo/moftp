//! Control-flow executor for the moftp script language (WBS T8.3).
//!
//! `&&` / `||` short-circuit on exit codes, `&` submits a re-interpreted script
//! to [`JobManager`] with cancellation propagation, and `( ... )` runs in a
//! child runtime context.

use crate::commands::jobs::{captured_exec, captured_runtime};
use crate::commands::{ExecOpts, Runtime};
use crate::lang::ast::{Node, Script};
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
            let result = rt.run_argv(argv.clone(), ExecOpts::default()).await;
            // Output and errors are emitted by the shell dispatcher.
            rt.set_last_exit_code(result.code);
            if result.code != 0
                && !rt.interactive()
                && rt
                    .settings()
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .bool("cmd:fail-exit")
            {
                rt.request_exit(result.code);
            }
            result.code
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
        Node::Pipe(_) => {
            let msg = "pipes and redirections are not supported yet (P2)";
            let _ = rt.stderr().write_line(msg);
            rt.set_last_exit_code(2);
            2
        }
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
