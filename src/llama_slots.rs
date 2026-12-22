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

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::config::load_config_cached;
use crate::db::Database;
use crate::providers::get_provider_upstream;
use crate::util::{json_string_map, lock_unpoison};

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
const CONV_SLOT_MAX_FILES: usize = 4;

/// How many conversation snapshots one idle sweep may write.
const IDLE_SWEEP_BATCH: usize = 3;

/// Minimum transcript bytes before a conversation snapshot is worth saving.
const MIN_SNAPSHOT_BYTES: usize = 400;

/// Skip conversations snapshotted more recently than this (seconds).
const SNAPSHOT_COOLDOWN_SECS: f64 = 600.0;

/// In-flight guard for the turn-start golden restore (one at a time).
static GOLDEN_RESTORE_BUSY: AtomicBool = AtomicBool::new(false);

/// Live golden bake/restore phase (atomic so status polls never block).
static GOLDEN_PHASE: AtomicU8 = AtomicU8::new(0);

fn phase_to_u8(p: GoldenPhase) -> u8 {
    match p {
        GoldenPhase::Idle => 0,
        GoldenPhase::WaitingEngine => 1,
        GoldenPhase::Restoring => 2,
        GoldenPhase::Baking => 3,
        GoldenPhase::Failed => 4,
    }
}

fn u8_to_phase(n: u8) -> GoldenPhase {
    match n {
        1 => GoldenPhase::WaitingEngine,
        2 => GoldenPhase::Restoring,
        3 => GoldenPhase::Baking,
        4 => GoldenPhase::Failed,
        _ => GoldenPhase::Idle,
    }
}

