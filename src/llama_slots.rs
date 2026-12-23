//! llama.cpp server slot persistence & prompt-cache helpers (v5.9.0).
//!
//! How llama-server slot behaviour works (verified against upstream sources:
//! tools/server/README.md, discussions #8947/#13606/#15530, common/arg.cpp):
//! - The server keeps N KV slots (`-np`); each request is assigned to the
//!   slot with the best prompt-prefix match (`--slot-prompt-similarity`,
//!   default 0.10) and `cache_prompt` (default true) reuses the common prefix
//!   instead of re-evaluating it. `--cache-reuse N` additionally allows
//!   reusing >=N tokens from a cache entry via KV shifting when prefixes
//!   differ slightly. A cache hit only happens when the prefix is
//!   byte-identical (same text, whitespace, punctuation, role).
//! - `POST /slots/{id}?action=save {"filename": ...}` writes that slot's full
//!   KV state to `<slot-save-path>/<filename>` (requires the server to run
//!   with `--slot-save-path`); `action=restore` loads it back in ~seconds
//!   instead of re-prefilling; `action=erase` clears the slot.
//! - `-cram N` (aka `--cache-ram`, upstream PR #16391, merged 2025-10-09)
//!   keeps evicted slot KV in host RAM up to N MiB so switching between
//!   active chats hot-swaps state back in milliseconds instead of
//!   re-prefilling. Newer builds add `-cdisk/--cache-disk` tiering on top.
//!
//! This module drives the "golden prefill" loop for the llama.cpp endpoint:
//! bake the static system prompt into a saved-slot file once (Tier 1 —
//! instant startup on every future boot via restore) and snapshot each
//! conversation's hot KV state to its own slot file when it goes idle
//! (Tier 2 — conversation caches that survive eviction/restart).
//!
//! All operations are best-effort and strictly gated: they only run when the
//! configured endpoint is a llama.cpp server, the feature setting is enabled,
//! and (for save/restore) the server actually runs with `--slot-save-path`.

use serde_json::{json, Value};

use crate::config::load_config_cached;
use crate::db::Database;
use crate::providers::get_provider_upstream;

mod conversations;
mod golden;
mod http;
mod state;

pub use conversations::{
    clear_conversation_slots, ensure_conversation_slot_restored, purge_expired_kv_snapshots,
    save_conversation_slot, save_conversation_slot_for, sweep_idle_conversation_slots,
};
use golden::stored_golden_hash;
pub use golden::{
    bake_golden_slot, bake_golden_slot_for, ensure_golden_prefill, ensure_golden_prefill_blocking,
    ensure_golden_prefill_blocking_for, ensure_golden_prefill_for, golden_blocking_enabled,
    golden_local_file_present, golden_prefix_hash, golden_prefix_hash_for, golden_stale,
    golden_stale_for,
};
pub use http::{
    data_dir, record_slot_0_turn_completed, slot_cache_dir, slot_caching_enabled,
    snapshot_slot_0_diag,
};
use http::{golden_enabled, probe_slot_support, root_url, upstream_auth, SlotProbe};
use state::golden_ready_for;
pub use state::{
    active_slot_conversation, clear_active_slot_conversation, conv_kv_key, golden_kv_key,
    golden_phase, golden_progress, golden_ready_this_run, golden_recovery_pending,
    golden_slot_filename_for, kv_retention_days, normalize_golden_level, recent_slot_events,
    record_golden_turn_cache_result, record_slot_event, reset_golden_ready,
    reset_golden_ready_with_reason, GoldenPhase, CONV_SLOT_PREFIX, GOLDEN_SLOT_FILENAME,
    SETTING_KEY, SETTING_KEY_BLOCKING, SETTING_KEY_CRAM_MIB, SETTING_KEY_GOLDEN,
    SETTING_KEY_KV_RETENTION_DAYS,
};
pub async fn slot_cache_status(db: &Database, client: &reqwest::Client) -> Value {
    slot_cache_status_with_probe(db, client, true).await
}

