//! Shell execution: persistent terminals, background tasks, and command execution.
//! Split 1:1 into `common` (quoting/state/pipe readers), `pool` (ShellPool
//! lifecycle), `background` (detached commands), and `persistent` (terminals)
//! (v5.22.0).

pub mod background;
pub mod common;
pub mod persistent;
pub mod pool;

pub use common::{sh_quote, wrap_host_command, BgCmdState};
