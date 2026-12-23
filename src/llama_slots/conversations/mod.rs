//! Per-conversation slot snapshots: save/restore/clear, purge, and idle
//! sweeps. Split 1:1 into `save`, `restore`, and `sweep` (v5.23.0).

pub mod restore;
pub mod save;
pub mod sweep;

pub use restore::{clear_conversation_slots, ensure_conversation_slot_restored};
pub use save::{save_conversation_slot, save_conversation_slot_for};
pub use sweep::{purge_expired_kv_snapshots, sweep_idle_conversation_slots};
