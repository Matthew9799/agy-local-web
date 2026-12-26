//! Golden blocking gate. Split 1:1 from `golden.rs` (v5.22.0).

use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{json, Value};

use crate::config::load_config_cached;
use crate::db::Database;
use crate::providers::get_provider_upstream;

use super::super::http::*;
use super::super::state::*;
use super::bake::*;
use super::hash::*;
use super::prefill::*;

/// Blocking golden-prefill gate (v5.10.0): run the full bake/restore cycle
/// with live progress reporting so the UI can hold chat submission until the
/// golden slot is warm. Called from the turn-start path when
/// `llama_golden_blocking` is ON and the golden slot is not ready this run.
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
    let force_rebake = GOLDEN_FORCE_REBAKE.load(Ordering::SeqCst);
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
        GOLDEN_FORCE_RESTORE.store(false, Ordering::SeqCst);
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
                set_golden_ready(root, hash, &norm_level, n);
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
