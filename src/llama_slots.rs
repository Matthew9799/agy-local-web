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
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::config::load_config_cached;
use crate::db::Database;
use crate::providers::get_provider_upstream;

/// Setting key toggling the whole feature (Settings UI checkbox).
pub const SETTING_KEY: &str = "llama_slot_caching";

/// Setting key: bake/restore the static system prompt into a "golden" saved
/// slot so the first turn of every conversation starts pre-warmed (Tier 1).
pub const SETTING_KEY_GOLDEN: &str = "llama_golden_prefill";

/// Setting key: MiB reserved for the server's `-cram` host-RAM prompt cache.
/// Consumed by the win engine launcher (agy-local-win owns the llama-server
/// process); surfaced here so both repos share one contract.
pub const SETTING_KEY_CRAM_MIB: &str = "llama_cram_mib";

/// Directory (inside the data dir) holding saved-slot state files. The
/// managed llama-server must be launched with `--slot-save-path <this dir>`.
pub const SLOT_CACHE_SUBDIR: &str = "slot_cache";

/// Server-side filename of the baked golden system-prompt slot (Tier 1).
pub const GOLDEN_SLOT_FILENAME: &str = "agy_golden_system.bin";

/// Server-side filename prefix for per-conversation snapshots (Tier 2).
pub const CONV_SLOT_PREFIX: &str = "agy_conv_";

/// Max saved-slot files kept per conversation (older ones are swept).
const CONV_SLOT_MAX_FILES: usize = 4;

/// How many conversation snapshots one idle sweep may write.
const IDLE_SWEEP_BATCH: usize = 3;

/// Minimum transcript bytes before a conversation snapshot is worth saving.
const MIN_SNAPSHOT_BYTES: usize = 400;

/// Skip conversations snapshotted more recently than this (seconds).
const SNAPSHOT_COOLDOWN_SECS: f64 = 600.0;

/// In-flight guard for the turn-start golden restore (one at a time).
static GOLDEN_RESTORE_BUSY: AtomicBool = AtomicBool::new(false);

/// Serialized guard for the idle sweep loop (one sweep at a time).
static IDLE_SWEEP_BUSY: AtomicBool = AtomicBool::new(false);

/// Per-process marker: the golden slot has been baked/restored this run, so
/// the turn-start hook can skip all probing entirely.
static GOLDEN_READY_THIS_RUN: AtomicBool = AtomicBool::new(false);