fn set_phase(p: GoldenPhase) {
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

fn write_progress(db: &Database, phase: GoldenPhase, pct: u8, detail: &str, error: &str) {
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

fn clear_progress(db: &Database) {
    let _ = db.delete_setting(SETTING_KEY_GOLDEN_PROGRESS);
}

/// Serialized guard for the idle sweep loop (one sweep at a time).
static IDLE_SWEEP_BUSY: AtomicBool = AtomicBool::new(false);

/// RAII guard for atomic in-flight flags so async cancellation or panics
/// always release the flag (and optionally reset an active `GOLDEN_PHASE`).
struct BusyGuard {
    flag: &'static AtomicBool,
    reset_phase_on_drop: bool,
}

impl BusyGuard {
    fn acquire(flag: &'static AtomicBool, reset_phase_on_drop: bool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self {
                flag,
                reset_phase_on_drop,
            })
    }

    fn disarm_phase_reset(&mut self) {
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

/// Per-process marker: `(root_url, prefix_hash, n_saved)` for which the golden
/// slot has been baked or restored this run.
static GOLDEN_READY_STATE: Mutex<Option<(String, String, u64)>> = Mutex::new(None);

/// Monotonic llama-server `id_task` observed right after baking/restoring the
/// golden slot, so idle `n_prompt_tokens: 0` on the same `id_task` is not
/// misread as "slot 0 lost golden prefix".
static GOLDEN_READY_TASK_ID: Mutex<Option<(String, String, u64)>> = Mutex::new(None);

/// Bounded chronological ring buffer of recent slot/KV lifecycle events for
/// root-cause logging whenever a KV cache miss or regeneration occurs.
const SLOT_EVENT_LOG_CAP: usize = 64;
static SLOT_EVENT_LOG: Mutex<std::collections::VecDeque<String>> =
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
static SLOT_OP_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Per-process marker: `(root_url, conversation_id, n_tokens)` currently warm
/// in slot 0. Prevents overwriting an already-hot conversation with the golden
/// prefix and avoids redundant `action=restore` calls on consecutive turns.
static ACTIVE_SLOT_CONV: Mutex<Option<(String, String, u64)>> = Mutex::new(None);

/// Monotonic llama-server `id_task` observed right after saving or restoring
/// `ACTIVE_SLOT_CONV` into slot 0. Some llama.cpp builds (e.g. b13517+) report
/// `n_prompt_tokens: 0` when a slot is idle even while its KV cache stays warm;
/// matching a non-zero `id_task` lets us detect that slot 0 was untouched.
static ACTIVE_SLOT_TASK_ID: Mutex<Option<(String, String, u64)>> = Mutex::new(None);

pub fn active_slot_conversation() -> Option<(String, String, u64)> {
    lock_unpoison(&ACTIVE_SLOT_CONV).clone()
}

fn set_active_slot_conversation(root: &str, cid: &str, n_tokens: u64) {
    *lock_unpoison(&ACTIVE_SLOT_CONV) = Some((root.to_string(), cid.to_string(), n_tokens));
    *lock_unpoison(&ACTIVE_SLOT_TASK_ID) = None;
    record_slot_event(
        "set_active_slot_conv",
        format!("cid={cid} n_tokens={n_tokens}"),
    );
}

fn set_active_slot_task_id(root: &str, cid: &str, task_id: u64) {
    if task_id > 0 {
        *lock_unpoison(&ACTIVE_SLOT_TASK_ID) = Some((root.to_string(), cid.to_string(), task_id));
        record_slot_event(
            "set_active_slot_task_id",
            format!("cid={cid} id_task={task_id}"),
        );
    }
}

fn active_slot_task_id_for(root: &str, cid: &str) -> Option<u64> {
    lock_unpoison(&ACTIVE_SLOT_TASK_ID)
        .as_ref()
        .and_then(|(r, c, t)| (r == root && c == cid && *t > 0).then_some(*t))
}

fn set_golden_task_id(root: &str, prefix_hash: &str, task_id: u64) {
    if task_id > 0 {
        *lock_unpoison(&GOLDEN_READY_TASK_ID) =
            Some((root.to_string(), prefix_hash.to_string(), task_id));
    }
}

fn golden_task_id_for(root: &str, prefix_hash: &str) -> Option<u64> {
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
static GOLDEN_FORCE_RESTORE: AtomicBool = AtomicBool::new(false);

/// Set after a matching golden turn misses even after a restore: next turn
/// forces a full re-bake so a stale/corrupted saved slot self-heals.
static GOLDEN_FORCE_REBAKE: AtomicBool = AtomicBool::new(false);

/// Consecutive cache misses observed on matching golden turns since last hit.
static GOLDEN_CONSECUTIVE_MISSES: AtomicU8 = AtomicU8::new(0);

/// Tolerance when checking whether slot 0 still holds at least the golden
/// prefix token count (`n_prompt_tokens + TOL >= expected_n_saved`).
const SLOT_WARM_TOLERANCE_TOKENS: u64 = 64;

/// True when any golden slot has been baked/restored in this process.
pub fn golden_ready_this_run() -> bool {
    lock_unpoison(&GOLDEN_READY_STATE).is_some()
}

/// Clear the in-process golden readiness marker (e.g. after provider change,
/// model load/unload, or server restart).
pub fn reset_golden_ready() {
    reset_golden_ready_with_reason("unknown");
}

fn set_golden_ready(root: &str, prefix_hash: &str, n_saved: u64) {
    clear_active_slot_conversation();
    *lock_unpoison(&GOLDEN_READY_STATE) =
        Some((root.to_string(), prefix_hash.to_string(), n_saved));
    *lock_unpoison(&GOLDEN_READY_TASK_ID) = None;
    record_slot_event(
        "set_golden_ready",
        format!(
            "hash={} n_saved={n_saved}",
            &prefix_hash[..prefix_hash.len().min(12)]
        ),
    );
}

fn golden_ready_n_saved(root: &str, prefix_hash: &str) -> Option<u64> {
    lock_unpoison(&GOLDEN_READY_STATE)
        .as_ref()
        .and_then(|(r, h, n)| (r == root && h == prefix_hash).then_some(*n))
}

fn golden_ready_for(db: &Database, root: &str, prefix_hash: &str) -> bool {
    golden_ready_for_level(db, root, prefix_hash, "medium")
}

fn golden_ready_for_level(db: &Database, root: &str, prefix_hash: &str, level: &str) -> bool {
    let matches = lock_unpoison(&GOLDEN_READY_STATE)
        .as_ref()
        .is_some_and(|(r, h, _)| r == root && h == prefix_hash);
    matches && !golden_stale_for(db, level)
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

fn golden_hash_setting_key_for(level: &str) -> String {
    let l = normalize_golden_level(level);
    if l == "medium" {
        SETTING_KEY_GOLDEN_HASH.to_string()
    } else {
        format!("{SETTING_KEY_GOLDEN_HASH}:{l}")
    }
}

fn golden_last_saved_key_for(level: &str) -> String {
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

fn now_secs_f64() -> f64 {
    UNIX_EPOCH.elapsed().map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn data_dir(db: &Database) -> PathBuf {
    // Single source of truth: the OPEN database file's own directory. The
    // SQLite file lives at <data_dir>/agy_local.db in every deployment
    // (container /data mount, win <data_dir>, test tempdir), so deriving the
    // slot cache from it is always correct and never depends on process
    // environment — env vars are shared across threads, so an env-derived
    // path would make concurrent callers disagree about where snapshots live.
    if let Some(parent) = db.db_path().parent() {
        if !parent.as_os_str().is_empty() {
            return parent.to_path_buf();
        }
    }
    PathBuf::from("/data")
}

pub fn slot_cache_dir(db: &Database) -> PathBuf {
    data_dir(db).join(SLOT_CACHE_SUBDIR)
}

fn conv_slot_filename(cid: &str) -> Option<String> {
    if cid.is_empty()
        || cid.len() > 64
        || !cid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(format!("{CONV_SLOT_PREFIX}{cid}.bin"))
}

fn conv_slot_alt_filename(cid: &str) -> Option<String> {
    let _ = conv_slot_filename(cid)?;
    Some(format!("{CONV_SLOT_PREFIX}{cid}.alt.bin"))
}

/// Choose the A/B alternating target filename opposite the currently committed
/// Postgres snapshot so a failed `n_saved: 0, n_written: 92` write never
/// overwrites or corrupts the last valid snapshot file on disk.
fn next_conv_slot_filename(db: &Database, cid: &str) -> Option<(String, String)> {
    let primary = conv_slot_filename(cid)?;
    let alt = conv_slot_alt_filename(cid)?;
    let prev = db
        .kv_snapshot_get(&conv_kv_key(cid))
        .and_then(|v| v["filename"].as_str().map(str::to_string))
        .unwrap_or_default();
    let target = if prev == primary { alt } else { primary };
    Some((target, prev))
}

/// Record that `cid` just completed a turn on slot 0 (even if disk snapshot
/// saving returned `n_saved: 0`). Captures the live `id_task` so subsequent
/// turns on `cid` do not overwrite slot 0 with `agy_golden_system.bin`.
pub async fn record_slot_0_turn_completed(db: &Database, cid: &str, n_tokens: u64) {
    let cfg = load_config_cached(db);
    if !slot_caching_enabled(db, &cfg) {
        return;
    }
    let up = get_provider_upstream(&cfg);
    let root = root_url(up["base_url"].as_str().unwrap_or(""));
    if root.is_empty() {
        return;
    }
    let (api_key, extra_headers) = upstream_auth(&up);
    let status = slot_0_status_detail(&root, &api_key, &extra_headers).await;
    set_active_slot_conversation(&root, cid, n_tokens);
    if let Some(tid) = status.as_ref().and_then(|v| v["id_task"].as_u64()) {
        set_active_slot_task_id(&root, cid, tid);
    }
    tracing::info!(
        cid = %cid,
        n_tokens,
        slot_0 = ?status,
        "kv_diag: record_slot_0_turn_completed"
    );
}

/// Read-only diagnostic summary of live slot 0 state on llama-server.
pub async fn snapshot_slot_0_diag(db: &Database) -> Value {
    let cfg = load_config_cached(db);
    if !slot_caching_enabled(db, &cfg) {
        return json!({"enabled": false});
    }
    let up = get_provider_upstream(&cfg);
    let root = root_url(up["base_url"].as_str().unwrap_or(""));
    if root.is_empty() {
        return json!({"enabled": false, "reason": "empty_root"});
    }
    let (api_key, extra_headers) = upstream_auth(&up);
    slot_0_status_detail(&root, &api_key, &extra_headers)
        .await
        .unwrap_or_else(|| json!({"unreachable": true}))
}

fn root_url(base_url: &str) -> String {
    let t = base_url.trim().trim_end_matches('/');
    t.strip_suffix("/v1").unwrap_or(t).to_string()
}

/// Feature gate: `llama_slot_caching` setting (default ON) and the active
/// provider is a llama.cpp server (local managed or a custom llama_cpp URL).
pub fn slot_caching_enabled(db: &Database, cfg: &Value) -> bool {
    if !db
        .get_setting(SETTING_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
    {
        return false;
    }
    let up = get_provider_upstream(cfg);
    up["type"].as_str() == Some("llama_cpp")
}

fn golden_enabled(db: &Database) -> bool {
    db.get_setting(SETTING_KEY_GOLDEN)
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// Tri-state result of probing the server's slot surface, so the blocking
/// startup gate can tell "server still loading" (keep waiting) apart from
/// "server answered but has no /slots route" (fail fast — it never will have
/// one, e.g. a mock endpoint or a slot-less llama build).
#[derive(Debug)]
enum SlotProbe {
    /// `/slots` answered with a non-empty slot list: `(n_slots, save_supported)`.
    Ready(usize, bool),
    /// The server responded to `/props` reporting `is_sleeping: true`.
    Sleeping,
    /// The server responded to `/slots` but the route is missing/empty/non-JSON
    /// (404/405 or an empty array). Waiting longer will not change this.
    NoRoute,
    /// Connection error / timeout / non-success HTTP: the server may still be
    /// loading, so the caller may keep polling.
    Unreachable,
}

/// Auth for llama-server calls: `--api-key` requires `Authorization: Bearer`
/// (or `x-api-key`) on every non-public endpoint — `/v1/models`, `/props`,
/// `/slots`, slot actions. `/health` is the only public one. Sending no auth
/// on an authed server yields 401, which the old code misread as "unreachable"
/// and then polled for 90s. Every slot call here must therefore carry the
/// upstream API key (and any extra headers) exactly like the chat path does.
fn authed_req(
    req: reqwest::RequestBuilder,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> reqwest::RequestBuilder {
    let mut req = req;
    let eff_key = crate::strata::effective_api_key(api_key);
    if let Some(k) = eff_key {
        req = req.bearer_auth(k);
    }
    crate::strata::apply_validated_extra_headers(req, extra_headers, eff_key.is_some())
}

async fn send_json_capped(
    url: &str,
    method: reqwest::Method,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
    payload: Option<&Value>,
    timeout: Duration,
    max_bytes: usize,
) -> Option<(u16, Option<Value>)> {
    let (validated_url, addrs) =
        crate::util::validate_outbound_url_resolved_addrs(url, false, false)
            .await
            .ok()?;
    let host_non_ip = validated_url.host_str().is_some_and(|h| {
        h.trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_err()
    });
    if host_non_ip && addrs.is_empty() {
        return None;
    }
    let pinned = crate::util::build_pinned_client(
        &validated_url,
        &addrs,
        Duration::from_secs(5),
        Some(timeout),
    )
    .ok()?;
    let mut req = authed_req(
        pinned.request(method, validated_url.as_str()),
        api_key,
        extra_headers,
    )
    .timeout(timeout);
    if let Some(body) = payload {
        req = req.json(body);
    }
    let resp = req.send().await.ok()?;
    let code = resp.status().as_u16();
    let raw = crate::util::read_response_text_capped(resp, max_bytes).await;
    let parsed = if raw.trim().is_empty() {
        None
    } else {
        serde_json::from_str::<Value>(&raw).ok()
    };
    Some((code, parsed))
}

fn upstream_auth(up: &Value) -> (String, std::collections::BTreeMap<String, String>) {
    (
        up["api_key"].as_str().unwrap_or("").to_string(),
        json_string_map(&up["extra_headers"]),
    )
}

async fn fetch_props_sleep_skip(
    root: &str,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> Option<Value> {
    let (code, val) = send_json_capped(
        &format!("{root}/props"),
        reqwest::Method::GET,
        api_key,
        extra_headers,
        None,
        Duration::from_secs(2),
        2 * 1024 * 1024,
    )
    .await?;
    if (200..300).contains(&code) {
        val
    } else {
        None
    }
}

/// Probe the server's slot-management surface (tri-state; see [`SlotProbe`]).
///
/// Capability detection (v5.10.1): the `/slots` JSON does NOT reliably expose a
/// `slot_save_path` field across llama.cpp builds (verified empirically against
/// build b13368: the field is absent even when the server runs with
/// `--slot-save-path` and save/restore work). The authoritative signal is the
/// save ACTION itself: a server without `--slot-save-path` answers
/// `POST /slots/0?action=save` with HTTP 501
/// (`"This server does not support slots action. Start it with
/// --slot-save-path"`), while a supported server returns 200 (or a 4xx for a
/// bad filename, which still proves the action exists). So we probe with a
/// throwaway save and treat 501 as "unsupported".
async fn probe_slot_support(
    client: &reqwest::Client,
    root: &str,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> SlotProbe {
    // Check sleep-safe /props first so status polling never wakes a sleeping
    // llama-server or hits /slots when slots are disabled.
    if let Some(props) = fetch_props_sleep_skip(root, api_key, extra_headers).await {
        if props["is_sleeping"].as_bool() == Some(true) {
            return SlotProbe::Sleeping;
        }
        if props["endpoint_slots"].as_bool() == Some(false) {
            return SlotProbe::NoRoute;
        }
    }
    let Some((code, arr_opt)) = send_json_capped(
        &format!("{root}/slots"),
        reqwest::Method::GET,
        api_key,
        extra_headers,
        None,
        Duration::from_secs(2),
        2 * 1024 * 1024,
    )
    .await
    else {
        return SlotProbe::Unreachable;
    };
    if !(200..300).contains(&code) {
        // 404/405 = the server is up but has no /slots route (mock endpoints,
        // slot-less builds): fail fast instead of polling for 90s.
        if code == 404 || code == 405 {
            return SlotProbe::NoRoute;
        }
        // 401/403 with no usable key is also terminal for this probe: retrying
        // with the same credentials will never succeed. Callers degrade to
        // "unavailable" instead of spinning the 90s blocking wait.
        if code == 401 || code == 403 {
            return SlotProbe::NoRoute;
        }
        return SlotProbe::Unreachable;
    }
    let Some(arr) = arr_opt else {
        return SlotProbe::NoRoute;
    };
    let Some(items) = arr.as_array() else {
        return SlotProbe::NoRoute;
    };
    if items.is_empty() {
        return SlotProbe::NoRoute;
    }
    let n_slots = items.len();
    // Prefer the explicit field when a build DOES expose it (cheap, no write);
    // otherwise fall back to the authoritative save-action probe.
    let field_says = items
        .iter()
        .any(|s| !s["slot_save_path"].as_str().unwrap_or("").trim().is_empty());
    let has_save_path = if field_says {
        true
    } else {
        probe_slot_save_action(client, root, api_key, extra_headers)
            .await
            .unwrap_or(false)
    };
    SlotProbe::Ready(n_slots, has_save_path)
}

/// Convenience wrapper used by the non-blocking paths: `Some((n_slots, save))`
/// when `/slots` answers with slots, else None.
async fn probe_slot_support_opt(
    client: &reqwest::Client,
    root: &str,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> Option<(usize, bool)> {
    match probe_slot_support(client, root, api_key, extra_headers).await {
        SlotProbe::Ready(n, s) => Some((n, s)),
        _ => None,
    }
}

/// Authoritative slot-save capability probe: POST a restore of a deliberately
/// nonexistent filename to slot 0 and inspect the HTTP status. This writes NO
/// file (unlike a save probe, which would litter the slot-cache dir with a
/// throwaway .bin on every status poll). Returns `Some(true)` on 200/400,
/// `Some(false)` on 404/405/501, and `None` (uncached) on auth/5xx/network
/// errors so transient failures or wrong keys are never cached.
async fn probe_slot_save_action(
    _client: &reqwest::Client,
    root: &str,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> Option<bool> {
    let fp =
        crate::strata::auth_fingerprint(crate::strata::effective_api_key(api_key), extra_headers);
    let ckey = format!("llama_slot_save_cap|{root}|{fp}");
    if let Some(hit) = crate::cache::cache_get(&ckey) {
        if let Some(b) = hit["supported"].as_bool() {
            return Some(b);
        }
    }
    // CRITICAL: never send `action=restore` (even for a nonexistent filename)
    // while a conversation KV cache is active on slot 0 — some llama.cpp builds
    // reset slot 0's KV cache on any restore request, causing a 0% cache hit
    // every time the probe cache expires.
    if active_slot_conversation().is_some() {
        record_slot_event(
            "cap_probe",
            "skipped (active_slot_conversation set; assuming supported)",
        );
        crate::cache::cache_set(&ckey, json!({"supported": true}), 86_400.0);
        return Some(true);
    }
    record_slot_event("cap_probe", "sending __agy_capprobe_missing.bin");
    tracing::info!(
        root = %root,
        "kv_diag: running one-time slot-save capability probe"
    );
    let url = format!("{root}/slots/0?action=restore");
    let (code, _) = send_json_capped(
        &url,
        reqwest::Method::POST,
        api_key,
        extra_headers,
        Some(&json!({"filename": "__agy_capprobe_missing.bin"})),
        Duration::from_secs(5),
        64 * 1024,
    )
    .await?;
    let supported = match code {
        200 | 400 => true,
        404 | 405 | 501 => false,
        _ => return None,
    };
    let ttl = if supported { 86_400.0 } else { 300.0 };
    crate::cache::cache_set(&ckey, json!({"supported": supported}), ttl);
    record_slot_event(
        "cap_probe",
        format!("code={code} supported={supported} ttl={ttl}"),
    );
    Some(supported)
}

/// POST /slots/{id}?action=<save|restore|erase> with the documented body.
async fn slot_action(
    _client: &reqwest::Client,
    root: &str,
    slot_id: u32,
    action: &str,
    filename: &str,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> Option<Value> {
    let is_probe = filename == "__agy_capprobe_missing.bin";
    let _slot_guard = if is_probe {
        None
    } else {
        Some(SLOT_OP_LOCK.lock().await)
    };
    let url = format!("{root}/slots/{slot_id}?action={action}");
    let body = (!filename.is_empty()).then(|| json!({"filename": filename}));
    let Some((code, parsed)) = send_json_capped(
        &url,
        reqwest::Method::POST,
        api_key,
        extra_headers,
        body.as_ref(),
        Duration::from_secs(60),
        64 * 1024,
    )
    .await
    else {
        if !is_probe {
            tracing::warn!(
                slot_id,
                action,
                filename,
                "llama-server slot action request failed or timed out"
            );
        }
        return None;
    };
    if !(200..300).contains(&code) {
        if !is_probe {
            tracing::warn!(slot_id, action, filename, status = code, resp = ?parsed, "llama-server slot action returned non-2xx");
        }
        return None;
    }
    parsed
}

/// The full, conversation-independent system prompt sent on a new default
/// conversation (including all policy blocks, mandatory notes, skills, default
/// persona, subagent configuration, and `COMPACTION_PROTOCOL`, while excluding
/// per-conversation resume/reflection notes). Hashing and baking the entire
/// prompt ensures any edit triggers a re-bake and gives a full KV prefix hit.
fn static_system_prefix_for(db: &Database, level: &str) -> String {
    crate::agent::build_golden_system_prompt_for(db, &normalize_golden_level(level))
}

pub fn golden_prefix_hash(db: &Database) -> String {
    golden_prefix_hash_for(db, "medium")
}

/// Variant of [`golden_prefix_hash`] parameterized by reasoning level.
/// For `"medium"` the output is byte-identical to [`golden_prefix_hash`].
pub fn golden_prefix_hash_for(db: &Database, level: &str) -> String {
    let norm = normalize_golden_level(level);
    let mut h = Sha256::new();
    h.update(static_system_prefix_for(db, &norm).as_bytes());
    h.update(b"\n--tools-config--\n");
    let mcp_enabled: Vec<Value> = crate::mcp::list_servers(db)
        .into_iter()
        .filter(|s| s["enabled"].as_bool().unwrap_or(false))
        .map(|s| {
            json!({
                "id": s["id"],
                "transport": s["transport"],
                "command": s["command"],
                "args": s["args"],
                "url": s["url"],
            })
        })
        .collect();
    if let Ok(bytes) = serde_json::to_vec(&mcp_enabled) {
        h.update(&bytes);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn stored_golden_hash_for(db: &Database, level: &str) -> String {
    db.get_setting(&golden_hash_setting_key_for(level))
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn stored_golden_hash(db: &Database) -> String {
    stored_golden_hash_for(db, "medium")
}

/// True when a golden slot file is known to exist — either locally under
/// `slot_cache_dir(db)` (co-located server) or recorded as saved on a remote
/// llama-server via `SETTING_KEY_GOLDEN_HASH`.
/// Resolve the reasoning options the golden bake must send so the baked
/// rendered prefix is byte-identical to the one the first real turn renders.
///
/// The chat path resolves these from the server's `/props` template caps
/// (`runner.rs` via `resolve_reasoning_opts`); baking without them renders a
/// different token sequence (measured live 2026-12-21: `cache_n` 155 -> 0
/// when `reasoning_effort`/`chat_template_kwargs` were added), so the
/// restored golden slot never hit on the first turn. The bake therefore
/// probes `/props` with the same auth as the chat path and resolves the
/// default conversation's level ("medium", matching
/// `build_golden_system_prompt`). Best-effort: a failed probe yields `None`
/// and the bake proceeds unadorned, exactly as before.
async fn golden_bake_reasoning_opts(
    root: &str,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
    level: &str,
) -> Option<crate::agent::ReasoningRequestOpts> {
    let props = fetch_props_sleep_skip(root, api_key, extra_headers).await?;
    let caps = crate::engines::parse_reasoning_caps_from_props(&props);
    crate::agent::resolve_reasoning_opts(&normalize_golden_level(level), &caps)
}

/// Apply the bake's reasoning options to the warm-up request body, using the
/// exact same field names/values the chat path uses (`llm::apply_reasoning_opts`).
fn apply_golden_bake_reasoning_opts(
    body: &mut Value,
    opts: &Option<crate::agent::ReasoningRequestOpts>,
) {
    if let Some(o) = opts.as_ref() {
        crate::agent::apply_reasoning_opts(body, o);
    }
}

/// True when the app holds a local copy of the baked golden slot file
/// (written by [`download_golden_slot_local`] after a successful bake).
/// Only a local file can be re-uploaded to a server whose `--slot-save-path`
/// was wiped; a stored hash alone proves nothing about the server's disk.
pub fn golden_local_file_present(db: &Database) -> bool {
    slot_cache_dir(db).join(GOLDEN_SLOT_FILENAME).is_file()
}

/// Best-effort: fetch the golden slot file the server just wrote under its
/// `--slot-save-path` and keep a local copy in `slot_cache_dir`, so a server
/// restart that wipes the save directory can be repaired from the app's own
/// disk instead of relying on a stored hash alone.
///
/// llama-server has no file-download or upload route for saved slots
/// (verified live 2026-12-21 against b13517: candidate GET paths 404, and
/// there is no `action=upload`), so this currently has nothing safe to fetch
/// and returns whether a local copy already exists. The hook is kept so a
/// future llama-server download endpoint can be wired in without changing
/// callers. Returns `true` when a local copy exists afterwards.
async fn download_golden_slot_local(
    db: &Database,
    root: &str,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> bool {
    // No upstream file-download route exists for saved slots (verified live
    // 2026-12-21 against b13517: candidate GET paths 404, no action=upload),
    // so there is nothing safe to fetch here. Keep the local-copy hook so a
    // future llama-server download endpoint can be wired in without changing
    // callers.
    let _ = (root, api_key, extra_headers);
    golden_local_file_present(db)
}

async fn fetch_model_identity(
    root: &str,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> (String, String) {
    let Some(props) = fetch_props_sleep_skip(root, api_key, extra_headers).await else {
        return (String::new(), String::new());
    };
    let alias = props["model_alias"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let path = props["model_path"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    (alias, path)
}

/// Record a successful bake. The `llama_golden_last_saved` blob and the
/// `llama_kv_snapshots` Postgres row are written only by this helper so the
/// hash recorded here always matches the file the server just wrote.
fn record_golden_baked_for(
    db: &Database,
    root: &str,
    level: &str,
    save_resp: &Value,
    model_alias: &str,
    model_path: &str,
) {
    let norm = normalize_golden_level(level);
    let hash = golden_prefix_hash_for(db, &norm);
    let filename = golden_slot_filename_for(&norm);
    let n_saved = &save_resp["n_saved"];
    let n_u64 = n_saved.as_u64().unwrap_or(0);
    let n_bytes = save_resp["n_written"].as_i64().unwrap_or(0);
    let save_ms = save_resp["timings"]["save_ms"].as_f64().unwrap_or(0.0);
    set_golden_ready(root, &hash, n_u64);
    GOLDEN_FORCE_RESTORE.store(false, Ordering::SeqCst);
    GOLDEN_FORCE_REBAKE.store(false, Ordering::SeqCst);
    GOLDEN_CONSECUTIVE_MISSES.store(0, Ordering::SeqCst);
    let _ = db.set_setting(
        &golden_last_saved_key_for(&norm),
        &json!({
            "filename": filename,
            "n_saved": n_saved,
            "n_written": n_bytes,
            "save_ms": save_ms,
            "hash": hash,
            "model_alias": model_alias,
            "model_path": model_path,
            "reasoning_level": norm,
            "ts": now_secs_f64(),
        }),
    );
    let _ = db.set_setting(&golden_hash_setting_key_for(&norm), &json!(hash));
    let _ = db.kv_snapshot_upsert(&crate::db::KvSnapshotInput {
        key: golden_kv_key(&norm),
        kind: "golden".to_string(),
        conversation_id: String::new(),
        filename,
        model_alias: model_alias.to_string(),
        model_path: model_path.to_string(),
        reasoning_level: norm,
        prefix_hash: hash,
        n_tokens: n_u64 as i64,
        n_bytes,
        save_ms,
        restore_ms: 0.0,
    });
}

fn known_golden_n_saved(db: &Database, root: &str, hash: &str, level: &str) -> u64 {
    if let Some(n) = golden_ready_n_saved(root, hash) {
        if n > 0 {
            return n;
        }
    }
    db.get_setting(&golden_last_saved_key_for(level))
        .filter(|v| v["hash"].as_str() == Some(hash))
        .and_then(|v| v["n_saved"].as_u64())
        .unwrap_or(0)
}

/// Rich read-only diagnostic snapshot of slot 0 fields from `GET {root}/slots`.
async fn slot_0_status_detail(
    root: &str,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> Option<Value> {
    let (code, val_opt) = send_json_capped(
        &format!("{root}/slots"),
        reqwest::Method::GET,
        api_key,
        extra_headers,
        None,
        Duration::from_secs(2),
        2 * 1024 * 1024,
    )
    .await?;
    if !(200..300).contains(&code) {
        return None;
    }
    let val = val_opt?;
    let s0 = val
        .as_array()?
        .iter()
        .find(|s| s["id"].as_u64() == Some(0))?;
    Some(json!({
        "is_processing": s0["is_processing"],
        "id_task": s0["id_task"],
        "n_prompt_tokens": s0["n_prompt_tokens"],
        "n_prompt_tokens_processed": s0["n_prompt_tokens_processed"],
        "n_prompt_tokens_cache": s0["n_prompt_tokens_cache"],
        "n_ctx": s0["n_ctx"],
        "speculative": s0["speculative"],
    }))
}

/// Snapshot `(is_processing, n_prompt_tokens, id_task)` for slot 0.
async fn slot_0_status(
    root: &str,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> Option<(bool, Option<u64>, Option<u64>)> {
    let s0 = slot_0_status_detail(root, api_key, extra_headers).await?;
    let is_processing = s0["is_processing"].as_bool() == Some(true);
    let n_pt = s0["n_prompt_tokens"].as_u64();
    let id_task = s0["id_task"].as_u64();
    Some((is_processing, n_pt, id_task))
}

/// Fast liveness check against `GET {root}/slots` to detect whether slot 0 was
/// erased, restarted, or overwritten with a shorter unrelated prompt since the
/// golden slot was marked ready. Returns:
/// - `Some(true)` if slot 0 is idle and holds fewer tokens than the golden prefix;
/// - `Some(false)` if slot 0 is busy or already holds at least the golden length;
/// - `None` if `/slots` could not be read (caller fails soft without blocking).
async fn slot_0_needs_restore(
    root: &str,
    expected_n: u64,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> Option<bool> {
    slot_0_needs_restore_for_golden(root, "", expected_n, api_key, extra_headers).await
}

async fn slot_0_needs_restore_for_golden(
    root: &str,
    prefix_hash: &str,
    expected_n: u64,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> Option<bool> {
    if expected_n == 0 {
        return None;
    }
    let (is_processing, n_pt_opt, id_task_opt) =
        slot_0_status(root, api_key, extra_headers).await?;
    if is_processing {
        return Some(false);
    }
    let n_pt = n_pt_opt?;
    let min_expected = expected_n.saturating_sub(SLOT_WARM_TOLERANCE_TOKENS);
    if n_pt >= min_expected {
        return Some(false);
    }
    if n_pt == 0 && !prefix_hash.is_empty() {
        if let (Some(recorded_task), Some(cur_task)) =
            (golden_task_id_for(root, prefix_hash), id_task_opt)
        {
            if cur_task == recorded_task {
                return Some(false);
            }
        }
    }
    Some(true)
}

/// Conversation-aware slot 0 liveness check. In addition to `n_prompt_tokens`,
/// treats `n_prompt_tokens == 0` as still warm when the monotonic `id_task`
/// matches the last task saved/restored for `(root, cid)` — preventing needless
/// multi-GB restores on llama.cpp builds (e.g. b13517+) that zero
/// `n_prompt_tokens` on idle slots while keeping KV cache intact.
async fn slot_0_needs_restore_for_conv(
    root: &str,
    cid: &str,
    expected_n: u64,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> Option<bool> {
    if expected_n == 0 {
        return None;
    }
    let (is_processing, n_pt_opt, id_task_opt) =
        slot_0_status(root, api_key, extra_headers).await?;
    if is_processing {
        return Some(false);
    }
    let n_pt = n_pt_opt?;
    let min_expected = expected_n.saturating_sub(SLOT_WARM_TOLERANCE_TOKENS);
    if n_pt >= min_expected {
        return Some(false);
    }
    if n_pt == 0 {
        if let (Some(recorded_task), Some(cur_task)) =
            (active_slot_task_id_for(root, cid), id_task_opt)
        {
            if cur_task == recorded_task {
                return Some(false);
            }
        }
    }
    Some(true)
}

/// True when a golden slot file is known to exist — either locally under
/// `slot_cache_dir(db)` (co-located server) or recorded as saved on a remote
/// llama-server via `SETTING_KEY_GOLDEN_HASH`.
fn golden_file_known_for(db: &Database, level: &str) -> bool {
    slot_cache_dir(db)
        .join(golden_slot_filename_for(level))
        .is_file()
        || !stored_golden_hash_for(db, level).is_empty()
        || db.kv_snapshot_get(&golden_kv_key(level)).is_some()
}

/// True when the golden slot is missing or was baked from a different system
/// prompt (persona edit / mandatory notes / skills / toggle flip / first run).
/// The blocking startup path re-bakes in this case; the non-blocking path
/// defers to the normal first-prefill.
pub fn golden_stale(db: &Database) -> bool {
    golden_stale_for(db, "medium")
}

pub fn golden_stale_for(db: &Database, level: &str) -> bool {
    if !golden_file_known_for(db, level) {
        return true;
    }
    stored_golden_hash_for(db, level) != golden_prefix_hash_for(db, level)
}

/// Blocking-golden setting (default ON): the UI blocks chat submission until
/// the golden slot is baked/restored, showing a progress bar.
pub fn golden_blocking_enabled(db: &Database) -> bool {
    db.get_setting(SETTING_KEY_BLOCKING)
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// Tier 1 (bake): warm slot 0 with the static system prefix via one minimal
/// completion (max_tokens=1, cache_prompt=true), then persist the slot KV to
/// `<slot-cache-dir>/agy_golden_system.bin`. Idempotent; safe to re-run.
pub async fn bake_golden_slot(db: &Database, client: &reqwest::Client) -> Value {
    bake_golden_slot_for(db, client, "medium").await
}

pub async fn bake_golden_slot_for(db: &Database, client: &reqwest::Client, level: &str) -> Value {
    let norm_level = normalize_golden_level(level);
    let filename = golden_slot_filename_for(&norm_level);
    let cfg = load_config_cached(db);
    if !slot_caching_enabled(db, &cfg) || !golden_enabled(db) {
        return json!({"ok": false, "skipped": true});
    }
    let dir = slot_cache_dir(db);
    if tokio::fs::create_dir_all(&dir).await.is_err() {
        return json!({"ok": false, "error": "slot cache dir unavailable"});
    }
    let up = get_provider_upstream(&cfg);
    let root = root_url(up["base_url"].as_str().unwrap_or(""));
    if root.is_empty() {
        return json!({"ok": false, "skipped": true});
    }
    let (api_key, extra_headers) = upstream_auth(&up);
    let Some((_, has_save_path)) =
        probe_slot_support_opt(client, &root, &api_key, &extra_headers).await
    else {
        return json!({"ok": false, "skipped": true, "reason": "server /slots endpoint unavailable"});
    };
    if !has_save_path {
        return json!({
            "ok": false,
            "skipped": true,
            "reason": "llama-server was not started with --slot-save-path; golden prefill unavailable"
        });
    }
    // Confirm slot 0 exists and is idle before baking into it.
    let Some((sc, Some(slots_val))) = send_json_capped(
        &format!("{root}/slots"),
        reqwest::Method::GET,
        &api_key,
        &extra_headers,
        None,
        Duration::from_secs(3),
        2 * 1024 * 1024,
    )
    .await
    else {
        return json!({"ok": false, "skipped": true, "reason": "unable to inspect server slots"});
    };
    if !(200..300).contains(&sc) {
        return json!({"ok": false, "skipped": true, "reason": "server /slots check failed"});
    }
    let Some(slot0) = slots_val.as_array().and_then(|arr| {
        arr.iter()
            .find(|s| s["id"].as_u64() == Some(0))
            .or_else(|| arr.first())
    }) else {
        return json!({"ok": false, "skipped": true, "reason": "slot 0 unavailable"});
    };
    if slot0["is_processing"].as_bool() == Some(true) {
        return json!({"ok": false, "skipped": true, "reason": "slot 0 is currently busy"});
    }

    let prefix = static_system_prefix_for(db, &norm_level);
    if prefix.trim().is_empty() {
        return json!({"ok": false, "skipped": true});
    }
    // Include the exact built-in + enabled MCP tool schemas so llama-server's
    // chat template renders and caches BOTH the full system prompt AND the
    // full tool definitions (which live inside the system block on models
    // like Muse-Glimmer / Llama / Qwen).
    let (mcp_tools, failed_mcp) =
        crate::mcp::discover_enabled_mcp_tools_checked(client, db, &[]).await;
    if failed_mcp > 0 {
        tracing::warn!(
            failed_mcp,
            "enabled MCP server(s) failed discovery during golden bake; deferring bake to avoid partial tool prefix"
        );
        return json!({
            "ok": false,
            "skipped": true,
            "reason": format!("{failed_mcp} enabled MCP server(s) unreachable during golden bake")
        });
    }
    let max_p = db
        .get_setting("subagents_max_parallel")
        .and_then(|v| v.as_i64())
        .unwrap_or(2)
        .clamp(0, 8) as usize;
    let allow_subagents = max_p > 0
        && db
            .get_setting("native_subagents_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    let orchestrator_only = allow_subagents
        && db
            .get_setting("subagents_orchestrator_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    let tool_schemas = crate::tools::builtin_tool_schemas(
        false,
        allow_subagents,
        true,
        orchestrator_only,
        &mcp_tools,
    );
    let base = up["base_url"].as_str().unwrap_or("").trim_end_matches('/');
    let chat_url = format!("{base}/chat/completions");
    let (validated_url, addrs) =
        match crate::util::validate_outbound_url_resolved_addrs(&chat_url, false, false).await {
            Ok(v) => v,
            Err(_) => return json!({"ok": false, "error": "blocked outbound URL"}),
        };
    let host_non_ip = validated_url.host_str().is_some_and(|h| {
        h.trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_err()
    });
    if host_non_ip && addrs.is_empty() {
        return json!({"ok": false, "error": "failed to resolve endpoint host"});
    }
    let Ok(pinned) = crate::util::build_pinned_client(
        &validated_url,
        &addrs,
        Duration::from_secs(5),
        Some(Duration::from_secs(300)),
    ) else {
        return json!({"ok": false, "error": "failed to build HTTP client"});
    };
    let mut body = json!({
        "messages": [{"role": "system", "content": prefix}],
        "max_tokens": 1,
        "id_slot": 0,
        "cache_prompt": true,
        "stream": false,
    });
    // Bake with the same reasoning options the first real turn will send, so
    // the rendered (tokenized) prefix matches byte-for-byte. Without this the
    // restored golden slot renders differently and the first turn re-prefills
    // the whole prefix (see `golden_bake_reasoning_opts`).
    let bake_opts = golden_bake_reasoning_opts(&root, &api_key, &extra_headers, &norm_level).await;
    apply_golden_bake_reasoning_opts(&mut body, &bake_opts);
    if !tool_schemas.is_empty() {
        body["tools"] = json!(tool_schemas);
        body["tool_choice"] = json!("auto");
        body["parallel_tool_calls"] = json!(true);
    }
    if let Some(m) = up["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    {
        body["model"] = json!(m);
    }
    let req = authed_req(
        pinned.post(validated_url.as_str()),
        &api_key,
        &extra_headers,
    )
    .timeout(Duration::from_secs(300))
    .json(&body);
    let Ok(resp) = req.send().await else {
        return json!({"ok": false, "error": "warm prefill request failed or timed out"});
    };
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        return json!({"ok": false, "error": format!("warm prefill HTTP {code}")});
    }
    let resp_raw = crate::util::read_response_text_capped(resp, 64 * 1024).await;
    let resp_json = serde_json::from_str::<Value>(&resp_raw).ok();
    let returned_slot = resp_json.as_ref().and_then(|v| v["id_slot"].as_u64());
    // OpenAI-compat /v1/chat/completions omits `id_slot` on current llama.cpp
    // builds (e.g. b13517); reject only an explicit mismatch, and rely on the
    // /slots idle + n_prompt_tokens verification below to confirm slot 0 holds
    // the exact baked prompt.
    if let Some(s) = returned_slot {
        if s != 0 {
            return json!({
                "ok": false,
                "error": format!("warm prefill slot mismatch (got Some({s}), expected Some(0))")
            });
        }
    }
    let Some(expected_pt) = resp_json
        .as_ref()
        .and_then(|v| v["usage"]["prompt_tokens"].as_u64())
        .filter(|&n| n > 0)
    else {
        return json!({
            "ok": false,
            "error": "warm prefill response missing usage.prompt_tokens; refusing unsafe slot save"
        });
    };
    let Some((_, Some(post_slots))) = send_json_capped(
        &format!("{root}/slots"),
        reqwest::Method::GET,
        &api_key,
        &extra_headers,
        None,
        Duration::from_secs(3),
        2 * 1024 * 1024,
    )
    .await
    else {
        return json!({"ok": false, "error": "failed to verify slot 0 state before save"});
    };
    let Some(s0) = post_slots
        .as_array()
        .and_then(|arr| arr.iter().find(|s| s["id"].as_u64() == Some(0)))
    else {
        return json!({"ok": false, "error": "slot 0 missing in /slots response before save"});
    };
    if s0["is_processing"].as_bool() == Some(true) {
        return json!({"ok": false, "error": "slot 0 became busy before save"});
    }
    let Some(n_pt) = s0["n_prompt_tokens"].as_u64() else {
        return json!({"ok": false, "error": "slot 0 n_prompt_tokens missing before save"});
    };
    if n_pt < expected_pt.saturating_sub(4) || n_pt > expected_pt.saturating_add(4) {
        return json!({
            "ok": false,
            "error": format!("slot 0 token count mismatch (got {n_pt}, expected ~{expected_pt})")
        });
    }
    match slot_action(
        client,
        &root,
        0,
        "save",
        &filename,
        &api_key,
        &extra_headers,
    )
    .await
    {
        Some(v) if v["n_saved"].as_u64().unwrap_or(0) > 0 => {
            // The server wrote the golden file under its --slot-save-path. Try
            // to keep a local copy too, so a server restart that wipes the
            // save dir can be repaired from the app's own disk instead of
            // relying on a stored hash alone. Best-effort: the remote file is
            // authoritative for restore; the local copy is a safety net.
            let _ = download_golden_slot_local(db, &root, &api_key, &extra_headers).await;
            let (model_alias, model_path) =
                fetch_model_identity(&root, &api_key, &extra_headers).await;
            record_golden_baked_for(db, &root, &norm_level, &v, &model_alias, &model_path);
            set_phase(GoldenPhase::Idle);
            clear_progress(db);
            let h_now = golden_prefix_hash_for(db, &norm_level);
            tracing::info!(
                n_saved = v["n_saved"].as_u64().unwrap_or(0),
                n_written = v["n_written"].as_i64().unwrap_or(0),
                save_ms = v["timings"]["save_ms"].as_f64().unwrap_or(0.0),
                reasoning_level = %norm_level,
                filename = %filename,
                "golden system-prompt slot baked to disk & indexed in DB"
            );
            json!({
                "ok": true,
                "n_saved": v["n_saved"],
                "n_written": v["n_written"],
                "timings": v["timings"],
                "filename": filename,
                "hash": h_now,
                "reasoning_level": norm_level,
            })
        }
        _ => json!({"ok": false, "error": "slot save rejected by server"}),
    }
}

/// Turn-start hook (Tier 1): make sure the golden static prefix is warm in
/// slot 0 — restore the baked file after a server restart, or bake it on the
/// very first run. Best-effort and non-blocking: any failure degrades
/// silently to the normal first-prefill path.
pub async fn ensure_golden_prefill(db: &Database, client: &reqwest::Client) {
    ensure_golden_prefill_for(db, client, "medium").await;
}

pub async fn ensure_golden_prefill_for(db: &Database, client: &reqwest::Client, level: &str) {
    let norm_level = normalize_golden_level(level);
    let cfg = load_config_cached(db);
    if !slot_caching_enabled(db, &cfg) || !golden_enabled(db) {
        return;
    }
    let up = get_provider_upstream(&cfg);
    let root = root_url(up["base_url"].as_str().unwrap_or(""));
    if root.is_empty() {
        return;
    }
    let hash = golden_prefix_hash_for(db, &norm_level);
    let (api_key, extra_headers) = upstream_auth(&up);
    let force_rebake = GOLDEN_FORCE_REBAKE.load(Ordering::SeqCst);
    let force_restore = GOLDEN_FORCE_RESTORE.load(Ordering::SeqCst);
    if golden_ready_for_level(db, &root, &hash, &norm_level) && !force_rebake && !force_restore {
        let expected_n = known_golden_n_saved(db, &root, &hash, &norm_level);
        if slot_0_needs_restore(&root, expected_n, &api_key, &extra_headers).await != Some(true) {
            return;
        }
        tracing::info!(
            expected_n,
            reasoning_level = %norm_level,
            "slot 0 lost golden prefix (empty/short); restoring"
        );
    }
    let Some(_guard) = BusyGuard::acquire(&GOLDEN_RESTORE_BUSY, false) else {
        return;
    };
    let result = ensure_golden_prefill_inner_for(db, client, &up, &root, &hash, &norm_level).await;
    match result {
        Some(v) => tracing::info!(
            n_restored = v["n_restored"].as_u64().unwrap_or(0),
            reasoning_level = %norm_level,
            "golden system-prompt slot ready (instant startup prefill)"
        ),
        None => tracing::debug!("golden prefill skipped or unavailable"),
    }
}

async fn ensure_golden_prefill_inner_for(
    db: &Database,
    client: &reqwest::Client,
    up: &Value,
    root: &str,
    hash: &str,
    level: &str,
) -> Option<Value> {
    let norm_level = normalize_golden_level(level);
    let filename = golden_slot_filename_for(&norm_level);
    let (api_key, extra_headers) = upstream_auth(up);
    let (_, has_save_path) = probe_slot_support_opt(client, root, &api_key, &extra_headers).await?;
    if !has_save_path {
        return None;
    }
    let force_rebake = GOLDEN_FORCE_REBAKE.swap(false, Ordering::SeqCst);
    GOLDEN_FORCE_RESTORE.store(false, Ordering::SeqCst);
    let stale = golden_stale_for(db, &norm_level);
    if !force_rebake && !stale && golden_file_known_for(db, &norm_level) {
        if slot_0_status(root, &api_key, &extra_headers)
            .await
            .is_some_and(|(busy, _, _)| busy)
        {
            tracing::info!(
                reasoning_level = %norm_level,
                "slot 0 is busy processing; skipping golden restore to avoid clobbering active turn"
            );
            return None;
        }
        // File is known (local or saved on remote llama-server) and hash matches:
        // restore into slot 0 so this boot's first request hits a warm KV prefix.
        if let Some(restored) = slot_action(
            client,
            root,
            0,
            "restore",
            &filename,
            &api_key,
            &extra_headers,
        )
        .await
        {
            let n = restored["n_restored"].as_u64().unwrap_or(0);
            if n > 0 {
                let restore_ms = restored["timings"]["restore_ms"].as_f64();
                db.kv_snapshot_touch(&golden_kv_key(&norm_level), restore_ms);
                set_golden_ready(root, hash, n);
                if let Some((_, _, Some(tid))) = slot_0_status(root, &api_key, &extra_headers).await
                {
                    set_golden_task_id(root, hash, tid);
                }
                record_slot_event(
                    "golden_restore_nonblocking",
                    format!(
                        "ok n_restored={n} level={norm_level} file={filename} ms={:.1}",
                        restore_ms.unwrap_or(0.0)
                    ),
                );
                return Some(restored);
            }
            tracing::warn!("golden restore rejected (non-blocking); re-baking: {restored}");
        } else {
            tracing::warn!("golden restore request failed (non-blocking); re-baking");
        }
    }
    // First run, hash drift, forced re-bake, or missing/invalid remote file: bake it now.
    let baked = bake_golden_slot_for(db, client, &norm_level).await;
    if baked["ok"].as_bool().unwrap_or(false) {
        Some(baked)
    } else {
        None
    }
}

/// How long the blocking path waits for the engine's slot endpoint to come
/// online before giving up (the UI keeps the chat unlocked after this so the
/// user is never hard-wedged by a dead engine).
const BLOCKING_HEALTH_WAIT_SECS: u64 = 90;

/// Blocking golden-prefill gate (v5.10.0): run the full bake/restore cycle
/// with live progress reporting so the UI can hold chat submission until the
/// golden slot is warm. Called from the turn-start path when
/// `llama_golden_blocking` is ON and the golden slot is not ready this run.
///
/// Returns the bake/restore result. Never panics and always terminates:
/// - engine unreachable within [`BLOCKING_HEALTH_WAIT_SECS`] → phase=failed
///   (chat stays usable; the normal first-prefill path takes over);
/// - feature/toggle OFF or non-llama.cpp provider → immediate idle no-op;
/// - success → phase=idle + hash persisted (next turn skips everything).
pub async fn ensure_golden_prefill_blocking(db: &Database, client: &reqwest::Client) -> Value {
    ensure_golden_prefill_blocking_for(db, client, "medium").await
}

pub async fn ensure_golden_prefill_blocking_for(
    db: &Database,
    client: &reqwest::Client,
    level: &str,
) -> Value {
    let norm_level = normalize_golden_level(level);
    let cfg = load_config_cached(db);
    if !slot_caching_enabled(db, &cfg) || !golden_enabled(db) {
        return json!({"ok": true, "skipped": true, "reason": "golden prefill disabled"});
    }
    let up = get_provider_upstream(&cfg);
    let root = root_url(up["base_url"].as_str().unwrap_or(""));
    if root.is_empty() {
        return json!({"ok": true, "skipped": true, "reason": "no provider endpoint"});
    }
    let hash = golden_prefix_hash_for(db, &norm_level);
    let (api_key, extra_headers) = upstream_auth(&up);
    let force_rebake = GOLDEN_FORCE_REBAKE.load(Ordering::SeqCst);
    let force_restore = GOLDEN_FORCE_RESTORE.load(Ordering::SeqCst);
    let mut needs_slot_restore = force_restore;
    if golden_ready_for_level(db, &root, &hash, &norm_level) && !force_rebake && !force_restore {
        let expected_n = known_golden_n_saved(db, &root, &hash, &norm_level);
        match slot_0_needs_restore_for_golden(&root, &hash, expected_n, &api_key, &extra_headers)
            .await
        {
            Some(true) => {
                tracing::info!(
                    expected_n,
                    reasoning_level = %norm_level,
                    "slot 0 lost golden prefix (empty/short); triggering fast restore"
                );
                record_slot_event(
                    "ensure_golden_blocking",
                    format!("lost_prefix expected_n={expected_n} level={norm_level}"),
                );
                needs_slot_restore = true;
            }
            _ => {
                return json!({"ok": true, "skipped": true, "reason": "already warm this run"});
            }
        }
    }
    let Some(mut guard) = BusyGuard::acquire(&GOLDEN_RESTORE_BUSY, true) else {
        // Another bake/restore is already running (startup task or parallel
        // turn): report its in-flight state instead of starting a second one.
        return json!({
            "ok": true,
            "in_flight": true,
            "phase": golden_phase().as_str(),
            "progress": golden_progress(db),
        });
    };
    let result = run_blocking_golden_for(
        db,
        client,
        &root,
        &hash,
        &norm_level,
        &api_key,
        &extra_headers,
        needs_slot_restore,
    )
    .await;
    guard.disarm_phase_reset();
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_blocking_golden_for(
    db: &Database,
    client: &reqwest::Client,
    root: &str,
    hash: &str,
    level: &str,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
    _triggered_by_slot_check: bool,
) -> Value {
    let norm_level = normalize_golden_level(level);
    let filename = golden_slot_filename_for(&norm_level);
    let force_rebake = GOLDEN_FORCE_REBAKE.swap(false, Ordering::SeqCst);
    GOLDEN_FORCE_RESTORE.store(false, Ordering::SeqCst);
    // Phase 1: wait for the engine to answer /slots (it may still be loading
    // the model when the app boots). Polling /slots directly is the readiness
    // signal this whole feature depends on.
    set_phase(GoldenPhase::WaitingEngine);
    write_progress(
        db,
        GoldenPhase::WaitingEngine,
        5,
        "Waiting for llama-server to come online…",
        "",
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(BLOCKING_HEALTH_WAIT_SECS);
    let mut slots: Option<(usize, bool)> = None;
    let mut waited_ms = 0u64;
    while tokio::time::Instant::now() < deadline {
        match probe_slot_support(client, root, api_key, extra_headers).await {
            SlotProbe::Ready(n, save) => {
                slots = Some((n, save));
                break;
            }
            SlotProbe::Sleeping => {
                let err = "llama-server is sleeping; golden prefill deferred until wake";
                set_phase(GoldenPhase::Idle);
                write_progress(db, GoldenPhase::Idle, 0, err, "");
                return json!({"ok": false, "skipped": true, "sleeping": true, "error": err});
            }
            SlotProbe::NoRoute => {
                // The server answered /slots but the route is missing/empty —
                // it will never appear (mock endpoint, slot-less llama build).
                // Fail fast instead of polling for the full health-wait window;
                // the turn proceeds with a normal prefill.
                let err = "llama-server has no /slots endpoint; golden prefill unavailable";
                set_phase(GoldenPhase::Failed);
                write_progress(db, GoldenPhase::Failed, 0, "", err);
                return json!({"ok": false, "error": err});
            }
            SlotProbe::Unreachable => {
                // Server not up yet (still loading) — keep polling.
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        waited_ms += 500;
        let pct = (5 + waited_ms / (BLOCKING_HEALTH_WAIT_SECS * 4)).min(25);
        write_progress(
            db,
            GoldenPhase::WaitingEngine,
            pct as u8,
            "Waiting for llama-server to come online…",
            "",
        );
    }
    let Some((_, has_save_path)) = slots else {
        let err = format!(
            "llama-server did not come online within {}s",
            BLOCKING_HEALTH_WAIT_SECS
        );
        set_phase(GoldenPhase::Failed);
        write_progress(db, GoldenPhase::Failed, 0, "", &err);
        return json!({"ok": false, "error": err});
    };
    if !has_save_path {
        // Server runs without --slot-save-path: the feature cannot work at
        // all. Do NOT wedge the UI — fail soft with a clear reason.
        let err = "llama-server was not started with --slot-save-path; golden prefill unavailable";
        set_phase(GoldenPhase::Failed);
        write_progress(db, GoldenPhase::Failed, 0, "", err);
        return json!({"ok": false, "error": err});
    }

    // Phase 2: restore (fast path) or bake (first run / stale hash / forced re-bake).
    let has_file = golden_file_known_for(db, &norm_level);
    let stale = golden_stale_for(db, &norm_level);
    if !force_rebake && has_file && !stale {
        if slot_0_status(root, api_key, extra_headers)
            .await
            .is_some_and(|(busy, _, _)| busy)
        {
            tracing::info!(
                reasoning_level = %norm_level,
                "slot 0 is busy processing; skipping blocking golden restore"
            );
            set_phase(GoldenPhase::Idle);
            clear_progress(db);
            return json!({"ok": true, "skipped": true, "reason": "slot 0 is busy"});
        }
        set_phase(GoldenPhase::Restoring);
        write_progress(
            db,
            GoldenPhase::Restoring,
            45,
            "Restoring golden system-prompt slot…",
            "",
        );
        match slot_action(
            client,
            root,
            0,
            "restore",
            &filename,
            api_key,
            extra_headers,
        )
        .await
        {
            Some(v) if v["n_restored"].as_u64().unwrap_or(0) > 0 => {
                let n = v["n_restored"].as_u64().unwrap_or(0);
                let restore_ms = v["timings"]["restore_ms"].as_f64();
                db.kv_snapshot_touch(&golden_kv_key(&norm_level), restore_ms);
                set_golden_ready(root, hash, n);
                if let Some((_, _, Some(tid))) = slot_0_status(root, api_key, extra_headers).await {
                    set_golden_task_id(root, hash, tid);
                }
                set_phase(GoldenPhase::Idle);
                clear_progress(db);
                record_slot_event(
                    "golden_restore_blocking",
                    format!(
                        "ok n_restored={n} level={norm_level} file={filename} ms={:.1}",
                        restore_ms.unwrap_or(0.0)
                    ),
                );
                tracing::info!(
                    n_restored = n,
                    restore_ms = restore_ms.unwrap_or(0.0),
                    reasoning_level = %norm_level,
                    filename = %filename,
                    "golden slot restored (blocking path)"
                );
                return json!({"ok": true, "n_restored": n, "restored": true, "filename": filename, "reasoning_level": norm_level});
            }
            Some(v) => {
                // Restore rejected (e.g. file/model mismatch): fall through to
                // a full re-bake rather than failing the whole gate.
                tracing::warn!("golden restore rejected; re-baking: {v}");
            }
            None => {
                tracing::warn!("golden restore request failed; re-baking");
            }
        }
    }

    set_phase(GoldenPhase::Baking);
    write_progress(
        db,
        GoldenPhase::Baking,
        55,
        if stale && has_file {
            "System prompt changed — re-baking golden slot…"
        } else {
            "Baking golden system-prompt slot (first run)…"
        },
        "",
    );
    let baked = bake_golden_slot_for(db, client, &norm_level).await;
    if baked["ok"].as_bool().unwrap_or(false) {
        set_phase(GoldenPhase::Idle);
        clear_progress(db);
        tracing::info!(reasoning_level = %norm_level, "golden slot baked (blocking path)");
        return baked;
    }
    let err = baked["error"]
        .as_str()
        .or_else(|| baked["reason"].as_str())
        .unwrap_or("golden bake failed")
        .to_string();
    set_phase(GoldenPhase::Failed);
    write_progress(db, GoldenPhase::Failed, 0, "", &err);
    json!({"ok": false, "error": err})
}

/// Save a conversation's hot KV state into its own slot file (Tier 2) and
/// record its metadata in Postgres `llama_kv_snapshots`.
pub async fn save_conversation_slot(
    db: &Database,
    client: &reqwest::Client,
    cid: &str,
    slot_id: u32,
) -> Value {
    save_conversation_slot_for(db, client, cid, slot_id, "medium").await
}

/// Reasoning-level-aware variant of [`save_conversation_slot`]. Saves slot
/// `slot_id` to `<slot-save-path>/agy_conv_<cid>.bin` on the llama-server and
/// indexes it in Postgres `llama_kv_snapshots` so switching back to this chat
/// later restores the entire KV cache in ~0.2-1.7s with zero prefill penalty.
pub async fn save_conversation_slot_for(
    db: &Database,
    client: &reqwest::Client,
    cid: &str,
    slot_id: u32,
    reasoning_level: &str,
) -> Value {
    let Some((filename, prev_filename)) = next_conv_slot_filename(db, cid) else {
        return json!({"ok": false, "skipped": true, "error": "invalid conversation id"});
    };
    let norm_level = normalize_golden_level(reasoning_level);
    let cfg = load_config_cached(db);
    if !slot_caching_enabled(db, &cfg) {
        return json!({"ok": false, "skipped": true});
    }
    let up = get_provider_upstream(&cfg);
    let root = root_url(up["base_url"].as_str().unwrap_or(""));
    if root.is_empty() {
        return json!({"ok": false, "skipped": true});
    }
    let (api_key, extra_headers) = upstream_auth(&up);
    let Some((n_slots, has_save_path)) =
        probe_slot_support_opt(client, &root, &api_key, &extra_headers).await
    else {
        return json!({"ok": false, "skipped": true});
    };
    if !has_save_path {
        return json!({"ok": false, "skipped": true, "reason": "no --slot-save-path"});
    }
    let slot_id = slot_id.min(n_slots.saturating_sub(1) as u32);
    let pre_slot = if slot_id == 0 {
        slot_0_status_detail(&root, &api_key, &extra_headers).await
    } else {
        None
    };
    if pre_slot.as_ref().and_then(|v| v["is_processing"].as_bool()) == Some(true) {
        tracing::warn!(
            cid = %cid,
            slot = slot_id,
            pre_slot = ?pre_slot,
            "slot 0 is still processing; skipping conversation KV snapshot save"
        );
        record_slot_event("save_conv", format!("skipped_busy cid={cid}"));
        return json!({"ok": false, "skipped": true, "reason": "slot 0 is busy"});
    }
    let pre_task_id = pre_slot.as_ref().and_then(|v| v["id_task"].as_u64());
    match slot_action(
        client,
        &root,
        slot_id,
        "save",
        &filename,
        &api_key,
        &extra_headers,
    )
    .await
    {
        Some(v) if v["n_saved"].as_u64().unwrap_or(0) > 0 => {
            let n_saved = v["n_saved"].as_u64().unwrap_or(0);
            let n_bytes = v["n_written"].as_i64().unwrap_or(0);
            let save_ms = v["timings"]["save_ms"].as_f64().unwrap_or(0.0);
            let (model_alias, model_path) =
                fetch_model_identity(&root, &api_key, &extra_headers).await;
            let prefix_hash = golden_prefix_hash_for(db, &norm_level);
            let _ = db.kv_snapshot_upsert(&crate::db::KvSnapshotInput {
                key: conv_kv_key(cid),
                kind: "conversation".to_string(),
                conversation_id: cid.to_string(),
                filename: filename.clone(),
                model_alias: model_alias.clone(),
                model_path: model_path.clone(),
                reasoning_level: norm_level.clone(),
                prefix_hash,
                n_tokens: n_saved as i64,
                n_bytes,
                save_ms,
                restore_ms: 0.0,
            });
            let _ = db.set_setting(
                &format!("llama_conv_slot:{cid}"),
                &json!({
                    "filename": filename,
                    "slot": slot_id,
                    "n_saved": n_saved,
                    "n_written": n_bytes,
                    "save_ms": save_ms,
                    "model_alias": model_alias,
                    "reasoning_level": norm_level,
                    "ts": now_secs_f64(),
                }),
            );
            set_active_slot_conversation(&root, cid, n_saved);
            if let Some(tid) = pre_task_id {
                set_active_slot_task_id(&root, cid, tid);
            }
            record_slot_event(
                "save_conv",
                format!(
                    "ok cid={cid} file={filename} prev={prev_filename} n_saved={n_saved} bytes={n_bytes} ms={save_ms:.1} id_task={pre_task_id:?}"
                ),
            );
            tracing::info!(
                cid = %cid,
                slot = slot_id,
                filename = %filename,
                prev_filename = %prev_filename,
                n_saved,
                n_bytes,
                save_ms,
                pre_slot = ?pre_slot,
                "conversation KV cache snapshot saved & indexed in DB"
            );
            json!({
                "ok": true,
                "n_saved": n_saved,
                "n_written": n_bytes,
                "save_ms": save_ms,
                "filename": filename,
                "prev_filename": prev_filename,
            })
        }
        other => {
            record_slot_event(
                "save_conv",
                format!(
                    "FAIL cid={cid} file={filename} kept_prev={prev_filename} id_task={pre_task_id:?} resp={other:?}"
                ),
            );
            tracing::warn!(
                cid = %cid,
                slot = slot_id,
                filename = %filename,
                kept_prev_filename = %prev_filename,
                pre_slot = ?pre_slot,
                resp = ?other,
                "conversation KV cache snapshot save failed; previous valid snapshot preserved"
            );
            json!({"ok": false, "error": "slot save rejected", "kept_prev_filename": prev_filename})
        }
    }
}

/// Restore a conversation's saved KV cache into slot 0 before a turn starts.
///
/// Fast paths:
/// - If `ACTIVE_SLOT_CONV` already matches `(root, cid)` and slot 0 is still
///   warm (`n_prompt_tokens` within tolerance), returns immediately with
///   `already_warm: true` (0 ms restore, skips golden prefill).
/// - If a valid snapshot row exists in Postgres `llama_kv_snapshots` matching
///   the current model, reasoning level, and golden prefix hash, calls
///   `POST /slots/0?action=restore`, clears `GOLDEN_READY_STATE`, sets
///   `ACTIVE_SLOT_CONV`, updates `last_used_at` + `restore_ms`, and returns
///   `restored: true` so the caller skips golden prefill.
/// - Otherwise returns `restored: false` and the caller falls through to the
///   golden prefill path.
pub async fn ensure_conversation_slot_restored(
    db: &Database,
    client: &reqwest::Client,
    cid: &str,
    reasoning_level: &str,
) -> Value {
    let Some(_) = conv_slot_filename(cid) else {
        return json!({"restored": false, "skipped": true, "reason": "invalid conversation id"});
    };
    let norm_level = normalize_golden_level(reasoning_level);
    let cfg = load_config_cached(db);
    if !slot_caching_enabled(db, &cfg) {
        return json!({"restored": false, "skipped": true});
    }
    let up = get_provider_upstream(&cfg);
    let root = root_url(up["base_url"].as_str().unwrap_or(""));
    if root.is_empty() {
        return json!({"restored": false, "skipped": true});
    }
    let (api_key, extra_headers) = upstream_auth(&up);

    // 1. Hot-in-slot fast path (avoid overwriting or re-restoring the active chat).
    if let Some((active_root, active_cid, expected_n)) = active_slot_conversation() {
        if active_root == root && active_cid == cid {
            if slot_0_needs_restore_for_conv(&root, cid, expected_n, &api_key, &extra_headers).await
                == Some(false)
            {
                db.kv_snapshot_touch(&conv_kv_key(cid), None);
                record_slot_event(
                    "conv_restore",
                    format!("already_warm cid={cid} n_tokens={expected_n}"),
                );
                tracing::info!(
                    cid = %cid,
                    expected_n,
                    "kv_diag: conversation already warm in slot 0 (skipping restore)"
                );
                return json!({
                    "restored": true,
                    "already_warm": true,
                    "n_tokens": expected_n,
                });
            }
            record_slot_event(
                "conv_restore",
                format!("active_slot_lost cid={cid} expected_n={expected_n}"),
            );
            tracing::warn!(
                cid = %cid,
                expected_n,
                "kv_diag: active_slot_conversation reported lost on /slots check; clearing"
            );
            clear_active_slot_conversation();
        }
    }

    // 2. Lookup persisted snapshot metadata in Postgres.
    let key = conv_kv_key(cid);
    let Some(snap) = db.kv_snapshot_get(&key) else {
        return json!({"restored": false, "skipped": true, "reason": "no snapshot"});
    };
    let filename = snap["filename"].as_str().unwrap_or("").trim().to_string();
    if filename.is_empty() {
        db.kv_snapshot_delete(&key);
        return json!({"restored": false, "stale": true, "reason": "missing filename"});
    }

    // Validate reasoning level + prefix hash compatibility.
    let snap_level = snap["reasoning_level"].as_str().unwrap_or("medium");
    let current_hash = golden_prefix_hash_for(db, &norm_level);
    let snap_hash = snap["prefix_hash"].as_str().unwrap_or("");
    if normalize_golden_level(snap_level) != norm_level
        || (!snap_hash.is_empty() && snap_hash != current_hash)
    {
        tracing::info!(
            cid = %cid,
            snap_level = %snap_level,
            cur_level = %norm_level,
            "conversation KV snapshot invalidated (prefix/reasoning changed); falling back to golden prefill"
        );
        db.kv_snapshot_delete(&key);
        return json!({"restored": false, "stale": true, "reason": "prefix hash or reasoning mismatch"});
    }

    // Validate model compatibility when the server reports model identity.
    let (model_alias, model_path) = fetch_model_identity(&root, &api_key, &extra_headers).await;
    let snap_alias = snap["model_alias"].as_str().unwrap_or("");
    let snap_path = snap["model_path"].as_str().unwrap_or("");
    if (!snap_alias.is_empty() && !model_alias.is_empty() && snap_alias != model_alias)
        || (!snap_path.is_empty() && !model_path.is_empty() && snap_path != model_path)
    {
        tracing::info!(
            cid = %cid,
            snap_model = %snap_alias,
            cur_model = %model_alias,
            "conversation KV snapshot invalidated (model changed); falling back to golden prefill"
        );
        db.kv_snapshot_delete(&key);
        return json!({"restored": false, "stale": true, "reason": "model mismatch"});
    }

    // Probe server slot support before issuing restore.
    let Some((_, has_save_path)) =
        probe_slot_support_opt(client, &root, &api_key, &extra_headers).await
    else {
        return json!({"restored": false, "skipped": true, "reason": "server /slots unavailable"});
    };
    if !has_save_path {
        return json!({"restored": false, "skipped": true, "reason": "no --slot-save-path"});
    }
    if slot_0_status(&root, &api_key, &extra_headers)
        .await
        .is_some_and(|(busy, _, _)| busy)
    {
        tracing::info!(cid = %cid, "slot 0 is busy processing; skipping conversation restore");
        return json!({"restored": false, "skipped": true, "busy": true, "reason": "slot 0 is busy"});
    }

    // 3. Restore the conversation's full KV state into slot 0.
    match slot_action(
        client,
        &root,
        0,
        "restore",
        &filename,
        &api_key,
        &extra_headers,
    )
    .await
    {
        Some(v) if v["n_restored"].as_u64().unwrap_or(0) > 0 => {
            let n_restored = v["n_restored"].as_u64().unwrap_or(0);
            let n_read = v["n_read"].as_i64().unwrap_or(0);
            let restore_ms = v["timings"]["restore_ms"].as_f64();
            *lock_unpoison(&GOLDEN_READY_STATE) = None;
            *lock_unpoison(&GOLDEN_READY_TASK_ID) = None;
            set_active_slot_conversation(&root, cid, n_restored);
            let post_slot = slot_0_status_detail(&root, &api_key, &extra_headers).await;
            if let Some(tid) = post_slot.as_ref().and_then(|s| s["id_task"].as_u64()) {
                set_active_slot_task_id(&root, cid, tid);
            }
            db.kv_snapshot_touch(&key, restore_ms);
            record_slot_event(
                "conv_restore",
                format!(
                    "ok cid={cid} file={filename} n_restored={n_restored} n_read={n_read} ms={:.1}",
                    restore_ms.unwrap_or(0.0)
                ),
            );
            tracing::info!(
                cid = %cid,
                filename = %filename,
                n_restored,
                n_read,
                restore_ms = restore_ms.unwrap_or(0.0),
                post_slot = ?post_slot,
                "conversation KV cache restored into slot 0"
            );
            json!({
                "restored": true,
                "already_warm": false,
                "n_restored": n_restored,
                "n_read": n_read,
                "restore_ms": restore_ms.unwrap_or(0.0),
                "filename": filename,
            })
        }
        other => {
            record_slot_event(
                "conv_restore",
                format!("FAIL cid={cid} file={filename} resp={other:?}"),
            );
            tracing::warn!(
                cid = %cid,
                filename = %filename,
                resp = ?other,
                "conversation KV snapshot restore failed; dropping stale DB entry"
            );
            db.kv_snapshot_delete(&key);
            json!({"restored": false, "error": "slot restore rejected"})
        }
    }
}

/// Delete a conversation's saved slot file + DB index + legacy bookkeeping
/// (conversation delete / transcript invalidate paths).
pub async fn clear_conversation_slots(db: &Database, cid: &str) {
    let Some(filename) = conv_slot_filename(cid) else {
        return;
    };
    let dir = slot_cache_dir(db);
    let _ = tokio::fs::remove_file(dir.join(filename)).await;
    if let Some(alt) = conv_slot_alt_filename(cid) {
        let _ = tokio::fs::remove_file(dir.join(alt)).await;
    }
    let _ = db.delete_setting(&format!("llama_conv_slot:{cid}"));
    db.kv_snapshot_delete(&conv_kv_key(cid));
    record_slot_event("clear_conv_slots", format!("cid={cid}"));
    if active_slot_conversation()
        .as_ref()
        .is_some_and(|(_, active_cid, _)| active_cid == cid)
    {
        clear_active_slot_conversation();
    }
}

/// Purge conversation KV snapshots older than `llama_kv_retention_days`
/// (default 14 days = 2 weeks) from Postgres `llama_kv_snapshots`, remove any
/// matching local `.bin` files (co-located deployments), and delete matching
/// legacy `llama_conv_slot:*` settings. Chat history/messages are untouched.
/// Golden prefill snapshots (`kind = 'golden'`) are never purged.
pub async fn purge_expired_kv_snapshots(db: &Database) -> usize {
    let retention_days = kv_retention_days(db);
    let cutoff = now_secs_f64() - (retention_days as f64) * 86400.0;
    let expired = db.kv_snapshot_purge_expired(cutoff);
    if expired.is_empty() {
        return 0;
    }
    let dir = slot_cache_dir(db);
    let count = expired.len();
    for (cid, filename) in expired {
        if !filename.is_empty() && !filename.contains(['/', '\\']) {
            let _ = tokio::fs::remove_file(dir.join(filename)).await;
        }
        if let Some(alt) = conv_slot_alt_filename(&cid) {
            let _ = tokio::fs::remove_file(dir.join(alt)).await;
        }
        if let Some(primary) = conv_slot_filename(&cid) {
            let _ = tokio::fs::remove_file(dir.join(primary)).await;
        }
        let _ = db.delete_setting(&format!("llama_conv_slot:{cid}"));
        if active_slot_conversation()
            .as_ref()
            .is_some_and(|(_, active_cid, _)| active_cid == &cid)
        {
            clear_active_slot_conversation();
        }
    }
    tracing::info!(
        purged = count,
        retention_days,
        "purged expired conversation KV cache snapshots"
    );
    count
}

#[allow(dead_code)]
async fn sweep_old_conv_files_async(dir: PathBuf, keep_cid: String) {
    let _ = tokio::task::spawn_blocking(move || sweep_old_conv_files(&dir, &keep_cid)).await;
}

#[allow(dead_code)]
fn sweep_old_conv_files(dir: &Path, keep_cid: &str) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let keep_name = conv_slot_filename(keep_cid);
    let mut files: Vec<(PathBuf, std::time::SystemTime)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            if !name.starts_with(CONV_SLOT_PREFIX) {
                return false;
            }
            if keep_name.as_deref() == Some(name) {
                return false;
            }
            true
        })
        .map(|p| {
            let mtime = p
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
            (p, mtime)
        })
        .collect();
    if files.len() <= CONV_SLOT_MAX_FILES {
        return;
    }
    // Newest first; keep CONV_SLOT_MAX_FILES (in addition to `keep_name`).
    files.sort_by_key(|a| std::cmp::Reverse(a.1));
    for (old, _) in files.into_iter().skip(CONV_SLOT_MAX_FILES) {
        let _ = std::fs::remove_file(old);
    }
}

/// Idle sweep (background tick, Tier 2): snapshot conversations that are
/// currently resident AND idle in a specific llama-server slot so their KV
/// state survives eviction and a restart can restore it. Bounded batch per
/// tick; all probes sleep-safe and best-effort.
pub async fn sweep_idle_conversation_slots(db: &Database, client: &reqwest::Client) {
    let Some(_guard) = BusyGuard::acquire(&IDLE_SWEEP_BUSY, false) else {
        return;
    };
    let saved = sweep_idle_conversation_slots_inner(db, client).await;
    if saved > 0 {
        tracing::info!(saved, "idle-swept conversation slot snapshots");
    }
}

async fn sweep_idle_conversation_slots_inner(db: &Database, client: &reqwest::Client) -> usize {
    let cfg = load_config_cached(db);
    if !slot_caching_enabled(db, &cfg) {
        return 0;
    }
    let dir = slot_cache_dir(db);
    let up = get_provider_upstream(&cfg);
    let root = root_url(up["base_url"].as_str().unwrap_or(""));
    if root.is_empty() {
        return 0;
    }
    let (api_key, extra_headers) = upstream_auth(&up);
    // Check sleep-safe /props first so the background sweep never wakes a
    // sleeping llama-server or hits /slots when slots are disabled.
    if let Some(props) = fetch_props_sleep_skip(&root, &api_key, &extra_headers).await {
        if props["is_sleeping"].as_bool() == Some(true)
            || props["endpoint_slots"].as_bool() == Some(false)
            || props["role"]
                .as_str()
                .map(|r| r.eq_ignore_ascii_case("router"))
                .unwrap_or(false)
        {
            return 0;
        }
    }
    let Some((sc, Some(arr))) = send_json_capped(
        &format!("{root}/slots"),
        reqwest::Method::GET,
        &api_key,
        &extra_headers,
        None,
        Duration::from_secs(2),
        2 * 1024 * 1024,
    )
    .await
    else {
        return 0;
    };
    if !(200..300).contains(&sc) {
        return 0;
    }
    let Some(items) = arr.as_array() else {
        return 0;
    };
    // Only snapshot conversations proven resident AND idle in an identified slot.
    let mut resident_idle: std::collections::BTreeMap<String, u32> =
        std::collections::BTreeMap::new();
    for item in items.iter() {
        if item["is_processing"].as_bool() == Some(true) {
            continue;
        }
        let Some(slot_id) = item["id"].as_u64().and_then(|id| u32::try_from(id).ok()) else {
            continue;
        };
        if let Some(cid) = item
            .get("chat_history")
            .and_then(|h| h.get("chat_id"))
            .and_then(|v| v.as_str())
            .filter(|s| conv_slot_filename(s).is_some())
        {
            resident_idle.entry(cid.to_string()).or_insert(slot_id);
        } else if slot_id == 0 {
            if let Some((active_root, active_cid, _)) = active_slot_conversation() {
                if active_root == root && conv_slot_filename(&active_cid).is_some() {
                    resident_idle.entry(active_cid).or_insert(0);
                }
            }
        }
    }
    if resident_idle.is_empty() {
        return 0;
    }
    // The /slots JSON does not reliably expose slot_save_path (see
    // probe_slot_support); use the authoritative save-action probe instead of
    // silently skipping every sweep on builds that omit the field.
    let has_save_path = probe_slot_save_action(client, &root, &api_key, &extra_headers)
        .await
        .unwrap_or(false);
    if !has_save_path {
        return 0;
    }
    if tokio::fs::create_dir_all(&dir).await.is_err() {
        return 0;
    }
    let cutoff = now_secs_f64() - SNAPSHOT_COOLDOWN_SECS;
    let mut saved = 0usize;
    let mut considered = 0usize;
    for conv in db.list_conversations("") {
        if saved >= IDLE_SWEEP_BATCH {
            break;
        }
        let Some(cid) = conv["id"].as_str() else {
            continue;
        };
        let Some(filename) = conv_slot_filename(cid) else {
            continue;
        };
        // CRITICAL (P0-06): only snapshot conversations proven resident & idle
        // in their own exact slot — never overwrite/save an unrelated slot.
        let Some(&slot_id) = resident_idle.get(cid) else {
            continue;
        };
        let updated = conv["updated_at"].as_f64().unwrap_or(0.0);
        if updated < cutoff {
            continue; // untouched for >cooldown — nothing new to snapshot
        }
        let meta = db
            .get_setting(&format!("llama_conv_slot:{cid}"))
            .unwrap_or(json!({}));
        if meta["ts"].as_f64().unwrap_or(0.0) > cutoff {
            continue; // already snapshotted recently
        }
        considered += 1;
        if considered > IDLE_SWEEP_BATCH * 3 {
            break;
        }
        let Some(transcript) = db
            .get_setting(&format!("live_transcript:{cid}"))
            .and_then(|v| v.as_array().cloned())
            .filter(|a| !a.is_empty())
        else {
            continue;
        };
        let bytes = serde_json::to_string(&transcript)
            .map(|s| s.len())
            .unwrap_or(0);
        if bytes < MIN_SNAPSHOT_BYTES {
            continue;
        }
        if let Some(v) = slot_action(
            client,
            &root,
            slot_id,
            "save",
            &filename,
            &api_key,
            &extra_headers,
        )
        .await
        {
            if v["n_saved"].as_u64().unwrap_or(0) > 0 {
                let _ = db.set_setting(
                    &format!("llama_conv_slot:{cid}"),
                    &json!({
                        "filename": filename,
                        "slot": slot_id,
                        "n_saved": v["n_saved"],
                        "ts": now_secs_f64(),
                    }),
                );
                sweep_old_conv_files_async(dir.clone(), cid.to_string()).await;
                saved += 1;
            }
        }
    }
    saved
}

/// Status payload fragment for the UI (/api/status + /api/config): current
/// settings, slot-cache dir state, and server capability probe results.
pub async fn slot_cache_status(db: &Database, client: &reqwest::Client) -> Value {
    let cfg = load_config_cached(db);
    let dir = slot_cache_dir(db);
    let enabled = slot_caching_enabled(db, &cfg);
    let up = get_provider_upstream(&cfg);
    let root = root_url(up["base_url"].as_str().unwrap_or(""));
    let mut server_slots: Option<usize> = None;
    let mut server_save_path = false;
    let mut probe_error: Option<String> = None;
    if enabled && !root.is_empty() {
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
