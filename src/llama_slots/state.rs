//! Global slot state: phases, progress, ready/active tracking, event log,
//! and naming/key helpers. Split from `llama_slots.rs` (v5.19.0).

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::db::Database;
use crate::util::lock_unpoison;

use super::golden::golden_stale_for;
use super::http::now_secs_f64;

/// Setting key toggling the whole feature (Settings UI checkbox).
pub const SETTING_KEY: &str = "llama_slot_caching";

/// Setting key: bake/restore the static system prompt into a "golden" saved
/// slot so the first turn of every conversation starts pre-warmed (Tier 1).
pub const SETTING_KEY_GOLDEN: &str = "llama_golden_prefill";

/// Setting key: MiB reserved for the server's `-cram` host-RAM prompt cache.
/// Consumed by the win engine launcher (agy-local-win owns the llama-server
/// process); surfaced here so both repos share one contract.
pub const SETTING_KEY_CRAM_MIB: &str = "llama_cram_mib";

/// Setting key: block chat submission until the golden prefill is baked or
/// restored (default ON). With it OFF the first message pays the full static
/// prefix prefill again; with it ON the UI shows a progress banner while the
/// bake/restore runs once per boot (or after a stale-hash re-bake).
pub const SETTING_KEY_BLOCKING: &str = "llama_golden_blocking";

/// Setting key holding the SHA-256 of the static prefix the current golden
/// slot file was baked from (hex). Any mismatch between this hash and the
/// current prefix (persona edit, mandatory-notes toggle, first run) marks the
/// bake stale; the blocking path then re-bakes before the first message.
const SETTING_KEY_GOLDEN_HASH: &str = "llama_golden_prefix_hash";

/// Setting key holding the golden bake/restore bookkeeping blob
/// (`{phase, pct, detail, ts, hash, error}`) surfaced by the status endpoint
/// so the UI can render a live progress bar during the blocking bake.
const SETTING_KEY_GOLDEN_PROGRESS: &str = "llama_golden_progress";

/// Lifecycle phase of a golden bake/restore, surfaced to the UI.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GoldenPhase {
    /// Nothing running; the slot is warm or the feature is off.
    Idle,
    /// Waiting for the engine to come online before probing slots.
    WaitingEngine,
    /// Restoring the baked golden file into slot 0.
    Restoring,
    /// Baking the golden slot from scratch (first run or stale hash).
    Baking,
    /// The last attempt failed; the error text is in the progress blob.
    Failed,
}

impl GoldenPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            GoldenPhase::Idle => "idle",
            GoldenPhase::WaitingEngine => "waiting_engine",
            GoldenPhase::Restoring => "restoring",
            GoldenPhase::Baking => "baking",
            GoldenPhase::Failed => "failed",
        }
    }
}

/// Directory (inside the data dir) holding saved-slot state files. The
/// managed llama-server must be launched with `--slot-save-path <this dir>`.
pub const SLOT_CACHE_SUBDIR: &str = "slot_cache";

/// Server-side filename of the baked golden system-prompt slot (Tier 1).
pub const GOLDEN_SLOT_FILENAME: &str = "agy_golden_system.bin";

/// Server-side filename prefix for per-conversation snapshots (Tier 2).
pub const CONV_SLOT_PREFIX: &str = "agy_conv_";

/// Setting key: number of days to retain per-conversation KV cache snapshots
/// before purging them (default 14 days = 2 weeks). Golden prefill snapshots
/// are never purged by this TTL.
pub const SETTING_KEY_KV_RETENTION_DAYS: &str = "llama_kv_retention_days";

/// Default KV snapshot retention window (2 weeks).
pub const DEFAULT_KV_RETENTION_DAYS: u64 = 14;

/// How many days to keep conversation KV snapshots before purging.
pub fn kv_retention_days(db: &Database) -> u64 {
    db.get_setting(SETTING_KEY_KV_RETENTION_DAYS)
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_KV_RETENTION_DAYS)
        .clamp(1, 365)
}

/// Postgres `llama_kv_snapshots.key` for a conversation snapshot.
pub fn conv_kv_key(cid: &str) -> String {
    format!("conv:{cid}")
}

/// Postgres `llama_kv_snapshots.key` for a golden prefill snapshot.
pub fn golden_kv_key(level: &str) -> String {
    format!("golden:{}", normalize_golden_level(level))
}