/// Variant of [`slot_cache_status`] that skips live `GET /slots` probing when
/// `probe_live` is false. Background status polls pass `false` because
/// `GET /slots` is not sleep-idle-exempt in llama-server and resets
/// `--sleep-idle-seconds`.
pub async fn slot_cache_status_with_probe(
    db: &Database,
    client: &reqwest::Client,
    probe_live: bool,
) -> Value {
    let cfg = load_config_cached(db);
    let dir = slot_cache_dir(db);
    let enabled = slot_caching_enabled(db, &cfg);
    let up = get_provider_upstream(&cfg);
    let root = root_url(up["base_url"].as_str().unwrap_or(""));
    let mut server_slots: Option<usize> = None;
    let mut server_save_path = false;
    let mut probe_error: Option<String> = None;
    if probe_live && enabled && !root.is_empty() {
        let (api_key, extra_headers) = upstream_auth(&up);
        match probe_slot_support(client, &root, &api_key, &extra_headers).await {
            SlotProbe::Ready(n, sp) => {
                server_slots = Some(n);
                server_save_path = sp;
            }
            SlotProbe::Sleeping => {
                probe_error = Some("server is sleeping".to_string());
            }
            SlotProbe::NoRoute | SlotProbe::Unreachable => {
                probe_error = Some("unreachable or /slots unavailable".to_string());
            }
        }
    }
    let dir_for_fs = dir.clone();
    let stored_hash = stored_golden_hash(db);
    let (golden_file_present, golden_local_present, conv_files) =
        tokio::task::spawn_blocking(move || {
            let gf = dir_for_fs.join(GOLDEN_SLOT_FILENAME).is_file() || !stored_hash.is_empty();
            let gl = dir_for_fs.join(GOLDEN_SLOT_FILENAME).is_file();
            let cf = std::fs::read_dir(&dir_for_fs)
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| {
                            e.file_name()
                                .to_string_lossy()
                                .starts_with(CONV_SLOT_PREFIX)
                        })
                        .count()
                })
                .unwrap_or(0);
            (gf, gl, cf)
        })
        .await
        .unwrap_or((false, false, 0));
    let prefix_hash = golden_prefix_hash(db);
    let last_saved = db
        .get_setting("llama_golden_last_saved")
        .unwrap_or(json!({}));
    let kv_stats = db.kv_snapshot_stats();
    let golden_snaps = db.kv_snapshot_list_golden();
    let active_conv = active_slot_conversation()
        .map(|(_, cid, n_tokens)| json!({"conversation_id": cid, "n_tokens": n_tokens}));
    json!({
        "enabled": enabled,
        "golden_enabled": golden_enabled(db),
        "golden_blocking": golden_blocking_enabled(db),
        "cram_mib": db.get_setting(SETTING_KEY_CRAM_MIB).and_then(|v| v.as_i64()).unwrap_or(4096),
        "kv_retention_days": kv_retention_days(db),
        "kv_snapshots": kv_stats,
        "golden_snapshots": golden_snaps,
        "active_slot_conversation": active_conv,
        "slot_cache_dir": dir.to_string_lossy(),
        "golden_file_present": golden_file_present,
        "golden_local_file_present": golden_local_present,
        "golden_ready_this_run": golden_ready_for(db, &root, &prefix_hash),
        "golden_stale": golden_stale(db),
        "golden_prefix_hash": prefix_hash,
        "golden_baked_hash": last_saved["hash"].as_str().unwrap_or(""),
        "golden_last_saved": last_saved,
        "golden_phase": golden_phase().as_str(),
        "golden_progress": golden_progress(db),
        "conv_snapshots": conv_files,
        "server_slots": server_slots,
        "server_slot_save_path": server_save_path,
        "probe_error": probe_error,
    })
}
