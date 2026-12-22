//! Per-conversation slot snapshots: save/restore/clear, purge, and idle
//! sweeps. Split from `llama_slots.rs` (v5.19.0).

use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::config::load_config_cached;
use crate::db::Database;
use crate::providers::get_provider_upstream;
use crate::util::lock_unpoison;

use super::golden::*;
use super::http::conv_slot_alt_filename;
use super::http::*;
use super::state::*;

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