/// Max saved-slot files kept per conversation (kept for legacy helper compat).
#[allow(dead_code)]
pub(super) const CONV_SLOT_MAX_FILES: usize = 4;

/// How many conversation snapshots one idle sweep may write.
pub(super) const IDLE_SWEEP_BATCH: usize = 3;

/// Minimum transcript bytes before a conversation snapshot is worth saving.
pub(super) const MIN_SNAPSHOT_BYTES: usize = 400;

/// Skip conversations snapshotted more recently than this (seconds).
pub(super) const SNAPSHOT_COOLDOWN_SECS: f64 = 600.0;

/// In-flight guard for the turn-start golden restore (one at a time).
pub(super) static GOLDEN_RESTORE_BUSY: AtomicBool = AtomicBool::new(false);

/// Live golden bake/restore phase (atomic so status polls never block).
pub(super) static GOLDEN_PHASE: AtomicU8 = AtomicU8::new(0);

pub(super) fn phase_to_u8(p: GoldenPhase) -> u8 {
    match p {
        GoldenPhase::Idle => 0,
        GoldenPhase::WaitingEngine => 1,
        GoldenPhase::Restoring => 2,
        GoldenPhase::Baking => 3,
        GoldenPhase::Failed => 4,
    }
}

pub(super) fn u8_to_phase(n: u8) -> GoldenPhase {
    match n {
        1 => GoldenPhase::WaitingEngine,
        2 => GoldenPhase::Restoring,
        3 => GoldenPhase::Baking,
        4 => GoldenPhase::Failed,
        _ => GoldenPhase::Idle,
    }
}

pub(super) fn set_phase(p: GoldenPhase) {
    GOLDEN_PHASE.store(phase_to_u8(p), Ordering::SeqCst);
}

/// Current live golden bake/restore phase (cheap; safe to poll).
pub fn golden_phase() -> GoldenPhase {
    u8_to_phase(GOLDEN_PHASE.load(Ordering::SeqCst))
}

/// True when a blocking golden bake/restore is currently in flight.
pub fn golden_work_in_flight() -> bool {
    matches!(
        golden_phase(),
        GoldenPhase::WaitingEngine | GoldenPhase::Restoring | GoldenPhase::Baking
    )
}

pub(super) fn write_progress(
    db: &Database,
    phase: GoldenPhase,
    pct: u8,
    detail: &str,
    error: &str,
) {
    let _ = db.set_setting(
        SETTING_KEY_GOLDEN_PROGRESS,
        &json!({
            "phase": phase.as_str(),
            "pct": pct,
            "detail": detail,
            "error": error,
            "ts": now_secs_f64(),
        }),
    );
}

/// Last persisted golden progress blob (for the status endpoint / UI).
pub fn golden_progress(db: &Database) -> Value {
    db.get_setting(SETTING_KEY_GOLDEN_PROGRESS)
        .unwrap_or(json!({
            "phase": "idle",
            "pct": 0,
            "detail": "",
            "error": "",
        }))
}

pub(super) fn clear_progress(db: &Database) {
    let _ = db.delete_setting(SETTING_KEY_GOLDEN_PROGRESS);
}

/// Serialized guard for the idle sweep loop (one sweep at a time).
pub(super) static IDLE_SWEEP_BUSY: AtomicBool = AtomicBool::new(false);

/// RAII guard for atomic in-flight flags so async cancellation or panics
/// always release the flag (and optionally reset an active `GOLDEN_PHASE`).
pub(super) struct BusyGuard {
    flag: &'static AtomicBool,
    reset_phase_on_drop: bool,
}

