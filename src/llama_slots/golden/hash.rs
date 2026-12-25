//! Golden prefix hash and staleness. Split 1:1 from `golden.rs` (v5.22.0).

use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::db::Database;

use super::super::http::*;
use super::super::state::*;

pub(crate) fn static_system_prefix_for(db: &Database, level: &str) -> String {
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
    h.update(b"\n--subagent-config--\n");
    let sub_cfg = json!({
        "native": db.get_setting("native_subagents_enabled").and_then(|v| v.as_bool()).unwrap_or(false),
        "orch_only": db.get_setting("subagents_orchestrator_only").and_then(|v| v.as_bool()).unwrap_or(false),
        "max_p": db.get_setting("subagents_max_parallel").and_then(|v| v.as_i64()).unwrap_or(2).clamp(0, 8),
        "serena_writes": db.get_setting("serena_allow_writes").and_then(|v| v.as_bool()).unwrap_or(false),
    });
    if let Ok(bytes) = serde_json::to_vec(&sub_cfg) {
        h.update(&bytes);
    }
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

pub(crate) fn stored_golden_hash_for(db: &Database, level: &str) -> String {
    db.get_setting(&golden_hash_setting_key_for(level))
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

pub(crate) fn stored_golden_hash(db: &Database) -> String {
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
pub(crate) async fn golden_bake_reasoning_opts(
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
pub(crate) fn apply_golden_bake_reasoning_opts(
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
pub(crate) async fn download_golden_slot_local(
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

pub(crate) async fn fetch_model_identity(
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
pub(crate) fn record_golden_baked_for(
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

pub(crate) fn known_golden_n_saved(db: &Database, root: &str, hash: &str, level: &str) -> u64 {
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
pub(crate) async fn slot_0_status_detail(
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
pub(crate) async fn slot_0_status(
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
pub(crate) async fn slot_0_needs_restore(
    root: &str,
    expected_n: u64,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> Option<bool> {
    slot_0_needs_restore_for_golden(root, "", expected_n, api_key, extra_headers).await
}

pub(crate) async fn slot_0_needs_restore_for_golden(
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
pub(crate) async fn slot_0_needs_restore_for_conv(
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
pub(crate) fn golden_file_known_for(db: &Database, level: &str) -> bool {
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
