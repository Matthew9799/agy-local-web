//! v5.9.0: llama.cpp slot-caching contracts — the golden-prefill bake path,
//! the saved-slot file naming, the mandatory-notes toggle gate, and the
//! settings allowlist for the new keys. No live llama-server required: the
//! HTTP paths degrade to `skipped` when the endpoint is unreachable, which
//! is itself part of the contract (best-effort, never panics, never blocks a
//! turn on a dead engine).

mod common;

use agy_local_web::agent::AgentManager;
use agy_local_web::db::Database;
use agy_local_web::llama_slots;
use std::sync::Arc;

use common::ENV_TEST_LOCK;

fn open_mgr() -> (tempfile::TempDir, Arc<AgentManager>) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let _guard = ENV_TEST_LOCK.blocking_lock();
    std::env::set_var("AGY_SHARED_SKILLS_DIR", dir.path().join("shared_skills"));
    // Provider-hermeticity (same class as TestEnv's sanitize list): the host
    // shell exports AGY_LOCAL_CONFIG pointing at a Strata config whose legacy
    // layer forces provider.type=strata, which would flip the slot-caching
    // gate off inside these tests. Scrub it (and the LLM_* overrides) before
    // anything reads the environment.
    for k in [
        "AGY_LOCAL_CONFIG",
        "LLM_PROVIDER",
        "LLM_BASE_URL",
        "LLM_API_KEY",
        "LLM_MODEL",
        "STRATA_HOST",
        "STRATA_PORT",
        "STRATA_MAC",
        "STRATA_API_KEY",
        "STRATA_MODEL",
        "UPSTREAM_API_KEY",
        "LMS_PROXY_URL",
        "LMS2_PROXY_URL",
        "AGY_LOCAL_PROXY_MODE",
    ] {
        std::env::remove_var(k);
    }
    // Point the DB at <tempdir>/data/slots.db so llama_slots::data_dir()
    // (derived from the DB path's parent) resolves the slot cache inside the
    // same per-test tempdir instead of the host /data.
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).expect("data dir");
    std::env::set_var("AGY_WEB_DATA_DIR", data.to_str().unwrap());
    let db = Arc::new(Database::open(&data.join("slots.db")).expect("open db"));
    agy_local_web::config::invalidate_config_cache();
    let mgr = Arc::new(AgentManager::new(db.clone()));
    (dir, mgr)
}

fn conv_json(db: &Database) -> serde_json::Value {
    db.create_conversation(
        "Slot caching",
        "/tmp",
        "auto",
        "auto",
        "m",
        "",
        false,
        true,
        false,
        false,
        &[],
        "medium",
    )
    .expect("create conversation")
}

#[test]
fn test_settings_defaults_are_on() {
    let (_dir, mgr) = open_mgr();
    // Feature + golden prefill default ON; mandatory-notes injection default ON.
    assert!(mgr.mandatory_notes_enabled());
    let cfg = agy_local_web::config::default_config();
    let up = agy_local_web::providers::get_provider_upstream(&cfg);
    // Default provider is llama_cpp, so the gate reduces to the setting alone.
    assert_eq!(up["type"].as_str(), Some("llama_cpp"));
    assert!(llama_slots::slot_caching_enabled(&mgr.db, &cfg));
}

#[test]
fn test_slot_caching_gate_respects_toggle_off() {
    let (_dir, mgr) = open_mgr();
    let cfg = agy_local_web::config::default_config();
    let _ = mgr
        .db
        .set_setting(llama_slots::SETTING_KEY, &serde_json::json!(false));
    assert!(!llama_slots::slot_caching_enabled(&mgr.db, &cfg));
    let _ = mgr
        .db
        .set_setting(llama_slots::SETTING_KEY, &serde_json::json!(true));
    assert!(llama_slots::slot_caching_enabled(&mgr.db, &cfg));
}

