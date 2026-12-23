//! Save conversation KV snapshots. Split 1:1 from `conversations.rs` (v5.23.0).

use serde_json::{json, Value};

use super::super::golden::*;
use super::super::http::*;
use super::super::state::*;
use crate::config::load_config_cached;
use crate::db::Database;
use crate::providers::get_provider_upstream;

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
