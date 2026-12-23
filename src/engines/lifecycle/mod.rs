//! Model load/unload and live-context telemetry. Split from `engines.rs`
//! (v5.19.0), then split 1:1 into `load`, `unload`, and `context` (v5.22.0).

pub mod context;
pub mod load;
pub mod unload;

pub use context::get_engine_live_context;
pub use load::load_engine_model;
pub use unload::unload_engine_model;