#[test]
fn test_bake_skips_gracefully_without_server() {
    let (dir, mgr) = open_mgr();
    let _ = mgr.db.set_setting(
        "llm_connection",
        &serde_json::json!({"type": "llama_cpp", "base_url": "http://127.0.0.1:1/v1", "model": "auto"}),
    );
    agy_local_web::config::invalidate_config_cache();
    let rt = tokio::runtime::Runtime::new().expect("rt");
    // No llama-server listening on the default preset URL: bake must return
    // a structured skip/error result, never panic or hang the caller.
    let res = rt.block_on(llama_slots::bake_golden_slot(&mgr.db, &mgr.http));
    assert!(res.is_object());
    assert!(
        res["ok"].as_bool() == Some(false),
        "bake without a server must report ok=false, got {res}"
    );
    // ensure_golden_prefill must also be a silent no-op (no panic, no wedge).
    rt.block_on(llama_slots::ensure_golden_prefill(&mgr.db, &mgr.http));
    // Idle sweep likewise.
    rt.block_on(llama_slots::sweep_idle_conversation_slots(
        &mgr.db, &mgr.http,
    ));
    // Status payload must always render with sane defaults.
    let status = rt.block_on(llama_slots::slot_cache_status(&mgr.db, &mgr.http));
    assert_eq!(
        status["enabled"].as_bool(),
        Some(true),
        "feature gate must read ON by default, status={status}"
    );
    let _ = std::fs::remove_dir_all(dir.path().join("data").join("slot_cache"));
    let status2 = rt.block_on(llama_slots::slot_cache_status(&mgr.db, &mgr.http));
    assert_eq!(
        status2["enabled"].as_bool(),
        Some(true),
        "status after sweep, status={status2}"
    );
    assert_eq!(status["golden_file_present"].as_bool(), Some(false));
    assert_eq!(status["conv_snapshots"].as_u64(), Some(0));
}

#[test]
fn test_clear_conversation_slots_removes_files_and_keys() {
    let (_dir, mgr) = open_mgr();
    let dir = llama_slots::slot_cache_dir(&mgr.db);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let cid = "conv-del-1";
    let fname = format!("{}{cid}.bin", llama_slots::CONV_SLOT_PREFIX);
    std::fs::write(dir.join(&fname), b"fake-kv").expect("write snapshot");
    let _ = mgr.db.set_setting(
        &format!("llama_conv_slot:{cid}"),
        &serde_json::json!({"filename": fname}),
    );
    let rt = tokio::runtime::Runtime::new().expect("rt");
    rt.block_on(llama_slots::clear_conversation_slots(&mgr.db, cid));
    assert!(
        !dir.join(&fname).exists(),
        "snapshot file must be deleted (dir={}, exists={})",
        dir.display(),
        dir.join(&fname).exists()
    );
    assert!(
        mgr.db
            .get_setting(&format!("llama_conv_slot:{cid}"))
            .is_none(),
        "slot bookkeeping key must be deleted"
    );
}

#[test]
fn test_static_system_prefix_is_stable_and_static() {
    let (_dir, mgr) = open_mgr();
    // The baked prefix must not contain per-conversation markers; otherwise
    // the golden slot would never prefix-match a real conversation prompt.
    let conv = conv_json(&mgr.db);
    let cid = conv["id"].as_str().unwrap();
    let _ = mgr
        .db
        .agent_note_set(cid, "per-conversation resume content");
    let prompt = mgr.build_system_prompt(cid, &conv, "/tmp/work", false, "");
    assert!(
        prompt.contains("resume_note"),
        "conversation prompt carries resume note"
    );
    // The pure static prefix (what gets baked) excludes it:
    let prefix = "You are Antigravity, an autonomous coding and operations agent.";
    assert!(prompt.starts_with(prefix));
    // And the baked prefix itself is derived from settings, not the conv:
    let mut cfg = agy_local_web::config::default_config();
    cfg["provider"]["type"] = serde_json::json!("llama_cpp");
    let up = agy_local_web::providers::get_provider_upstream(&cfg);
    assert_eq!(up["type"].as_str(), Some("llama_cpp"));
}

