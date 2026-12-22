//! Golden prefill: bake, ensure, and blocking restore of the static system
//! prompt slot. Split from `llama_slots.rs` (v5.19.0).

use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::config::load_config_cached;
use crate::db::Database;
use crate::providers::get_provider_upstream;

use super::http::*;
use super::state::*;

pub(super) fn static_system_prefix_for(db: &Database, level: &str) -> String {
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

pub(super) fn stored_golden_hash_for(db: &Database, level: &str) -> String {
    db.get_setting(&golden_hash_setting_key_for(level))
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

pub(super) fn stored_golden_hash(db: &Database) -> String {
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
pub(super) async fn golden_bake_reasoning_opts(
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
pub(super) fn apply_golden_bake_reasoning_opts(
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
pub(super) async fn download_golden_slot_local(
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

pub(super) async fn fetch_model_identity(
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
pub(super) fn record_golden_baked_for(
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

pub(super) fn known_golden_n_saved(db: &Database, root: &str, hash: &str, level: &str) -> u64 {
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
pub(super) async fn slot_0_status_detail(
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
pub(super) async fn slot_0_status(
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
pub(super) async fn slot_0_needs_restore(
    root: &str,
    expected_n: u64,
    api_key: &str,
    extra_headers: &std::collections::BTreeMap<String, String>,
) -> Option<bool> {
    slot_0_needs_restore_for_golden(root, "", expected_n, api_key, extra_headers).await
}

pub(super) async fn slot_0_needs_restore_for_golden(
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
pub(super) async fn slot_0_needs_restore_for_conv(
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
pub(super) fn golden_file_known_for(db: &Database, level: &str) -> bool {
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
