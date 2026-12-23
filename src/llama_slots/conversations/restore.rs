//! Restore and clear conversation KV snapshots. Split 1:1 from `conversations.rs` (v5.23.0).

use serde_json::{json, Value};

use crate::config::load_config_cached;
use crate::db::Database;
use crate::providers::get_provider_upstream;
use crate::util::lock_unpoison;

use super::super::golden::*;
use super::super::http::conv_slot_alt_filename;
use super::super::http::*;
use super::super::state::*;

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
