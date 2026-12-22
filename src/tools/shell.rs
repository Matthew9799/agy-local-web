//! Shell execution tools: host-command guards, persistent terminals, background tasks.
pub use self::scope::{TurnShellScope, ShellPool, PersistentTerm};
pub use self::exec::{sh_quote, wrap_host_command, BgCmdState};
pub mod scope;
pub mod exec;
pub mod guards;
