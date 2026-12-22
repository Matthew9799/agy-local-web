//! HTTP helpers for llama-server slot actions. Split from `llama_slots.rs`
//! (v5.19.0).

use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::config::load_config_cached;
use crate::db::Database;
use crate::providers::get_provider_upstream;
use crate::util::json_string_map;

use super::golden::slot_0_status_detail;
use super::state::*;

pub(super) fn now_secs_f64() -> f64 {
    UNIX_EPOCH.elapsed().map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn data_dir(db: &Database) -> PathBuf {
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

pub(super) fn conv_slot_filename(cid: &str) -> Option<String> {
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

pub(super) fn conv_slot_alt_filename(cid: &str) -> Option<String> {
    let _ = conv_slot_filename(cid)?;
    Some(format!("{CONV_SLOT_PREFIX}{cid}.alt.bin"))
}

/// Choose the A/B alternating target filename opposite the currently committed
/// Postgres snapshot so a failed `n_saved: 0, n_written: 92` write never
/// overwrites or corrupts the last valid snapshot file on disk.
pub(super) fn next_conv_slot_filename(db: &Database, cid: &str) -> Option<(String, String)> {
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

pub(super) fn root_url(base_url: &str) -> String {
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

pub(super) fn golden_enabled(db: &Database) -> bool {
    db.get_setting(SETTING_KEY_GOLDEN)
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// Tri-state result of probing the server's slot surface, so the blocking
/// startup gate can tell "server still loading" (keep waiting) apart from
/// "server answered but has no /slots route" (fail fast — it never will have
/// one, e.g. a mock endpoint or a slot-less llama build).
#[derive(Debug)]
pub(super) enum SlotProbe {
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
pub(super) fn authed_req(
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

pub(super) async fn send_json_capped(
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

pub(super) fn upstream_auth(up: &Value) -> (String, std::collections::BTreeMap<String, String>) {
    (
        up["api_key"].as_str().unwrap_or("").to_string(),
        json_string_map(&up["extra_headers"]),
    )
}

pub(super) async fn fetch_props_sleep_skip(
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
pub(super) async fn probe_slot_support(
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
pub(super) async fn probe_slot_support_opt(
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
pub(super) async fn probe_slot_save_action(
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
pub(super) async fn slot_action(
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