impl BusyGuard {
    pub(super) fn acquire(flag: &'static AtomicBool, reset_phase_on_drop: bool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self {
                flag,
                reset_phase_on_drop,
            })
    }

    pub(super) fn disarm_phase_reset(&mut self) {
        self.reset_phase_on_drop = false;
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        if self.reset_phase_on_drop && golden_work_in_flight() {
            set_phase(GoldenPhase::Idle);
        }
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// Per-process marker: `(root_url, prefix_hash, level, n_saved)` for which the golden
/// slot has been baked or restored this run.
pub(super) static GOLDEN_READY_STATE: Mutex<Option<(String, String, String, u64)>> =
    Mutex::new(None);

/// Monotonic llama-server `id_task` observed right after baking/restoring the
/// golden slot, so idle `n_prompt_tokens: 0` on the same `id_task` is not
/// misread as "slot 0 lost golden prefix".
pub(super) static GOLDEN_READY_TASK_ID: Mutex<Option<(String, String, u64)>> = Mutex::new(None);

/// Bounded chronological ring buffer of recent slot/KV lifecycle events for
/// root-cause logging whenever a KV cache miss or regeneration occurs.
pub(super) const SLOT_EVENT_LOG_CAP: usize = 64;
pub(super) static SLOT_EVENT_LOG: Mutex<std::collections::VecDeque<String>> =
    Mutex::new(std::collections::VecDeque::new());

pub fn record_slot_event(caller: &str, detail: impl AsRef<str>) {
    let ts = chrono::Utc::now().format("%H:%M:%S%.3f");
    let line = format!("{ts} [{caller}] {}", detail.as_ref());
    let mut g = lock_unpoison(&SLOT_EVENT_LOG);
    if g.len() >= SLOT_EVENT_LOG_CAP {
        g.pop_front();
    }
    g.push_back(line);
}

pub fn recent_slot_events(limit: usize) -> Vec<String> {
    let g = lock_unpoison(&SLOT_EVENT_LOG);
    let n = limit.min(g.len());
    g.iter().skip(g.len() - n).cloned().collect()
}

/// Process-wide async mutex serializing real slot 0/N save/restore/erase calls
/// so concurrent requests (e.g. turn-end save vs UI ensure/restore) never race
/// and corrupt a saved `.bin` snapshot file.
pub(super) static SLOT_OP_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Per-process marker: `(root_url, conversation_id, n_tokens)` currently warm
/// in slot 0. Prevents overwriting an already-hot conversation with the golden
/// prefix and avoids redundant `action=restore` calls on consecutive turns.
pub(super) static ACTIVE_SLOT_CONV: Mutex<Option<(String, String, u64)>> = Mutex::new(None);

/// Monotonic llama-server `id_task` observed right after saving or restoring
/// `ACTIVE_SLOT_CONV` into slot 0. Some llama.cpp builds (e.g. b13517+) report
/// `n_prompt_tokens: 0` when a slot is idle even while its KV cache stays warm;
/// matching a non-zero `id_task` lets us detect that slot 0 was untouched.
pub(super) static ACTIVE_SLOT_TASK_ID: Mutex<Option<(String, String, u64)>> = Mutex::new(None);

pub fn active_slot_conversation() -> Option<(String, String, u64)> {
    lock_unpoison(&ACTIVE_SLOT_CONV).clone()
}

pub(super) fn set_active_slot_conversation(root: &str, cid: &str, n_tokens: u64) {
    *lock_unpoison(&ACTIVE_SLOT_CONV) = Some((root.to_string(), cid.to_string(), n_tokens));
    *lock_unpoison(&ACTIVE_SLOT_TASK_ID) = None;
    record_slot_event(
        "set_active_slot_conv",
        format!("cid={cid} n_tokens={n_tokens}"),
    );
}

pub(super) fn set_active_slot_task_id(root: &str, cid: &str, task_id: u64) {
    if task_id > 0 {
        *lock_unpoison(&ACTIVE_SLOT_TASK_ID) = Some((root.to_string(), cid.to_string(), task_id));
        record_slot_event(
            "set_active_slot_task_id",
            format!("cid={cid} id_task={task_id}"),
        );
    }
}

pub(super) fn active_slot_task_id_for(root: &str, cid: &str) -> Option<u64> {
    lock_unpoison(&ACTIVE_SLOT_TASK_ID)
        .as_ref()
        .and_then(|(r, c, t)| (r == root && c == cid && *t > 0).then_some(*t))
}

pub(super) fn set_golden_task_id(root: &str, prefix_hash: &str, task_id: u64) {
    if task_id > 0 {
        *lock_unpoison(&GOLDEN_READY_TASK_ID) =
            Some((root.to_string(), prefix_hash.to_string(), task_id));
    }
}

pub(super) fn golden_task_id_for(root: &str, prefix_hash: &str) -> Option<u64> {
    lock_unpoison(&GOLDEN_READY_TASK_ID)
        .as_ref()
        .and_then(|(r, h, t)| (r == root && h == prefix_hash && *t > 0).then_some(*t))
}

pub fn clear_active_slot_conversation() {
    let prev = lock_unpoison(&ACTIVE_SLOT_CONV).take();
    *lock_unpoison(&ACTIVE_SLOT_TASK_ID) = None;
    if let Some((_, cid, n)) = prev {
        record_slot_event(
            "clear_active_slot_conv",
            format!("prev_cid={cid} prev_n={n}"),
        );
    }
}

/// Clear the in-process golden readiness marker with an explicit caller label
/// for diagnostics.
pub fn reset_golden_ready_with_reason(caller: &str) {
    let had_golden = lock_unpoison(&GOLDEN_READY_STATE).take().is_some();
    *lock_unpoison(&GOLDEN_READY_TASK_ID) = None;
    clear_active_slot_conversation();
    GOLDEN_FORCE_RESTORE.store(false, Ordering::SeqCst);
    GOLDEN_FORCE_REBAKE.store(false, Ordering::SeqCst);
    GOLDEN_CONSECUTIVE_MISSES.store(0, Ordering::SeqCst);
    record_slot_event(
        "reset_golden_ready",
        format!("caller={caller} had_golden={had_golden}"),
    );
    tracing::info!(caller, had_golden, "kv_diag: reset_golden_ready");
}

/// Set after a matching golden turn gets `cache_n == 0` once: next turn forces
/// a fast `action=restore` of the saved golden slot even if slot 0 looks
/// non-empty (e.g. another client's long prompt or evicted `-cram` entry).
pub(super) static GOLDEN_FORCE_RESTORE: AtomicBool = AtomicBool::new(false);

/// Set after a matching golden turn misses even after a restore: next turn
/// forces a full re-bake so a stale/corrupted saved slot self-heals.
pub(super) static GOLDEN_FORCE_REBAKE: AtomicBool = AtomicBool::new(false);

/// Consecutive cache misses observed on matching golden turns since last hit.
pub(super) static GOLDEN_CONSECUTIVE_MISSES: AtomicU8 = AtomicU8::new(0);

/// Tolerance when checking whether slot 0 still holds at least the golden
/// prefix token count (`n_prompt_tokens + TOL >= expected_n_saved`).
pub(super) const SLOT_WARM_TOLERANCE_TOKENS: u64 = 64;

/// True when any golden slot has been baked/restored in this process.
pub fn golden_ready_this_run() -> bool {
    lock_unpoison(&GOLDEN_READY_STATE).is_some()
}

/// Clear the in-process golden readiness marker (e.g. after provider change,
/// model load/unload, or server restart).
pub fn reset_golden_ready() {
    reset_golden_ready_with_reason("unknown");
}

pub(super) fn set_golden_ready(root: &str, prefix_hash: &str, level: &str, n_saved: u64) {
    let norm = normalize_golden_level(level);
    clear_active_slot_conversation();
    *lock_unpoison(&GOLDEN_READY_STATE) = Some((
        root.to_string(),
        prefix_hash.to_string(),
        norm.clone(),
        n_saved,
    ));
    *lock_unpoison(&GOLDEN_READY_TASK_ID) = None;
    record_slot_event(
        "set_golden_ready",
        format!(
            "hash={} level={norm} n_saved={n_saved}",
            &prefix_hash[..prefix_hash.len().min(12)]
        ),
    );
}

pub(super) fn golden_ready_n_saved(root: &str, prefix_hash: &str, level: &str) -> Option<u64> {
    let norm = normalize_golden_level(level);
    lock_unpoison(&GOLDEN_READY_STATE)
        .as_ref()
        .and_then(|(r, h, l, n)| (r == root && h == prefix_hash && l == &norm).then_some(*n))
}

pub(super) fn golden_ready_for(db: &Database, root: &str, prefix_hash: &str) -> bool {
    golden_ready_for_level(db, root, prefix_hash, "medium")
}

pub(super) fn golden_ready_for_level(
    db: &Database,
    root: &str,
    prefix_hash: &str,
    level: &str,
) -> bool {
    let norm = normalize_golden_level(level);
    let matches = lock_unpoison(&GOLDEN_READY_STATE)
        .as_ref()
        .is_some_and(|(r, h, l, _)| r == root && h == prefix_hash && l == &norm);
    matches && !golden_stale_for(db, &norm)
}

/// Normalize a conversation's reasoning level to a safe golden-slot key.
/// Empty/unknown values map to `"medium"` (the default golden slot).
pub fn normalize_golden_level(level: &str) -> String {
    match level.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => "none".to_string(),
        "minimal" => "minimal".to_string(),
        "low" => "low".to_string(),
        "high" => "high".to_string(),
        "xhigh" => "xhigh".to_string(),
        "max" => "max".to_string(),
        _ => "medium".to_string(),
    }
}

