//! moftp CLI: script language, command registry, config and built-ins (WBS T8–T10).

pub mod cli;
pub mod commands;
pub mod complete;
pub mod config;
pub mod encoding;
pub mod lang;
pub mod progress;
pub mod shell;

pub use cli::{format_connection_url, Cli};
pub use commands::{
    AliasMap, Command, CommandCtx, CommandRegistry, CommandResult, Exec, ExecOpts, Executor,
    Output, OutputHandle, Runtime, StartupOverrides,
};
pub use complete::MoftpCompleter;
pub use shell::{current_prompt, expand_prompt, PromptInfo, ReplOutcome, Shell};
