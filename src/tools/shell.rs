//! Shell execution tools: host-command guards, persistent terminals, background tasks.
pub use self::exec::{sh_quote, wrap_host_command, BgCmdState};
pub use self::scope::{PersistentTerm, ShellPool, TurnShellScope};
pub mod exec;
pub mod guards;
pub mod scope;