/// Saved-slot filename for a given reasoning level. `"medium"` keeps the
/// canonical `agy_golden_system.bin` name for backward compatibility.
pub fn golden_slot_filename_for(level: &str) -> String {
    let l = normalize_golden_level(level);
    if l == "medium" {
        GOLDEN_SLOT_FILENAME.to_string()
    } else {
        format!("agy_golden_system_{l}.bin")
    }
}

pub(super) fn golden_hash_setting_key_for(level: &str) -> String {
    let l = normalize_golden_level(level);
    if l == "medium" {
        SETTING_KEY_GOLDEN_HASH.to_string()
    } else {
        format!("{SETTING_KEY_GOLDEN_HASH}:{l}")
    }
}

pub(super) fn golden_last_saved_key_for(level: &str) -> String {
    let l = normalize_golden_level(level);
    if l == "medium" {
        "llama_golden_last_saved".to_string()
    } else {
        format!("llama_golden_last_saved:{l}")
    }
}

/// Record the observed KV cache result of a first-step turn whose system
/// prompt matched the golden prompt byte-for-byte. Self-heals when slot 0 was
/// replaced by an unrelated prompt (miss #1 -> force restore on next turn) or
/// when the saved golden file itself stopped matching the server (miss #2 ->
/// force full re-bake on next turn).
pub fn record_golden_turn_cache_result(prompt_tokens: i64, cache_n: i64) {
    if cache_n > 0 {
        GOLDEN_CONSECUTIVE_MISSES.store(0, Ordering::SeqCst);
        GOLDEN_FORCE_RESTORE.store(false, Ordering::SeqCst);
        return;
    }
    if prompt_tokens < 1024 || !golden_ready_this_run() {
        return;
    }
    let misses = GOLDEN_CONSECUTIVE_MISSES
        .fetch_add(1, Ordering::SeqCst)
        .saturating_add(1);
    if misses == 1 {
        GOLDEN_FORCE_RESTORE.store(true, Ordering::SeqCst);
        record_slot_event(
            "golden_cache_miss",
            format!("miss=1 prompt_tokens={prompt_tokens} cache_n={cache_n} -> force_restore"),
        );
        tracing::warn!(
            prompt_tokens,
            cache_n,
            "golden prefill cache miss on default turn; scheduling slot 0 restore for next turn"
        );
    } else {
        GOLDEN_FORCE_RESTORE.store(false, Ordering::SeqCst);
        GOLDEN_FORCE_REBAKE.store(true, Ordering::SeqCst);
        *lock_unpoison(&GOLDEN_READY_STATE) = None;
        *lock_unpoison(&GOLDEN_READY_TASK_ID) = None;
        record_slot_event(
            "golden_cache_miss",
            format!(
                "miss={misses} prompt_tokens={prompt_tokens} cache_n={cache_n} -> force_rebake"
            ),
        );
        tracing::warn!(
            prompt_tokens,
            cache_n,
            misses,
            "golden prefill missed consecutively; scheduling full re-bake for next turn"
        );
    }
}

/// Test/diagnostic accessor: true when the next golden check will force a
/// restore or re-bake due to observed cache misses.
pub fn golden_recovery_pending() -> (bool, bool, u8) {
    (
        GOLDEN_FORCE_RESTORE.load(Ordering::SeqCst),
        GOLDEN_FORCE_REBAKE.load(Ordering::SeqCst),
        GOLDEN_CONSECUTIVE_MISSES.load(Ordering::SeqCst),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_ready_state_tracks_reasoning_level() {
        reset_golden_ready_with_reason("unit_test");
        set_golden_ready("http://127.0.0.1:8080", "abc123", "medium", 512);
        assert_eq!(
            golden_ready_n_saved("http://127.0.0.1:8080", "abc123", "medium"),
            Some(512)
        );
        assert_eq!(
            golden_ready_n_saved("http://127.0.0.1:8080", "abc123", "high"),
            None,
            "medium golden slot must not report ready for high reasoning level"
        );
        reset_golden_ready_with_reason("unit_test_cleanup");
    }
}
