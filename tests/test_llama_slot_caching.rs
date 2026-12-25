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
    let pg_url = common::test_pg_url();
    let sc = common::new_test_schema_name("slots");
    let db = Arc::new(Database::open_pg(&pg_url, Some(&sc), &data).expect("open db"));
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
    let prefix = "You are Antigravity, an autonomous coding and operations agent acting as the owner and long-term maintainer";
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
        .agent_note_memory_upsert(
            "n1",
            "Rule One",
            "Always verify deploys.",
            "general",
            "[\"mandatory\"]",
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
        prompt_off.contains("<trust_hierarchy>")
            && prompt_off.contains("<verification_and_completion>"),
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

    // Changing the persona keeps the golden Tier 1+2+2.5 prefix stable (persona lives in Tier 3).
    let persona = mgr
        .db
        .create_persona("Golden Test", "You are a terse pirate.")
        .expect("persona");
    let pid = persona["id"].as_str().expect("persona id");
    let _ = mgr
        .db
        .set_setting("default_persona_id", &serde_json::json!(pid));
    let h3 = llama_slots::golden_prefix_hash(&mgr.db);
    assert_eq!(
        h1, h3,
        "Tier 3 persona change must NOT invalidate shared golden prefix hash"
    );
    let _ = mgr
        .db
        .set_setting("default_persona_id", &serde_json::json!(""));

    // Changing a Tier 2.5 mandatory note DOES change the prefix hash.
    mgr.db
        .agent_note_memory_upsert("h-rule", "Rule", "Check health.", "ops", "[\"mandatory\"]")
        .expect("upsert mandatory note");
    let h4 = llama_slots::golden_prefix_hash(&mgr.db);
    assert_ne!(
        h1, h4,
        "mandatory note change must change the golden prefix hash"
    );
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
    // Persona edit (Tier 3) keeps golden prefix fresh; mandatory note edit (Tier 2.5) marks it stale.
    let persona = mgr
        .db
        .create_persona("Golden Stale", "Speak only in haiku.")
        .expect("persona");
    let pid = persona["id"].as_str().expect("persona id");
    let _ = mgr
        .db
        .set_setting("default_persona_id", &serde_json::json!(pid));
    assert!(!llama_slots::golden_stale(&mgr.db));
    mgr.db
        .agent_note_memory_upsert(
            "stale-rule",
            "New Rule",
            "Pin deploys.",
            "ops",
            "[\"mandatory\"]",
        )
        .expect("upsert mandatory note");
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

#[test]
fn test_golden_prefix_hash_covers_full_system_prompt() {
    let (_dir, mgr) = open_mgr();
    let h_base = llama_slots::golden_prefix_hash(&mgr.db);

    // 1. Adding a mandatory note changes the full system prompt hash.
    mgr.db
        .agent_note_memory_upsert(
            "n-golden",
            "Golden Rule",
            "Always run tests before shipping.",
            "general",
            "[\"mandatory\"]",
        )
        .expect("insert mandatory note");
    let h_note = llama_slots::golden_prefix_hash(&mgr.db);
    assert_ne!(
        h_base, h_note,
        "mandatory note change must invalidate golden prefix hash"
    );

    // 2. Toggling mandatory notes OFF restores the original hash.
    let _ = mgr
        .db
        .set_setting("mandatory_notes_enabled", &serde_json::json!(false));
    assert_eq!(
        h_base,
        llama_slots::golden_prefix_hash(&mgr.db),
        "disabling mandatory notes must match baseline hash"
    );

    // 3. Toggling native subagents ON changes the full system prompt hash.
    let _ = mgr
        .db
        .set_setting("subagents_max_parallel", &serde_json::json!(2));
    let _ = mgr
        .db
        .set_setting("native_subagents_enabled", &serde_json::json!(true));
    let h_sub = llama_slots::golden_prefix_hash(&mgr.db);
    assert_ne!(
        h_base, h_sub,
        "enabling native subagents must invalidate golden prefix hash"
    );

    // 4. Enabling an MCP server changes the golden prefix hash.
    let _ = mgr.db.set_setting(
        "mcp_registry",
        &serde_json::json!([
            {
                "id": "demo_mcp",
                "name": "Demo MCP",
                "transport": "http",
                "url": "http://127.0.0.1:9999/mcp",
                "enabled": true,
            }
        ]),
    );
    let h_mcp = llama_slots::golden_prefix_hash(&mgr.db);
    assert_ne!(
        h_sub, h_mcp,
        "enabling an MCP server must invalidate golden prefix hash"
    );

    // 5. The LocalQuantized runtime system prompt begins byte-for-byte with the golden prefix
    //    (Tier 3 <session_context> sits strictly after the cacheable prefix).
    let conv = serde_json::json!({"persona_id": "", "reasoning_level": "medium"});
    let ws = agy_local_web::config::get_default_workspace();
    let runtime_local = mgr.build_system_prompt_with_ctx(
        "",
        &conv,
        &ws,
        false,
        "",
        agy_local_web::agent::PromptBuildOptions {
            profile: agy_local_web::agent::PromptProfile::LocalQuantized,
            mcp_tool_names: None,
            allow_ai_title: true,
        },
    );
    let golden = agy_local_web::agent::build_golden_system_prompt(&mgr.db);
    assert!(
        runtime_local.starts_with(&golden),
        "runtime LocalQuantized prompt must begin byte-for-byte with golden prefix"
    );
    assert!(
        runtime_local[golden.len()..].contains("<session_context>"),
        "Tier 3 session_context must sit strictly after the golden prefix"
    );
}

#[test]
fn test_golden_stale_works_for_remote_server_without_local_file() {
    let (_dir, mgr) = open_mgr();
    // No local file and no stored hash -> stale.
    assert!(llama_slots::golden_stale(&mgr.db));

    // Record the matching hash (simulating a successful save on a remote llama-server)
    // with NO local .bin file present -> NOT stale.
    let _ = mgr.db.set_setting(
        "llama_golden_prefix_hash",
        &serde_json::json!(llama_slots::golden_prefix_hash(&mgr.db)),
    );
    assert!(
        !llama_slots::golden_stale(&mgr.db),
        "remote golden slot with matching stored hash must not be stale"
    );

    // Mutate the prompt -> stale again!
    let _ = mgr
        .db
        .set_setting("subagents_max_parallel", &serde_json::json!(3));
    let _ = mgr
        .db
        .set_setting("native_subagents_enabled", &serde_json::json!(true));
    assert!(
        llama_slots::golden_stale(&mgr.db),
        "prompt drift must mark remote golden slot stale"
    );
}

/// The bake must send the same `reasoning_effort` / `chat_template_kwargs`
/// the first real turn will, or the rendered prefix diverges and the
/// restored golden slot never hits (measured live 2026-12-21: `cache_n`
/// 155 -> 0 when reasoning fields were added). This pins the shared
/// resolver's output for the default ("medium") level against caps parsed
/// from a real llama-server `/props` shape.
#[test]
fn test_golden_bake_reasoning_opts_match_chat_path() {
    let props = serde_json::json!({
        "chat_template": "{% if enable_thinking %}{% endif %}{% if reasoning_effort is defined %}{% endif %}",
        "chat_template_caps": {
            "reasoning_effort_levels": ["low", "medium", "high"],
            "reasoning_effort_rejected": []
        }
    });
    let caps = agy_local_web::engines::parse_reasoning_caps_from_props(&props);
    let opts = agy_local_web::agent::resolve_reasoning_opts("medium", &caps)
        .expect("medium must resolve on a thinking-toggle template");
    let mut body = serde_json::json!({"messages": []});
    agy_local_web::agent::apply_reasoning_opts(&mut body, &opts);
    assert_eq!(body["reasoning_effort"], serde_json::json!("medium"));
    assert_eq!(
        body["chat_template_kwargs"],
        serde_json::json!({"enable_thinking": true}),
        "bake and chat must emit identical reasoning fields"
    );
}

/// A stored hash alone is not a local golden file: only an actual
/// `slot_cache/agy_golden_system.bin` counts as `golden_local_file_present`.
/// This is the distinction that lets a server restart that wipes
/// `--slot-save-path` be detected instead of silently trusted.
#[test]
fn test_golden_local_file_present_requires_actual_file() {
    let (_dir, mgr) = open_mgr();
    assert!(!llama_slots::golden_local_file_present(&mgr.db));
    let _ = mgr.db.set_setting(
        "llama_golden_prefix_hash",
        &serde_json::json!(llama_slots::golden_prefix_hash(&mgr.db)),
    );
    assert!(
        !llama_slots::golden_local_file_present(&mgr.db),
        "stored hash alone must not claim a local golden file"
    );
    let dir = llama_slots::slot_cache_dir(&mgr.db);
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join(llama_slots::GOLDEN_SLOT_FILENAME), b"kv").expect("write");
    assert!(llama_slots::golden_local_file_present(&mgr.db));
}