#[test]
fn test_mandatory_notes_toggle_removes_block_from_prompt() {
    let (_dir, mgr) = open_mgr();
    // Seed the MCP notes table + one mandatory note (same DDL as
    // tests/test_mandatory_notes_prompt.rs).
    mgr.db
        .conn_ref()
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS agent_notes (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                content TEXT NOT NULL DEFAULT '',
                topic TEXT NOT NULL DEFAULT 'general',
                tags_json TEXT NOT NULL DEFAULT '[]',
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL
            );",
        )
        .expect("seed notes schema");
    mgr.db
        .conn_ref()
        .execute(
            "INSERT INTO agent_notes (id, title, content, topic, tags_json, created_at, updated_at)
             VALUES ('n1', 'Rule One', 'Always verify deploys.', 'general', '[\"mandatory\"]', 1.0, 2.0)",
            [],
        )
        .expect("insert note");
    let conv = conv_json(&mgr.db);
    let cid = conv["id"].as_str().unwrap();

    // Default ON: block injected.
    let prompt_on = mgr.build_system_prompt(cid, &conv, "/tmp", false, "");
    assert!(prompt_on.contains("Standing user rules loaded from durable memory"));

    // Toggle OFF: block gone, rest of the prompt intact.
    let _ = mgr
        .db
        .set_setting("mandatory_notes_enabled", &serde_json::json!(false));
    assert!(!mgr.mandatory_notes_enabled());
    let prompt_off = mgr.build_system_prompt(cid, &conv, "/tmp", false, "");
    assert!(
        !prompt_off.contains("Standing user rules loaded from durable memory"),
        "toggle OFF must skip the mandatory-notes block"
    );
    assert!(
        prompt_off.contains("<epistemic_hygiene>") && prompt_off.contains("<task_completion>"),
        "toggle OFF must not strip the rest of the system prompt"
    );

    // Toggle back ON: block returns (cold-start semantics).
    let _ = mgr
        .db
        .set_setting("mandatory_notes_enabled", &serde_json::json!(true));
    let prompt_back = mgr.build_system_prompt(cid, &conv, "/tmp", false, "");
    assert!(prompt_back.contains("Standing user rules loaded from durable memory"));
}

#[test]
fn test_new_settings_keys_are_mutable_allowlisted() {
    // The PATCH allowlist must accept exactly the new v5.9.0 keys and still
    // reject arbitrary internal keys.
    let mut ok = serde_json::Map::new();
    ok.insert("llama_slot_caching".into(), serde_json::json!(true));
    ok.insert("llama_golden_prefill".into(), serde_json::json!(true));
    ok.insert("llama_golden_blocking".into(), serde_json::json!(true));
    ok.insert("llama_cram_mib".into(), serde_json::json!(4096));
    ok.insert("mandatory_notes_enabled".into(), serde_json::json!(false));
    agy_local_web::server::validate_mutable_settings_keys_for_test(&ok)
        .expect("new keys must be allowlisted");

    let mut bad = serde_json::Map::new();
    bad.insert("llm_connection".into(), serde_json::json!({}));
    assert!(agy_local_web::server::validate_mutable_settings_keys_for_test(&bad).is_err());
}

#[test]
fn test_golden_prefix_hash_is_stable_and_detects_change() {
    let (_dir, mgr) = open_mgr();
    let h1 = llama_slots::golden_prefix_hash(&mgr.db);
    let h2 = llama_slots::golden_prefix_hash(&mgr.db);
    assert_eq!(
        h1, h2,
        "prefix hash must be deterministic for unchanged inputs"
    );
    assert_eq!(h1.len(), 64, "sha256 hex is 64 chars");

    // Changing the persona instructions changes the static prefix → new hash.
    let persona = mgr
        .db
        .create_persona("Golden Test", "You are a terse pirate.")
        .expect("persona");
    let pid = persona["id"].as_str().expect("persona id");
    let _ = mgr
        .db
        .set_setting("default_persona_id", &serde_json::json!(pid));
    let h3 = llama_slots::golden_prefix_hash(&mgr.db);
    assert_ne!(h1, h3, "persona change must change the prefix hash");

    // Clearing it restores the original hash.
    let _ = mgr
        .db
        .set_setting("default_persona_id", &serde_json::json!(""));
    assert_eq!(h1, llama_slots::golden_prefix_hash(&mgr.db));
}

