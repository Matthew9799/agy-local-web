//! Golden prefill ensure. Split 1:1 from `golden.rs` (v5.22.0).

use std::sync::atomic::Ordering;

use serde_json::Value;

use crate::config::load_config_cached;
use crate::db::Database;
use crate::providers::get_provider_upstream;

use super::super::http::*;
use super::super::state::*;
use super::bake::*;
use super::hash::*;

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
        if slot_0_needs_restore_for_golden(&root, &hash, expected_n, &api_key, &extra_headers).await
            != Some(true)
        {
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
    let stale = golden_stale_for(db, &norm_level);
    let force_rebake = GOLDEN_FORCE_REBAKE.load(Ordering::SeqCst);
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
        GOLDEN_FORCE_RESTORE.store(false, Ordering::SeqCst);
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
                set_golden_ready(root, hash, &norm_level, n);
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
        GOLDEN_FORCE_REBAKE.store(false, Ordering::SeqCst);
        Some(baked)
    } else {
        None
    }
}

/// How long the blocking path waits for the engine's slot endpoint to come
/// online before giving up (the UI keeps the chat unlocked after this so the
/// user is never hard-wedged by a dead engine).
pub(crate) const BLOCKING_HEALTH_WAIT_SECS: u64 = 90;
