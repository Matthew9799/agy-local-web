//! Turn execution: `execute_single_turn` (the multi-step LLM loop) and
//! `process_step_tool_calls`. Split from `runner_exec.rs` (v5.20.0); queue/cancel
//! state lives in `runner_state.rs`. v5.21.0: `turn.rs` is now a thin driver
//! over `setup`, `request`, `step`, `diagnostics`, and `finalize` submodules.

mod diagnostics;
mod finalize;
mod request;
mod setup;
mod step;
mod tools;
mod turn;