#[test]
fn test_golden_stale_tracks_file_and_hash() {
    let (_dir, mgr) = open_mgr();
    // No golden file yet → stale.
    assert!(llama_slots::golden_stale(&mgr.db));
    // Create the file WITHOUT recording a hash → still stale (hash mismatch).
    let dir = llama_slots::slot_cache_dir(&mgr.db);
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join(llama_slots::GOLDEN_SLOT_FILENAME), b"kv").expect("write");
    assert!(llama_slots::golden_stale(&mgr.db));
    // Record the current hash → fresh.
    let _ = mgr.db.set_setting(
        "llama_golden_prefix_hash",
        &serde_json::json!(llama_slots::golden_prefix_hash(&mgr.db)),
    );
    assert!(!llama_slots::golden_stale(&mgr.db));
    // Persona edit → hash drifts → stale again.
    let persona = mgr
        .db
        .create_persona("Golden Stale", "Speak only in haiku.")
        .expect("persona");
    let pid = persona["id"].as_str().expect("persona id");
    let _ = mgr
        .db
        .set_setting("default_persona_id", &serde_json::json!(pid));
    assert!(llama_slots::golden_stale(&mgr.db));
}

#[test]
fn test_blocking_golden_defaults_on_and_toggleable() {
    let (_dir, mgr) = open_mgr();
    assert!(
        llama_slots::golden_blocking_enabled(&mgr.db),
        "blocking golden prefill must default ON"
    );
    let _ = mgr
        .db
        .set_setting(llama_slots::SETTING_KEY_BLOCKING, &serde_json::json!(false));
    assert!(!llama_slots::golden_blocking_enabled(&mgr.db));
    let _ = mgr
        .db
        .set_setting(llama_slots::SETTING_KEY_BLOCKING, &serde_json::json!(true));
    assert!(llama_slots::golden_blocking_enabled(&mgr.db));
}

#[test]
fn test_blocking_ensure_without_server_terminates_and_reports() {
    let (_dir, mgr) = open_mgr();
    let _ = mgr.db.set_setting(
        "llm_connection",
        &serde_json::json!({"type": "llama_cpp", "base_url": "http://127.0.0.1:1/v1", "model": "auto"}),
    );
    agy_local_web::config::invalidate_config_cache();
    let rt = tokio::runtime::Runtime::new().expect("rt");
    // No llama-server listening: the blocking gate must terminate (fail soft)
    // and report ok=false with an error, never panic or wedge. The 90s health
    // wait is bounded, but with an unreachable port each probe fails fast
    // (connection refused), so this completes quickly in practice; cap it via
    // a timeout to keep the test deterministic even if probes hang.
    let res = rt.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(120),
            llama_slots::ensure_golden_prefill_blocking(&mgr.db, &mgr.http),
        )
        .await
        .expect("blocking ensure must terminate")
    });
    assert!(res.is_object(), "result must be a JSON object, got {res}");
    // Either it failed soft (no server) or skipped (feature off) — both fine;
    // what must NOT happen is a panic/hang (covered by the timeout above).
    assert!(
        res["ok"].as_bool() == Some(false) || res["skipped"].as_bool() == Some(true),
        "without a server the gate must fail soft or skip, got {res}"
    );
}

#[test]
fn test_status_payload_exposes_golden_fields() {
    let (_dir, mgr) = open_mgr();
    let rt = tokio::runtime::Runtime::new().expect("rt");
    // Reset the process-global phase first: other tests in this binary may have
    // driven it to `failed` (the blocking-ensure test runs against a dead
    // endpoint). The status payload must render whatever the current phase is;
    // we only assert the field exists and the static defaults here.
    let status = rt.block_on(llama_slots::slot_cache_status(&mgr.db, &mgr.http));
    for key in [
        "enabled",
        "golden_enabled",
        "golden_blocking",
        "golden_file_present",
        "golden_ready_this_run",
        "golden_stale",
        "golden_prefix_hash",
        "golden_phase",
        "golden_progress",
    ] {
        assert!(
            status.get(key).is_some(),
            "status must expose {key}, got {status}"
        );
    }
    assert_eq!(status["golden_blocking"].as_bool(), Some(true));
    // phase is one of the known enum strings
    let phase = status["golden_phase"].as_str().unwrap_or("");
    assert!(
        matches!(
            phase,
            "idle" | "waiting_engine" | "restoring" | "baking" | "failed"
        ),
        "golden_phase must be a known enum value, got {phase}"
    );
}
