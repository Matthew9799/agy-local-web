//! Expiry purge and idle-slot sweeps. Split 1:1 from `conversations.rs` (v5.23.0).

use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::json;

use super::super::http::conv_slot_alt_filename;
use super::super::http::*;
use super::super::state::*;
use crate::config::load_config_cached;
use crate::db::Database;
use crate::providers::get_provider_upstream;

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
pub(super) async fn sweep_old_conv_files_async(dir: PathBuf, keep_cid: String) {
    let _ = tokio::task::spawn_blocking(move || sweep_old_conv_files(&dir, &keep_cid)).await;
}

#[allow(dead_code)]
pub(super) fn sweep_old_conv_files(dir: &Path, keep_cid: &str) {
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
    // Collect eligible DB candidates BEFORE hitting /props or /slots:
    // GET /slots is NOT sleep-idle-exempt in llama-server (it resets
    // --sleep-idle-seconds), so probing it when there is nothing to snapshot
    // keeps the model loaded indefinitely.
    let cutoff = now_secs_f64() - SNAPSHOT_COOLDOWN_SECS;
    let mut candidates: Vec<(String, String)> = Vec::new();
    for conv in db.list_conversations("") {
        let Some(cid) = conv["id"].as_str() else {
            continue;
        };
        let Some((filename, _prev_filename)) = next_conv_slot_filename(db, cid) else {
            continue;
        };
        let updated = conv["updated_at"].as_f64().unwrap_or(0.0);
        if updated < cutoff {
            continue; // untouched for >cooldown — nothing new to snapshot
        }
        let meta = db
            .get_setting(&format!("llama_conv_slot:{cid}"))
            .unwrap_or(json!({}));
        let saved_ts = meta["ts"].as_f64().unwrap_or(0.0);
        if saved_ts > cutoff || (saved_ts > 0.0 && saved_ts >= updated) {
            continue; // already snapshotted recently or since last update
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
        candidates.push((cid.to_string(), filename));
    }
    if candidates.is_empty() {
        return 0;
    }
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
    // Only touch save-action probe when at least one candidate is actually
    // resident and idle in an identified slot.
    let to_save: Vec<(String, String, u32)> = candidates
        .into_iter()
        .filter_map(|(cid, filename)| {
            let &slot_id = resident_idle.get(&cid)?;
            Some((cid, filename, slot_id))
        })
        .take(IDLE_SWEEP_BATCH * 3)
        .collect();
    if to_save.is_empty() {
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
    let mut saved = 0usize;
    for (cid, filename, slot_id) in to_save {
        if saved >= IDLE_SWEEP_BATCH {
            break;
        }
        // CRITICAL (P0-06): only snapshot conversations proven resident & idle
        // in their own exact slot — never overwrite/save an unrelated slot.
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
            let n_saved = v["n_saved"].as_u64().unwrap_or(0);
            if n_saved > 0 {
                let n_bytes = v["n_written"].as_i64().unwrap_or(0);
                let save_ms = v["timings"]["save_ms"].as_f64().unwrap_or(0.0);
                let norm_level = db
                    .get_conversation(&cid)
                    .and_then(|c| c["reasoning_level"].as_str().map(normalize_golden_level))
                    .unwrap_or_else(|| "medium".to_string());
                let (model_alias, model_path) =
                    super::super::golden::fetch_model_identity(&root, &api_key, &extra_headers)
                        .await;
                let prefix_hash = super::super::golden::golden_prefix_hash_for(db, &norm_level);
                let _ = db.kv_snapshot_upsert(&crate::db::KvSnapshotInput {
                    key: conv_kv_key(&cid),
                    kind: "conversation".to_string(),
                    conversation_id: cid.clone(),
                    filename: filename.clone(),
                    model_alias: model_alias.clone(),
                    model_path,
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
                sweep_old_conv_files_async(dir.clone(), cid).await;
                saved += 1;
            }
        }
    }
    saved
}