/// True when the golden slot is already warm in this process (baked or
/// restored) — cheap gate checked on every turn start.
pub fn golden_ready_this_run() -> bool {
    GOLDEN_READY_THIS_RUN.load(Ordering::SeqCst)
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

fn conv_slot_filename(cid: &str) -> String {
    format!("{CONV_SLOT_PREFIX}{cid}.bin")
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

/// Probe the server's slot-management surface. Returns
/// `(n_slots, slot_save_path_configured)` when `/slots` answers, else None.
async fn probe_slot_support(client: &reqwest::Client, root: &str) -> Option<(usize, bool)> {
    let resp = client
        .get(format!("{root}/slots"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let arr: Value = resp.json().await.ok()?;
    let items = arr.as_array()?;
    if items.is_empty() {
        return None;
    }
    let has_save_path = items
        .iter()
        .any(|s| !s["slot_save_path"].as_str().unwrap_or("").trim().is_empty());
    Some((items.len(), has_save_path))
}

/// POST /slots/{id}?action=<save|restore|erase> with the documented body.
async fn slot_action(
    client: &reqwest::Client,
    root: &str,
    slot_id: u32,
    action: &str,
    filename: &str,
) -> Option<Value> {
    let url = format!("{root}/slots/{slot_id}?action={action}");
    let mut req = client.post(&url).timeout(Duration::from_secs(60));
    if !filename.is_empty() {
        req = req.json(&json!({"filename": filename}));
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

/// The static, conversation-independent prefix of the system prompt: the
/// identity line plus any globally-static sections. Deliberately excludes
/// per-conversation content (resume note, reflection notes, mandatory-notes
/// block, workspace) so the baked prefix stays valid for every conversation
/// of this deployment. The first real turn still prefix-matches against it
/// and only evaluates the per-conversation tail + the user message.
fn static_system_prefix(db: &Database) -> String {
    let mut sections =
        vec!["You are Antigravity, an autonomous coding and operations agent.".to_string()];
    if let Some(pid) = db
        .get_setting("default_persona_id")
        .and_then(|v| v.as_str().map(str::to_string))
        .filter(|s| !s.trim().is_empty())
    {
        if let Some(p) = db.get_persona(&pid) {
            if let Some(sp) = p["instructions"]
                .as_str()
                .or_else(|| p["system_prompt"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                sections.push(sp.to_string());
            }
        }
    }
    sections.join("\n\n")
}

/// Tier 1 (bake): warm slot 0 with the static system prefix via one minimal
/// completion (max_tokens=1, cache_prompt=true), then persist the slot KV to
/// `<slot-cache-dir>/agy_golden_system.bin`. Idempotent; safe to re-run.
pub async fn bake_golden_slot(db: &Database, client: &reqwest::Client) -> Value {
    let cfg = load_config_cached(db);
    if !slot_caching_enabled(db, &cfg) || !golden_enabled(db) {
        return json!({"ok": false, "skipped": true});
    }
    let dir = slot_cache_dir(db);
    if std::fs::create_dir_all(&dir).is_err() {
        return json!({"ok": false, "error": "slot cache dir unavailable"});
    }
    let up = get_provider_upstream(&cfg);
    let root = root_url(up["base_url"].as_str().unwrap_or(""));
    if root.is_empty() {
        return json!({"ok": false, "skipped": true});
    }
    let Some((_, has_save_path)) = probe_slot_support(client, &root).await else {
        return json!({"ok": false, "skipped": true, "reason": "server /slots endpoint unavailable"});
    };
    if !has_save_path {
        return json!({
            "ok": false,
            "skipped": true,
            "reason": "llama-server was not started with --slot-save-path; golden prefill unavailable"
        });
    }
    let prefix = static_system_prefix(db);
    if prefix.trim().is_empty() {
        return json!({"ok": false, "skipped": true});
    }
    let base = up["base_url"].as_str().unwrap_or("").trim_end_matches('/');
    let mut body = json!({
        "model": up["model"].as_str().unwrap_or("auto"),
        "messages": [{"role": "system", "content": prefix}],
        "max_tokens": 1,
        "cache_prompt": true,
        "stream": false,
    });
    if let Some(m) = up["model"]
        .as_str()
        .filter(|s| !s.is_empty() && *s != "auto")
    {
        body["model"] = json!(m);
    }
    let mut req = client.post(format!("{base}/chat/completions")).json(&body);
    let ak = up["api_key"].as_str().unwrap_or("");
    if !ak.is_empty() && ak != "none" {
        req = req.bearer_auth(ak);
    }
    let warmed = tokio::time::timeout(Duration::from_secs(300), req.send()).await;
    let Ok(Ok(resp)) = warmed else {
        return json!({"ok": false, "error": "warm prefill request failed or timed out"});
    };
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        return json!({"ok": false, "error": format!("warm prefill HTTP {code}")});
    }
    match slot_action(client, &root, 0, "save", GOLDEN_SLOT_FILENAME).await {
        Some(v) if v["n_saved"].as_u64().unwrap_or(0) > 0 => {
            GOLDEN_READY_THIS_RUN.store(true, Ordering::SeqCst);
            let _ = db.set_setting(
                "llama_golden_last_saved",
                &json!({
                    "filename": GOLDEN_SLOT_FILENAME,
                    "n_saved": v["n_saved"],
                    "ts": now_secs_f64(),
                }),
            );
            tracing::info!(
                n_saved = v["n_saved"].as_u64().unwrap_or(0),
                "golden system-prompt slot baked to disk"
            );
            json!({"ok": true, "n_saved": v["n_saved"], "filename": GOLDEN_SLOT_FILENAME})
        }
        _ => json!({"ok": false, "error": "slot save rejected by server"}),
    }
}

/// Turn-start hook (Tier 1): make sure the golden static prefix is warm in
/// slot 0 — restore the baked file after a server restart, or bake it on the
/// very first run. Best-effort and non-blocking: any failure degrades
/// silently to the normal first-prefill path.
pub async fn ensure_golden_prefill(db: &Database, client: &reqwest::Client) {
    if golden_ready_this_run() {
        return;
    }
    if GOLDEN_RESTORE_BUSY
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let result = ensure_golden_prefill_inner(db, client).await;
    GOLDEN_RESTORE_BUSY.store(false, Ordering::SeqCst);
    match result {
        Some(v) => tracing::info!(
            n_restored = v["n_restored"].as_u64().unwrap_or(0),
            "golden system-prompt slot ready (instant startup prefill)"
        ),
        None => tracing::debug!("golden prefill skipped or unavailable"),
    }
}

async fn ensure_golden_prefill_inner(db: &Database, client: &reqwest::Client) -> Option<Value> {
    let cfg = load_config_cached(db);
    if !slot_caching_enabled(db, &cfg) || !golden_enabled(db) {
        return None;
    }
    let dir = slot_cache_dir(db);
    let up = get_provider_upstream(&cfg);
    let root = root_url(up["base_url"].as_str().unwrap_or(""));
    if root.is_empty() {
        return None;
    }
    let (_, has_save_path) = probe_slot_support(client, &root).await?;
    if !has_save_path {
        return None;
    }
    let golden_path = dir.join(GOLDEN_SLOT_FILENAME);
    if !golden_path.is_file() {
        // First run (or the file was deleted): bake it now.
        let baked = bake_golden_slot(db, client).await;
        return if baked["ok"].as_bool().unwrap_or(false) {
            Some(baked)
        } else {
            None
        };
    }
    // File exists: restore into slot 0 so this boot's first request hits a
    // warm KV prefix instead of re-prefilling the static prompt.
    let restored = slot_action(client, &root, 0, "restore", GOLDEN_SLOT_FILENAME).await?;
    let n = restored["n_restored"].as_u64().unwrap_or(0);
    if n > 0 {
        GOLDEN_READY_THIS_RUN.store(true, Ordering::SeqCst);
    }
    (n > 0).then_some(restored)
}

/// Save a conversation's hot KV state into its own slot file (Tier 2). The
/// caller passes the slot the conversation currently occupies (learned from
/// the /slots view); the file is written under the slot-cache dir.
pub async fn save_conversation_slot(
    db: &Database,
    client: &reqwest::Client,
    cid: &str,
    slot_id: u32,
) -> Value {
    let cfg = load_config_cached(db);
    if !slot_caching_enabled(db, &cfg) || cid.is_empty() {
        return json!({"ok": false, "skipped": true});
    }
    let dir = slot_cache_dir(db);
    if std::fs::create_dir_all(&dir).is_err() {
        return json!({"ok": false, "error": "slot cache dir unavailable"});
    }
    let up = get_provider_upstream(&cfg);
    let root = root_url(up["base_url"].as_str().unwrap_or(""));
    if root.is_empty() {
        return json!({"ok": false, "skipped": true});
    }
    let Some((n_slots, has_save_path)) = probe_slot_support(client, &root).await else {
        return json!({"ok": false, "skipped": true});
    };
    if !has_save_path {
        return json!({"ok": false, "skipped": true, "reason": "no --slot-save-path"});
    }
    let slot_id = slot_id.min(n_slots.saturating_sub(1) as u32);
    let filename = conv_slot_filename(cid);
    match slot_action(client, &root, slot_id, "save", &filename).await {
        Some(v) if v["n_saved"].as_u64().unwrap_or(0) > 0 => {
            let _ = db.set_setting(
                &format!("llama_conv_slot:{cid}"),
                &json!({
                    "filename": filename,
                    "slot": slot_id,
                    "n_saved": v["n_saved"],
                    "ts": now_secs_f64(),
                }),
            );
            json!({"ok": true, "n_saved": v["n_saved"], "filename": filename})
        }
        _ => json!({"ok": false, "error": "slot save rejected"}),
    }
}

/// Delete a conversation's saved slot file + bookkeeping (conversation
/// delete / transcript invalidate paths) and sweep old snapshots past the
/// retention cap.
pub async fn clear_conversation_slots(db: &Database, cid: &str) {
    let dir = slot_cache_dir(db);
    let _ = std::fs::remove_file(dir.join(conv_slot_filename(cid)));
    let _ = db.delete_setting(&format!("llama_conv_slot:{cid}"));
    sweep_old_conv_files(&dir, cid);
}

fn sweep_old_conv_files(dir: &Path, keep_cid: &str) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with(CONV_SLOT_PREFIX))
                .unwrap_or(false)
        })
        .collect();
    if files.len() <= CONV_SLOT_MAX_FILES {
        return;
    }
    files.sort();
    let keep_name = conv_slot_filename(keep_cid);
    let mut removed = 0usize;
    let cap = CONV_SLOT_MAX_FILES.saturating_sub(1);
    files.retain(|p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == keep_name || removed < cap {
            true
        } else {
            removed += 1;
            false
        }
    });
    for old in files.into_iter().skip(cap.max(1)) {
        let _ = std::fs::remove_file(old);
    }
}

/// Idle sweep (background tick, Tier 2): snapshot conversations that were
/// touched recently but are NOT currently resident in the server's slots, so
/// their KV state survives eviction and a restart can restore it. Bounded
/// batch per tick; all probes best-effort.
pub async fn sweep_idle_conversation_slots(db: &Database, client: &reqwest::Client) {
    if IDLE_SWEEP_BUSY
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let saved = sweep_idle_conversation_slots_inner(db, client).await;
    IDLE_SWEEP_BUSY.store(false, Ordering::SeqCst);
    if saved > 0 {
        tracing::info!(saved, "idle-swept conversation slot snapshots");
    }
}

async fn sweep_idle_conversation_slots_inner(db: &Database, client: &reqwest::Client) -> usize {
    let cfg = load_config_cached(db);
    if !slot_caching_enabled(db, &cfg) {
        return 0;
    }
    let _dir = slot_cache_dir(db);
    let up = get_provider_upstream(&cfg);
    let root = root_url(up["base_url"].as_str().unwrap_or(""));
    if root.is_empty() {
        return 0;
    }
    let Ok(resp) = client
        .get(format!("{root}/slots"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
    else {
        return 0;
    };
    if !resp.status().is_success() {
        return 0;
    }
    let Ok(arr) = resp.json::<Value>().await else {
        return 0;
    };
    let Some(items) = arr.as_array() else {
        return 0;
    };
    let has_save_path = items
        .iter()
        .any(|s| !s["slot_save_path"].as_str().unwrap_or("").trim().is_empty());
    if !has_save_path {
        return 0;
    }
    let n_slots = items.len();
    // Conversations currently resident in a slot: skip them (their KV is hot).
    let mut resident: Vec<String> = Vec::new();
    for item in items.iter() {
        if let Some(cid) = item
            .get("chat_history")
            .and_then(|h| h.get("chat_id"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            resident.push(cid.to_string());
        }
    }
    let cutoff = now_secs_f64() - SNAPSHOT_COOLDOWN_SECS;
    let mut saved = 0usize;
    let mut considered = 0usize;
    // Prefer an idle slot (last one) for snapshots; slot 0 stays golden.
    let snap_slot = 1u32.min(n_slots.saturating_sub(1) as u32);
    for conv in db.list_conversations("") {
        if saved >= IDLE_SWEEP_BATCH {
            break;
        }
        let Some(cid) = conv["id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if resident.iter().any(|c| c == cid) {
            continue;
        }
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
        let filename = conv_slot_filename(cid);
        if let Some(v) = slot_action(client, &root, snap_slot, "save", &filename).await {
            if v["n_saved"].as_u64().unwrap_or(0) > 0 {
                let _ = db.set_setting(
                    &format!("llama_conv_slot:{cid}"),
                    &json!({
                        "filename": filename,
                        "slot": snap_slot,
                        "n_saved": v["n_saved"],
                        "ts": now_secs_f64(),
                    }),
                );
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
        match probe_slot_support(client, &root).await {
            Some((n, sp)) => {
                server_slots = Some(n);
                server_save_path = sp;
            }
            None => probe_error = Some("unreachable or /slots unavailable".to_string()),
        }
    }
    let golden_file = dir.join(GOLDEN_SLOT_FILENAME);
    let conv_files = std::fs::read_dir(&dir)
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
    json!({
        "enabled": enabled,
        "golden_enabled": golden_enabled(db),
        "cram_mib": db.get_setting(SETTING_KEY_CRAM_MIB).and_then(|v| v.as_i64()).unwrap_or(4096),
        "slot_cache_dir": dir.to_string_lossy(),
        "golden_file_present": golden_file.is_file(),
        "golden_ready_this_run": golden_ready_this_run(),
        "conv_snapshots": conv_files,
        "server_slots": server_slots,
        "server_slot_save_path": server_save_path,
        "probe_error": probe_error,
    })
}
