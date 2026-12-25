//! Golden slot bake. Split 1:1 from `golden.rs` (v5.22.0).

use std::time::Duration;

use serde_json::{json, Value};

use crate::config::load_config_cached;
use crate::db::Database;
use crate::providers::get_provider_upstream;

use super::super::http::*;
use super::super::state::*;
use super::hash::*;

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

    // Discover enabled MCP tools BEFORE building the golden prefix so `prefix`
    // resolves MCP capability modules (`find_symbol`, `web_search`, etc.) by
    // exact advertised tool names — identical to runtime `request.rs` (`[KV-BUG-4]`).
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
    let mcp_tool_names: Vec<String> = mcp_tools.iter().map(|t| t.exposed_name.clone()).collect();
    let prefix = crate::agent::build_golden_system_prompt_with_mcp(db, Some(&mcp_tool_names));
    if prefix.trim().is_empty() {
        return json!({"ok": false, "skipped": true});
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
