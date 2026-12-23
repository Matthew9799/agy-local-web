//! Golden prefill: bake, ensure, and blocking restore of the static system
//! prompt slot. Split from `llama_slots.rs` (v5.19.0), then split 1:1 into
//! `hash`, `bake`, `prefill`, and `blocking` (v5.22.0).

pub mod bake;
pub mod blocking;
pub mod hash;
pub mod prefill;

pub(super) use hash::fetch_model_identity;
pub(super) use hash::slot_0_needs_restore_for_conv;
pub(super) use hash::slot_0_status;
pub(super) use hash::slot_0_status_detail;

pub use bake::bake_golden_slot;
pub use bake::bake_golden_slot_for;
pub use blocking::ensure_golden_prefill_blocking;
pub use blocking::ensure_golden_prefill_blocking_for;
pub use hash::golden_blocking_enabled;
pub use hash::golden_local_file_present;
pub use hash::golden_prefix_hash;
pub use hash::golden_prefix_hash_for;
pub use hash::golden_stale;
pub use hash::golden_stale_for;
pub(super) use hash::stored_golden_hash;
pub use prefill::ensure_golden_prefill;
pub use prefill::ensure_golden_prefill_for;