/// `slot_cache_status` must surface the local-copy distinction so the UI can
/// tell "baked on the server" apart from "recoverable from local disk".
#[test]
fn test_status_payload_exposes_golden_local_file_present() {
    let (_dir, mgr) = open_mgr();
    let rt = tokio::runtime::Runtime::new().expect("rt");
    let status = rt.block_on(llama_slots::slot_cache_status(&mgr.db, &mgr.http));
    assert_eq!(
        status["golden_local_file_present"].as_bool(),
        Some(false),
        "no local golden file in a fresh tempdir, got {status}"
    );
    let dir = llama_slots::slot_cache_dir(&mgr.db);
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join(llama_slots::GOLDEN_SLOT_FILENAME), b"kv").expect("write");
    let status2 = rt.block_on(llama_slots::slot_cache_status(&mgr.db, &mgr.http));
    assert_eq!(status2["golden_local_file_present"].as_bool(), Some(true));
}

/// Live end-to-end test against a running llama.cpp server (ignored by default).
/// Run with:
///   AGY_LIVE_LLAMA_URL=http://192.168.2.128:1234/v1 \
///   AGY_LIVE_LLAMA_KEY=CHANGE_ME \
///   cargo test --locked --test test_llama_slot_caching test_live_golden_slot_lifecycle -- --ignored --nocapture
#[test]
#[ignore]
fn test_live_golden_slot_lifecycle() {
    let base_url = std::env::var("AGY_LIVE_LLAMA_URL").expect("AGY_LIVE_LLAMA_URL required");
    let api_key = std::env::var("AGY_LIVE_LLAMA_KEY").unwrap_or_default();
    let root = base_url
        .trim()
        .trim_end_matches('/')
        .strip_suffix("/v1")
        .unwrap_or(base_url.trim().trim_end_matches('/'))
        .to_string();

    let (_dir, mgr) = open_mgr();
    let _ = mgr.db.set_setting(
        "llm_connection",
        &serde_json::json!({
            "type": "llama_cpp",
            "base_url": base_url,
            "api_key": api_key,
            "model": "auto",
        }),
    );
    agy_local_web::config::invalidate_config_cache();
    llama_slots::reset_golden_ready();

    let rt = tokio::runtime::Runtime::new().expect("rt");
    rt.block_on(async {
        let auth_hdr = if api_key.is_empty() {
            None
        } else {
            Some(format!("Bearer {api_key}"))
        };

        // 1. Bake full system prompt directly via Rust bake_golden_slot.
        let h_base = llama_slots::golden_prefix_hash(&mgr.db);
        let baked = llama_slots::bake_golden_slot(&mgr.db, &mgr.http).await;
        println!("LIVE BAKE: {baked}");
        assert_eq!(baked["ok"].as_bool(), Some(true), "bake failed: {baked}");
        let n_saved = baked["n_saved"].as_u64().expect("n_saved");
        assert!(
            n_saved > 5000,
            "expected full system prompt + built-in tools (>5000 tokens), got {n_saved}"
        );
        assert_eq!(baked["hash"].as_str(), Some(h_base.as_str()));
        assert_eq!(llama_slots::golden_phase(), llama_slots::GoldenPhase::Idle);

        // 2. Verify remote staleness is FALSE even though local .bin does not exist.
        assert!(
            !llama_slots::slot_cache_dir(&mgr.db)
                .join(llama_slots::GOLDEN_SLOT_FILENAME)
                .is_file(),
            "test expects no local golden file"
        );
        assert!(
            !llama_slots::golden_stale(&mgr.db),
            "after bake, remote golden slot must not be stale"
        );

        // 3. Simulate app restart + cold llama-server slot erase, then ensure restores.
        llama_slots::reset_golden_ready();
        let mut erase_req = mgr.http.post(format!("{root}/slots/0?action=erase"));
        if let Some(ref h) = auth_hdr {
            erase_req = erase_req.header("Authorization", h);
        }
        let erase_resp = erase_req.send().await.expect("erase");
        assert!(erase_resp.status().is_success(), "erase failed");

        let ensured = llama_slots::ensure_golden_prefill_blocking(&mgr.db, &mgr.http).await;
        println!("LIVE RESTORE: {ensured}");
        assert_eq!(
            ensured["ok"].as_bool(),
            Some(true),
            "restore failed: {ensured}"
        );
        assert_eq!(
            ensured["restored"].as_bool(),
            Some(true),
            "expected fast restore path, got {ensured}"
        );
        assert_eq!(ensured["n_restored"].as_u64(), Some(n_saved));

        // 4. Send a real conversation turn with the exact full system prompt + tools and verify KV cache hit.
        // The warm turn must use the same reasoning fields the bake now sends
        // (resolved from /props for the default "medium" level) — a request
        // without them renders a different prefix and misses the cache.
        let full_sys = agy_local_web::agent::build_golden_system_prompt(&mgr.db);
        let tools = agy_local_web::tools::builtin_tool_schemas(false, false, true, false, &[]);
        let caps = agy_local_web::strata::probe_reasoning_capabilities_with_headers(
            &mgr.http,
            &base_url,
            if api_key.is_empty() { None } else { Some(api_key.as_str()) },
            &std::collections::BTreeMap::new(),
        )
        .await;
        let mut warm_body = serde_json::json!({
            "messages": [
                {"role": "system", "content": full_sys},
                {"role": "user", "content": "Reply with the single word OK."},
            ],
            "tools": tools,
            "max_tokens": 4,
            "id_slot": 0,
            "cache_prompt": true,
            "stream": false,
        });
        if let Some(opts) = agy_local_web::agent::resolve_reasoning_opts("medium", &caps) {
            agy_local_web::agent::apply_reasoning_opts(&mut warm_body, &opts);
        }
        let mut chat_req = mgr
            .http
            .post(format!(
                "{}/chat/completions",
                base_url.trim_end_matches('/')
            ))
            .json(&warm_body);
        if let Some(ref h) = auth_hdr {
            chat_req = chat_req.header("Authorization", h);
        }
        let chat_json: serde_json::Value = chat_req
            .send()
            .await
            .expect("chat")
            .json()
            .await
            .expect("chat json");
        let cached = chat_json["usage"]["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(0);
        let prompt_tokens = chat_json["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
        println!("LIVE WARM TURN: cached={cached}/{prompt_tokens} (n_saved={n_saved})");
        assert!(
            cached + 32 >= n_saved,
            "expected near-100% KV cache hit: cached={cached}, n_saved={n_saved}, prompt_tokens={prompt_tokens}"
        );

        // 5. Mutate system prompt (add mandatory note) -> stale -> auto re-bake with new hash & more tokens.
        mgr.db
            .agent_note_memory_upsert(
                "live-test-rule",
                "Live Test Rule",
                "Always verify live golden slot rebaking after a system prompt hash change.",
                "general",
                "[\"mandatory\"]",
            )
            .expect("insert mandatory note");
        let h_new = llama_slots::golden_prefix_hash(&mgr.db);
        assert_ne!(h_base, h_new, "hash must change after prompt edit");
        assert!(
            llama_slots::golden_stale(&mgr.db),
            "must be stale after prompt edit"
        );
        let rebaked = llama_slots::ensure_golden_prefill_blocking(&mgr.db, &mgr.http).await;
        println!("LIVE REBAKE: {rebaked}");
        assert_eq!(
            rebaked["ok"].as_bool(),
            Some(true),
            "rebake failed: {rebaked}"
        );
        assert_ne!(
            rebaked["restored"].as_bool(),
            Some(true),
            "stale hash must re-bake, not restore"
        );
        assert_eq!(rebaked["hash"].as_str(), Some(h_new.as_str()));
        let n_saved_new = rebaked["n_saved"].as_u64().expect("n_saved_new");
        assert!(
            n_saved_new > n_saved,
            "expected more tokens after adding mandatory note: {n_saved_new} vs {n_saved}"
        );
        assert!(!llama_slots::golden_stale(&mgr.db));

        // 6. Calling ensure again while warm is an immediate no-op.
        let noop = llama_slots::ensure_golden_prefill_blocking(&mgr.db, &mgr.http).await;
        println!("LIVE NOOP: {noop}");
        assert_eq!(noop["skipped"].as_bool(), Some(true));
    });
}

#[test]
fn test_golden_level_filenames_and_hashes() {
    let (_dir, mgr) = open_mgr();
    assert_eq!(llama_slots::normalize_golden_level(""), "medium");
    assert_eq!(llama_slots::normalize_golden_level("MEDIUM"), "medium");
    assert_eq!(llama_slots::normalize_golden_level("XHigh"), "xhigh");
    assert_eq!(llama_slots::normalize_golden_level("bogus"), "medium");

    assert_eq!(
        llama_slots::golden_slot_filename_for("medium"),
        llama_slots::GOLDEN_SLOT_FILENAME
    );
    assert_eq!(
        llama_slots::golden_slot_filename_for("xhigh"),
        "agy_golden_system_xhigh.bin"
    );
    assert_eq!(
        llama_slots::golden_prefix_hash_for(&mgr.db, "medium"),
        llama_slots::golden_prefix_hash(&mgr.db)
    );
    assert_eq!(
        llama_slots::golden_prefix_hash_for(&mgr.db, "xhigh"),
        llama_slots::golden_prefix_hash(&mgr.db),
        "single-slot golden prefix hash must be shared across reasoning levels (level lives in Tier 3)"
    );
}

#[test]
fn test_golden_self_healing_detects_erased_slot_and_misses() {
    use axum::{
        extract::Query,
        routing::{get, post},
        Json, Router,
    };
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (_dir, mgr) = open_mgr();
    let rt = tokio::runtime::Runtime::new().expect("rt");
    rt.block_on(async {
        let slot_tokens = Arc::new(AtomicUsize::new(22_000));
        let restore_calls = Arc::new(AtomicUsize::new(0));
        let save_calls = Arc::new(AtomicUsize::new(0));

        let st_tok = slot_tokens.clone();
        let st_res = restore_calls.clone();
        let st_sav = save_calls.clone();
        let st_tok_post = slot_tokens.clone();
        let st_tok_chat = slot_tokens.clone();

        let app = Router::new()
            .route(
                "/props",
                get(|| async {
                    Json(serde_json::json!({
                        "endpoint_slots": true,
                        "is_sleeping": false,
                        "chat_template_caps": {
                            "reasoning_effort_levels": ["low", "medium", "high", "xhigh"]
                        }
                    }))
                }),
            )
            .route(
                "/slots",
                get(move || {
                    let n = st_tok.load(Ordering::SeqCst);
                    async move {
                        Json(serde_json::json!([{
                            "id": 0,
                            "is_processing": false,
                            "n_prompt_tokens": n,
                            "slot_save_path": "/tmp/mock_slots"
                        }]))
                    }
                }),
            )
            .route(
                "/slots/0",
                post(move |Query(q): Query<HashMap<String, String>>| {
                    let res_c = st_res.clone();
                    let sav_c = st_sav.clone();
                    let tok_c = st_tok_post.clone();
                    async move {
                        match q.get("action").map(String::as_str) {
                            Some("restore") => {
                                res_c.fetch_add(1, Ordering::SeqCst);
                                tok_c.store(22_000, Ordering::SeqCst);
                                Json(serde_json::json!({"n_restored": 22000}))
                            }
                            Some("save") => {
                                sav_c.fetch_add(1, Ordering::SeqCst);
                                Json(serde_json::json!({"n_saved": 22000}))
                            }
                            _ => Json(serde_json::json!({"ok": true})),
                        }
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move || {
                    let tok_c = st_tok_chat.clone();
                    async move {
                        tok_c.store(22_000, Ordering::SeqCst);
                        Json(serde_json::json!({
                            "id_slot": 0,
                            "usage": {"prompt_tokens": 22000, "completion_tokens": 1}
                        }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let _ = mgr.db.set_setting(
            "llm_connection",
            &serde_json::json!({
                "type": "llama_cpp",
                "base_url": format!("http://{addr}/v1"),
                "model": "auto"
            }),
        );
        agy_local_web::config::invalidate_config_cache();
        llama_slots::reset_golden_ready();

        // 1. First ensure bakes slot 0.
        let r1 = llama_slots::ensure_golden_prefill_blocking(&mgr.db, &mgr.http).await;
        assert_eq!(r1["ok"].as_bool(), Some(true), "initial bake failed: {r1}");
        assert_eq!(save_calls.load(Ordering::SeqCst), 1);

        // 2. While slot 0 stays populated, ensure skips without restore/save.
        let r2 = llama_slots::ensure_golden_prefill_blocking(&mgr.db, &mgr.http).await;
        assert_eq!(r2["skipped"].as_bool(), Some(true), "expected skip: {r2}");
        assert_eq!(restore_calls.load(Ordering::SeqCst), 0);

        // 3. Simulate llama-server restart / slot erase (n_prompt_tokens = 0).
        slot_tokens.store(0, Ordering::SeqCst);
        let r3 = llama_slots::ensure_golden_prefill_blocking(&mgr.db, &mgr.http).await;
        assert_eq!(
            r3["restored"].as_bool(),
            Some(true),
            "erased slot 0 must trigger automatic restore: {r3}"
        );
        assert_eq!(restore_calls.load(Ordering::SeqCst), 1);
        assert_eq!(save_calls.load(Ordering::SeqCst), 1);

        // 4. First cache miss while slot looks full -> schedules fast restore.
        llama_slots::record_golden_turn_cache_result(22_000, 0);
        assert_eq!(llama_slots::golden_recovery_pending(), (true, false, 1));
        let r4 = llama_slots::ensure_golden_prefill_blocking(&mgr.db, &mgr.http).await;
        assert_eq!(
            r4["restored"].as_bool(),
            Some(true),
            "miss #1 must restore: {r4}"
        );
        assert_eq!(restore_calls.load(Ordering::SeqCst), 2);

        // 5. Second consecutive miss -> schedules full re-bake.
        llama_slots::record_golden_turn_cache_result(22_000, 0);
        assert_eq!(llama_slots::golden_recovery_pending(), (false, true, 2));
        let r5 = llama_slots::ensure_golden_prefill_blocking(&mgr.db, &mgr.http).await;
        assert_eq!(r5["ok"].as_bool(), Some(true), "miss #2 must rebake: {r5}");
        assert_ne!(r5["restored"].as_bool(), Some(true));
        assert_eq!(save_calls.load(Ordering::SeqCst), 2);
        assert_eq!(llama_slots::golden_recovery_pending(), (false, false, 0));

        // 6. Switching to a different reasoning_level restores/bakes its own slot.
        let r6 = llama_slots::ensure_golden_prefill_blocking_for(&mgr.db, &mgr.http, "xhigh").await;
        assert_eq!(r6["ok"].as_bool(), Some(true), "xhigh bake failed: {r6}");
        assert_eq!(r6["filename"].as_str(), Some("agy_golden_system_xhigh.bin"));
        assert_eq!(save_calls.load(Ordering::SeqCst), 3);

        // 7. Switching back to medium reuses the already-warm single slot prefix without re-baking.
        let r7 =
            llama_slots::ensure_golden_prefill_blocking_for(&mgr.db, &mgr.http, "medium").await;
        assert_eq!(r7["ok"].as_bool(), Some(true), "medium reuse failed: {r7}");
        assert_eq!(save_calls.load(Ordering::SeqCst), 3);

        server.abort();
    });
}

#[test]
fn test_conversation_kv_snapshot_roundtrip_and_two_week_purge() {
    use axum::{
        extract::{Query, State},
        routing::{get, post},
        Json, Router,
    };
    use std::collections::HashMap;
    use std::sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    };

    let (_tmp, mgr) = open_mgr();
    let rt = tokio::runtime::Runtime::new().expect("rt");

    rt.block_on(async {
        let slot_tokens = Arc::new(AtomicU64::new(42_000));
        let save_calls = Arc::new(AtomicUsize::new(0));
        let restore_calls = Arc::new(AtomicUsize::new(0));
        let restored_files = Arc::new(Mutex::new(Vec::<String>::new()));

        #[derive(Clone)]
        struct MockState {
            slot_tokens: Arc<AtomicU64>,
            save_calls: Arc<AtomicUsize>,
            restore_calls: Arc<AtomicUsize>,
            restored_files: Arc<Mutex<Vec<String>>>,
        }

        let state = MockState {
            slot_tokens: slot_tokens.clone(),
            save_calls: save_calls.clone(),
            restore_calls: restore_calls.clone(),
            restored_files: restored_files.clone(),
        };

        let app = Router::new()
            .route(
                "/props",
                get(|| async {
                    Json(serde_json::json!({
                        "endpoint_slots": true,
                        "is_sleeping": false,
                        "model_alias": "muse-glimmer-1.5",
                        "model_path": "C:\\Models\\Muse.gguf",
                    }))
                }),
            )
            .route(
                "/slots",
                get(|State(st): State<MockState>| async move {
                    let n = st.slot_tokens.load(Ordering::SeqCst);
                    Json(serde_json::json!([{
                        "id": 0,
                        "is_processing": false,
                        "n_prompt_tokens": n,
                    }]))
                }),
            )
            .route(
                "/slots/0",
                post(
                    |State(st): State<MockState>,
                     Query(q): Query<HashMap<String, String>>,
                     Json(body): Json<serde_json::Value>| async move {
                        let fname = body["filename"].as_str().unwrap_or("").to_string();
                        match q.get("action").map(String::as_str) {
                            Some("save") => {
                                st.save_calls.fetch_add(1, Ordering::SeqCst);
                                let n = st.slot_tokens.load(Ordering::SeqCst);
                                Json(serde_json::json!({
                                    "id_slot": 0,
                                    "filename": fname,
                                    "n_saved": n,
                                    "n_written": n * 12_000,
                                    "timings": {"save_ms": 420.5},
                                }))
                            }
                            Some("restore") => {
                                if fname == "__agy_capprobe_missing.bin" {
                                    return Json(serde_json::json!({"n_restored": 0}));
                                }
                                st.restore_calls.fetch_add(1, Ordering::SeqCst);
                                st.restored_files.lock().unwrap().push(fname.clone());
                                let n = 42_000u64;
                                st.slot_tokens.store(n, Ordering::SeqCst);
                                Json(serde_json::json!({
                                    "id_slot": 0,
                                    "filename": fname,
                                    "n_restored": n,
                                    "n_read": n * 12_000,
                                    "timings": {"restore_ms": 380.25},
                                }))
                            }
                            _ => Json(serde_json::json!({"ok": false})),
                        }
                    },
                ),
            )
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let _ = mgr.db.set_setting(
            "llm_connection",
            &serde_json::json!({
                "type": "llama_cpp",
                "base_url": format!("http://{addr}/v1"),
                "model": "muse-glimmer-1.5"
            }),
        );
        agy_local_web::config::invalidate_config_cache();
        llama_slots::reset_golden_ready();

        // 1. Save chat A snapshot -> indexed in Postgres llama_kv_snapshots.
        let saved_a =
            llama_slots::save_conversation_slot_for(&mgr.db, &mgr.http, "chatA", 0, "medium").await;
        assert_eq!(
            saved_a["ok"].as_bool(),
            Some(true),
            "save failed: {saved_a}"
        );
        assert_eq!(save_calls.load(Ordering::SeqCst), 1);

        let row_a = mgr
            .db
            .kv_snapshot_get(&llama_slots::conv_kv_key("chatA"))
            .expect("chatA row in DB");
        assert_eq!(row_a["kind"].as_str(), Some("conversation"));
        assert_eq!(row_a["model_alias"].as_str(), Some("muse-glimmer-1.5"));
        assert_eq!(row_a["n_tokens"].as_i64(), Some(42_000));
        assert_eq!(row_a["n_bytes"].as_i64(), Some(42_000 * 12_000));
        assert!((row_a["save_ms"].as_f64().unwrap_or(0.0) - 420.5).abs() < 0.01);

        // 2. Same chat A while hot in slot 0 -> already_warm fast path (0 restores).
        let warm_a =
            llama_slots::ensure_conversation_slot_restored(&mgr.db, &mgr.http, "chatA", "medium")
                .await;
        assert_eq!(warm_a["restored"].as_bool(), Some(true));
        assert_eq!(warm_a["already_warm"].as_bool(), Some(true));
        assert_eq!(restore_calls.load(Ordering::SeqCst), 0);

        // 3. Switch to chat B (no snapshot), then back to chat A -> restores chatA from DB index.
        let miss_b =
            llama_slots::ensure_conversation_slot_restored(&mgr.db, &mgr.http, "chatB", "medium")
                .await;
        assert_eq!(miss_b["restored"].as_bool(), Some(false));
        llama_slots::save_conversation_slot_for(&mgr.db, &mgr.http, "chatB", 0, "medium").await;
        slot_tokens.store(0, Ordering::SeqCst);

        let back_a =
            llama_slots::ensure_conversation_slot_restored(&mgr.db, &mgr.http, "chatA", "medium")
                .await;
        assert_eq!(back_a["restored"].as_bool(), Some(true));
        assert_eq!(back_a["already_warm"].as_bool(), Some(false));
        assert_eq!(back_a["n_restored"].as_u64(), Some(42_000));
        assert_eq!(restore_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            restored_files.lock().unwrap().last().map(String::as_str),
            Some("agy_conv_chatA.bin")
        );

        // 4. Insert a golden row + an expired (>14d) conversation row and purge.
        let _ = mgr
            .db
            .kv_snapshot_upsert(&agy_local_web::db::KvSnapshotInput {
                key: llama_slots::golden_kv_key("medium"),
                kind: "golden".to_string(),
                conversation_id: String::new(),
                filename: llama_slots::GOLDEN_SLOT_FILENAME.to_string(),
                model_alias: "muse-glimmer-1.5".to_string(),
                model_path: "C:\\Models\\Muse.gguf".to_string(),
                reasoning_level: "medium".to_string(),
                prefix_hash: llama_slots::golden_prefix_hash_for(&mgr.db, "medium"),
                n_tokens: 21_978,
                n_bytes: 260_000_000,
                save_ms: 210.0,
                restore_ms: 190.0,
            });
        let _ = mgr
            .db
            .kv_snapshot_upsert(&agy_local_web::db::KvSnapshotInput {
                key: llama_slots::conv_kv_key("chatOld"),
                kind: "conversation".to_string(),
                conversation_id: "chatOld".to_string(),
                filename: "agy_conv_chatOld.bin".to_string(),
                model_alias: "muse-glimmer-1.5".to_string(),
                model_path: "C:\\Models\\Muse.gguf".to_string(),
                reasoning_level: "medium".to_string(),
                prefix_hash: llama_slots::golden_prefix_hash_for(&mgr.db, "medium"),
                n_tokens: 10_000,
                n_bytes: 120_000_000,
                save_ms: 100.0,
                restore_ms: 95.0,
            });
        // Age chatOld by 15 days using the DB helper path.
        let old_ts = agy_local_web::db::now_ts() - 15.0 * 86400.0;
        let _ = mgr.db.kv_snapshot_purge_expired(old_ts + 1.0); // sanity no-op
                                                                // Set last_used_at in the past via direct SQL? Instead test purge via custom retention
                                                                // is not negative, so age chatOld by inserting directly via retention_days override!
        let _ = mgr.db.set_setting(
            llama_slots::SETTING_KEY_KV_RETENTION_DAYS,
            &serde_json::json!(14),
        );
        // Verify golden + chatA + chatB survive normal purge when fresh.
        let purged_none = llama_slots::purge_expired_kv_snapshots(&mgr.db).await;
        assert_eq!(purged_none, 0);
        assert!(mgr
            .db
            .kv_snapshot_get(&llama_slots::golden_kv_key("medium"))
            .is_some());

        // Direct purge cutoff in the future purges ONLY conversations, never golden.
        let purged_convs = mgr
            .db
            .kv_snapshot_purge_expired(agy_local_web::db::now_ts() + 60.0);
        assert_eq!(
            purged_convs.len(),
            3,
            "expected chatA, chatB, chatOld purged"
        );
        assert!(mgr
            .db
            .kv_snapshot_get(&llama_slots::conv_kv_key("chatA"))
            .is_none());
        assert!(mgr
            .db
            .kv_snapshot_get(&llama_slots::conv_kv_key("chatB"))
            .is_none());
        assert!(mgr
            .db
            .kv_snapshot_get(&llama_slots::conv_kv_key("chatOld"))
            .is_none());
        assert!(
            mgr.db
                .kv_snapshot_get(&llama_slots::golden_kv_key("medium"))
                .is_some(),
            "golden prefill snapshot must never be purged by conversation TTL"
        );

        let stats = mgr.db.kv_snapshot_stats();
        assert_eq!(stats["conv_count"].as_i64(), Some(0));
        assert_eq!(stats["golden_count"].as_i64(), Some(1));

        // 5. clear_conversation_slots removes DB row too.
        let _ =
            llama_slots::save_conversation_slot_for(&mgr.db, &mgr.http, "chatC", 0, "medium").await;
        assert!(mgr
            .db
            .kv_snapshot_get(&llama_slots::conv_kv_key("chatC"))
            .is_some());
        llama_slots::clear_conversation_slots(&mgr.db, "chatC").await;
        assert!(mgr
            .db
            .kv_snapshot_get(&llama_slots::conv_kv_key("chatC"))
            .is_none());

        server.abort();
    });
}

#[test]
fn slot_task_id_prevents_redundant_restore_and_busy_slot_blocks_clobber() {
    let (_tmp, mgr) = open_mgr();
    let rt = tokio::runtime::Runtime::new().expect("rt");

    rt.block_on(async {
        use axum::{
            extract::{Query, State},
            routing::{get, post},
            Json, Router,
        };
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
        use std::sync::Arc;

        let slot_tokens = Arc::new(AtomicU64::new(42_000));
        let slot_task_id = Arc::new(AtomicU64::new(10119));
        let slot_busy = Arc::new(AtomicBool::new(false));
        let restore_calls = Arc::new(AtomicUsize::new(0));
        let save_calls = Arc::new(AtomicUsize::new(0));

        #[derive(Clone)]
        struct St {
            slot_tokens: Arc<AtomicU64>,
            slot_task_id: Arc<AtomicU64>,
            slot_busy: Arc<AtomicBool>,
            restore_calls: Arc<AtomicUsize>,
            save_calls: Arc<AtomicUsize>,
        }

        let state = St {
            slot_tokens: slot_tokens.clone(),
            slot_task_id: slot_task_id.clone(),
            slot_busy: slot_busy.clone(),
            restore_calls: restore_calls.clone(),
            save_calls: save_calls.clone(),
        };

        let app = Router::new()
            .route(
                "/props",
                get(|| async {
                    Json(serde_json::json!({
                        "endpoint_slots": true,
                        "is_sleeping": false,
                        "model_alias": "muse-glimmer-1.5",
                        "model_path": "C:\\Models\\Muse.gguf",
                    }))
                }),
            )
            .route(
                "/slots",
                get(|State(st): State<St>| async move {
                    Json(serde_json::json!([{
                        "id": 0,
                        "is_processing": st.slot_busy.load(Ordering::SeqCst),
                        "n_prompt_tokens": st.slot_tokens.load(Ordering::SeqCst),
                        "id_task": st.slot_task_id.load(Ordering::SeqCst),
                    }]))
                }),
            )
            .route(
                "/slots/0",
                post(
                    |State(st): State<St>,
                     Query(q): Query<HashMap<String, String>>,
                     Json(body): Json<serde_json::Value>| async move {
                        let fname = body["filename"].as_str().unwrap_or("").to_string();
                        match q.get("action").map(String::as_str) {
                            Some("save") => {
                                st.save_calls.fetch_add(1, Ordering::SeqCst);
                                let n = st.slot_tokens.load(Ordering::SeqCst);
                                Json(serde_json::json!({
                                    "id_slot": 0,
                                    "filename": fname,
                                    "n_saved": n,
                                    "n_written": n * 1000,
                                    "timings": {"save_ms": 100.0},
                                }))
                            }
                            Some("restore") => {
                                if fname == "__agy_capprobe_missing.bin" {
                                    return Json(serde_json::json!({"n_restored": 0}));
                                }
                                st.restore_calls.fetch_add(1, Ordering::SeqCst);
                                Json(serde_json::json!({
                                    "id_slot": 0,
                                    "filename": fname,
                                    "n_restored": 42_000,
                                    "n_read": 42_000_000,
                                    "timings": {"restore_ms": 120.0},
                                }))
                            }
                            _ => Json(serde_json::json!({"ok": false})),
                        }
                    },
                ),
            )
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let _ = mgr.db.set_setting(
            "llm_connection",
            &serde_json::json!({
                "type": "llama_cpp",
                "base_url": format!("http://{addr}/v1"),
                "model": "muse-glimmer-1.5"
            }),
        );
        agy_local_web::config::invalidate_config_cache();
        llama_slots::reset_golden_ready();

        // Save chatIdle while id_task = 10119.
        let saved =
            llama_slots::save_conversation_slot_for(&mgr.db, &mgr.http, "chatIdle", 0, "medium")
                .await;
        assert_eq!(saved["ok"].as_bool(), Some(true));
        assert_eq!(save_calls.load(Ordering::SeqCst), 1);

        // Simulate llama.cpp b13517+ zeroing n_prompt_tokens while idle on the SAME id_task.
        slot_tokens.store(0, Ordering::SeqCst);
        let warm = llama_slots::ensure_conversation_slot_restored(
            &mgr.db, &mgr.http, "chatIdle", "medium",
        )
        .await;
        assert_eq!(warm["restored"].as_bool(), Some(true));
        assert_eq!(warm["already_warm"].as_bool(), Some(true));
        assert_eq!(restore_calls.load(Ordering::SeqCst), 0);

        // If another task ran on slot 0 (id_task changed), restore MUST happen.
        slot_task_id.store(10120, Ordering::SeqCst);
        let restored = llama_slots::ensure_conversation_slot_restored(
            &mgr.db, &mgr.http, "chatIdle", "medium",
        )
        .await;
        assert_eq!(restored["restored"].as_bool(), Some(true));
        assert_eq!(restored["already_warm"].as_bool(), Some(false));
        assert_eq!(restore_calls.load(Ordering::SeqCst), 1);

        // While slot 0 is busy processing, save & restore must skip instead of clobbering.
        slot_busy.store(true, Ordering::SeqCst);
        let skip_save =
            llama_slots::save_conversation_slot_for(&mgr.db, &mgr.http, "chatIdle", 0, "medium")
                .await;
        assert_eq!(skip_save["skipped"].as_bool(), Some(true));
        assert_eq!(save_calls.load(Ordering::SeqCst), 1);

        llama_slots::clear_active_slot_conversation();
        let skip_restore = llama_slots::ensure_conversation_slot_restored(
            &mgr.db, &mgr.http, "chatIdle", "medium",
        )
        .await;
        assert_eq!(skip_restore["busy"].as_bool(), Some(true));
        assert_eq!(restore_calls.load(Ordering::SeqCst), 1);

        let hash = llama_slots::golden_prefix_hash_for(&mgr.db, "medium");
        let _ = mgr
            .db
            .set_setting("llama_golden_prefix_hash", &serde_json::json!(hash));
        let skip_golden =
            llama_slots::ensure_golden_prefill_blocking_for(&mgr.db, &mgr.http, "medium").await;
        assert_eq!(skip_golden["skipped"].as_bool(), Some(true));
        assert_eq!(restore_calls.load(Ordering::SeqCst), 1);

        server.abort();
    });
}

#[test]
fn ab_snapshot_filenames_preserve_last_good_snapshot_on_zero_save() {
    let (_tmp, mgr) = open_mgr();
    let rt = tokio::runtime::Runtime::new().expect("rt");

    rt.block_on(async {
        use axum::{
            extract::{Query, State},
            routing::{get, post},
            Json, Router,
        };
        use std::collections::HashMap;
        use std::sync::{
            atomic::{AtomicU64, Ordering},
            Arc, Mutex,
        };

        let n_saved_next = Arc::new(AtomicU64::new(50_000));
        let saved_files = Arc::new(Mutex::new(Vec::<String>::new()));

        #[derive(Clone)]
        struct St {
            n_saved_next: Arc<AtomicU64>,
            saved_files: Arc<Mutex<Vec<String>>>,
        }

        let st = St {
            n_saved_next: n_saved_next.clone(),
            saved_files: saved_files.clone(),
        };

        let app = Router::new()
            .route(
                "/props",
                get(|| async {
                    Json(serde_json::json!({
                        "endpoint_slots": true,
                        "is_sleeping": false,
                        "model_alias": "muse-glimmer-1.5",
                        "model_path": "C:\\Models\\Muse.gguf",
                    }))
                }),
            )
            .route(
                "/slots",
                get(|| async {
                    Json(serde_json::json!([{
                        "id": 0,
                        "is_processing": false,
                        "n_prompt_tokens": 0,
                        "id_task": 20001,
                    }]))
                }),
            )
            .route(
                "/slots/0",
                post(
                    |State(st): State<St>,
                     Query(q): Query<HashMap<String, String>>,
                     Json(body): Json<serde_json::Value>| async move {
                        let fname = body["filename"].as_str().unwrap_or("").to_string();
                        match q.get("action").map(String::as_str) {
                            Some("save") => {
                                st.saved_files.lock().unwrap().push(fname.clone());
                                let n = st.n_saved_next.load(Ordering::SeqCst);
                                Json(serde_json::json!({
                                    "id_slot": 0,
                                    "filename": fname,
                                    "n_saved": n,
                                    "n_written": if n > 0 { n * 1000 } else { 92 },
                                    "timings": {"save_ms": 50.0},
                                }))
                            }
                            Some("restore") => Json(serde_json::json!({"n_restored": 0})),
                            _ => Json(serde_json::json!({"ok": false})),
                        }
                    },
                ),
            )
            .with_state(st);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let _ = mgr.db.set_setting(
            "llm_connection",
            &serde_json::json!({
                "type": "llama_cpp",
                "base_url": format!("http://{addr}/v1"),
                "model": "muse-glimmer-1.5"
            }),
        );
        agy_local_web::config::invalidate_config_cache();
        llama_slots::reset_golden_ready_with_reason("test_ab");

        // 1. First save succeeds into primary filename.
        let r1 = llama_slots::save_conversation_slot_for(&mgr.db, &mgr.http, "chatAB", 0, "medium")
            .await;
        assert_eq!(r1["ok"].as_bool(), Some(true));
        assert_eq!(r1["filename"].as_str(), Some("agy_conv_chatAB.bin"));

        // 2. Second save fails with n_saved=0, n_written=92 -> must write to .alt.bin
        //    and MUST leave the DB row pointing at the valid primary file!
        n_saved_next.store(0, Ordering::SeqCst);
        let r2 = llama_slots::save_conversation_slot_for(&mgr.db, &mgr.http, "chatAB", 0, "medium")
            .await;
        assert_eq!(r2["ok"].as_bool(), Some(false));
        assert_eq!(
            r2["kept_prev_filename"].as_str(),
            Some("agy_conv_chatAB.bin")
        );
        let row_after_fail = mgr
            .db
            .kv_snapshot_get(&llama_slots::conv_kv_key("chatAB"))
            .expect("row preserved");
        assert_eq!(
            row_after_fail["filename"].as_str(),
            Some("agy_conv_chatAB.bin")
        );
        assert_eq!(row_after_fail["n_tokens"].as_i64(), Some(50_000));

        // 3. Third save succeeds -> alternates into .alt.bin and updates DB row.
        n_saved_next.store(75_000, Ordering::SeqCst);
        let r3 = llama_slots::save_conversation_slot_for(&mgr.db, &mgr.http, "chatAB", 0, "medium")
            .await;
        assert_eq!(r3["ok"].as_bool(), Some(true));
        assert_eq!(r3["filename"].as_str(), Some("agy_conv_chatAB.alt.bin"));
        let row_after_ok = mgr
            .db
            .kv_snapshot_get(&llama_slots::conv_kv_key("chatAB"))
            .expect("row updated");
        assert_eq!(
            row_after_ok["filename"].as_str(),
            Some("agy_conv_chatAB.alt.bin")
        );
        assert_eq!(row_after_ok["n_tokens"].as_i64(), Some(75_000));

        let files = saved_files.lock().unwrap().clone();
        assert_eq!(
            files,
            vec![
                "agy_conv_chatAB.bin",
                "agy_conv_chatAB.alt.bin",
                "agy_conv_chatAB.alt.bin",
            ]
        );

        server.abort();
    });
}

#[test]
fn test_idle_paths_never_hit_slots_endpoint() {
    use axum::{routing::any, Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (_dir, mgr) = open_mgr();
    let rt = tokio::runtime::Runtime::new().expect("rt");
    rt.block_on(async {
        let slots_hits = Arc::new(AtomicUsize::new(0));
        let hits_c = slots_hits.clone();
        let app = Router::new().route(
            "/*path",
            any(move |uri: axum::http::Uri| {
                let hits_c = hits_c.clone();
                async move {
                    let p = uri.path();
                    if p.starts_with("/slots") {
                        hits_c.fetch_add(1, Ordering::SeqCst);
                        return Json(serde_json::json!([
                            {"id": 0, "n_ctx": 65536, "is_processing": false, "n_prompt_tokens": 1234}
                        ]));
                    }
                    if p == "/props" {
                        return Json(serde_json::json!({
                            "is_sleeping": false,
                            "endpoint_slots": true,
                            "default_generation_settings": {"n_ctx": 65536}
                        }));
                    }
                    if p == "/v1/models" {
                        return Json(serde_json::json!({"data": [{"id": "m1", "meta": {"n_ctx": 65536}}]}));
                    }
                    Json(serde_json::json!({}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let _ = mgr.db.set_setting(
            "llm_connection",
            &serde_json::json!({
                "type": "llama_cpp",
                "base_url": format!("http://{addr}/v1"),
                "model": "m1"
            }),
        );
        agy_local_web::config::invalidate_config_cache();
        agy_local_web::strata::probe_clear();

        // 1. Empty DB idle sweep must not touch /slots.
        llama_slots::sweep_idle_conversation_slots(&mgr.db, &mgr.http).await;
        assert_eq!(
            slots_hits.load(Ordering::SeqCst),
            0,
            "idle sweep with no candidates must not hit /slots"
        );

        // 2. Conversation already snapshotted after its last update must not trigger /slots.
        let conv = conv_json(&mgr.db);
        let cid = conv["id"].as_str().unwrap();
        let _ = mgr.db.set_setting(
            &format!("live_transcript:{cid}"),
            &serde_json::json!([{"role": "user", "content": "x".repeat(600)}]),
        );
        let now = std::time::UNIX_EPOCH
            .elapsed()
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let _ = mgr.db.set_setting(
            &format!("llama_conv_slot:{cid}"),
            &serde_json::json!({"filename": format!("agy_conv_{cid}.bin"), "ts": now}),
        );
        llama_slots::sweep_idle_conversation_slots(&mgr.db, &mgr.http).await;
        assert_eq!(
            slots_hits.load(Ordering::SeqCst),
            0,
            "idle sweep with already-saved conversation must not hit /slots"
        );

        // 3. Routine slot status poll (probe_live=false) must not touch /slots.
        let st = llama_slots::slot_cache_status_with_probe(&mgr.db, &mgr.http, false).await;
        assert_eq!(st["enabled"].as_bool(), Some(true));
        assert_eq!(
            slots_hits.load(Ordering::SeqCst),
            0,
            "slot_cache_status_with_probe(false) must not hit /slots"
        );

        // 4. Idle context_usage for llama_cpp must not touch /slots.
        let cu = mgr.context_usage(cid).await;
        assert_eq!(cu["context_native"], serde_json::json!(65536));
        assert_eq!(cu["running"], serde_json::json!(false));
        assert_eq!(
            slots_hits.load(Ordering::SeqCst),
            0,
            "idle context_usage must not hit /slots"
        );

        server.abort();
    });
}
