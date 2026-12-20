//! v5.10.6 regression: a saved llama.cpp connection must survive the
//! env/legacy config layers instead of silently flipping back to Strata.
//!
//! Repro contract (Matt's bug report): the deployment ships `STRATA_HOST`
//! in `.env` and `AGY_LOCAL_CONFIG` pointing at a legacy Strata JSON file.
//! After saving a llama.cpp connection in the UI, the next `load_config`
//! re-applied the env layer (provider.type=strata) and the UI flipped back.
//! The DB layer (settings saved via the UI) is the explicit operator intent
//! and MUST outrank both legacy layers.

mod common;

use agy_local_web::config::{invalidate_config_cache, load_config};
use serde_json::json;

fn scrub_legacy_env() {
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
}

/// The exact production shape: a legacy Strata file merged over defaults,
/// then STRATA_HOST in the environment. Both layers assert strata; the
/// saved llama.cpp DB connection must still win.
#[test]
fn test_saved_llama_cpp_survives_strata_env_and_legacy_file() {
    let _guard = common::ENV_TEST_LOCK.blocking_lock();
    scrub_legacy_env();

    let legacy_dir = tempfile::TempDir::new().expect("tempdir");
    let legacy_path = legacy_dir.path().join("strata_config.json");
    std::fs::write(
        &legacy_path,
        r#"{
            "desktop": {"host": "192.168.2.128", "port": 1234},
            "strata": {"api_key": "legacy-key", "model": "auto"},
            "proxy": {"mode": "direct"}
        }"#,
    )
    .expect("write legacy config");
    let env = common::TestEnv::new();
    std::env::set_var("AGY_LOCAL_CONFIG", &legacy_path);
    std::env::set_var("STRATA_HOST", "192.168.2.128");
    invalidate_config_cache();
    // Save a llama.cpp connection the way the settings UI does.
    env.db
        .set_setting(
            "llm_connection",
            &json!({
                "type": "llama_cpp",
                "base_url": "http://192.168.2.128:8080/v1",
                "model": "swift-qwen4-35b-a3b-q4_k_xl"
            }),
        )
        .expect("seed llm_connection");

    let cfg = load_config(&env.db);
    assert_eq!(
        cfg["provider"]["type"].as_str(),
        Some("llama_cpp"),
        "saved llama_cpp type must not be flipped back to strata by the env/legacy layers, got {cfg}"
    );
    assert_eq!(
        cfg["provider"]["base_url"].as_str(),
        Some("http://192.168.2.128:8080/v1")
    );
    assert_eq!(
        cfg["provider"]["model"].as_str(),
        Some("swift-qwen4-35b-a3b-q4_k_xl")
    );

    // Reload must be stable (no cache/ordering flip-flop on subsequent loads).
    let cfg2 = load_config(&env.db);
    assert_eq!(cfg2["provider"]["type"].as_str(), Some("llama_cpp"));

    invalidate_config_cache();
    std::env::remove_var("AGY_LOCAL_CONFIG");
    std::env::remove_var("STRATA_HOST");
}

/// A saved connection whose payload carries no explicit `type` (pre-fix
/// profiles stored only a nested connection object) must not inherit the
/// env layer's strata assertion either — it falls back to the cfg value
/// without re-reading the just-written strata override.
#[test]
fn test_saved_connection_without_type_does_not_inherit_strata_from_env() {
    let _guard = common::ENV_TEST_LOCK.blocking_lock();
    scrub_legacy_env();
    let env = common::TestEnv::new();
    std::env::set_var("STRATA_HOST", "192.168.2.128");
    invalidate_config_cache();
    env.db
        .set_setting(
            "llm_connection",
            &json!({
                "base_url": "http://192.168.2.128:8080/v1",
                "model": "swift-qwen4-35b-a3b-q4_k_xl"
            }),
        )
        .expect("seed llm_connection");

    let cfg = load_config(&env.db);
    // The env layer's strata assertion is the only thing that could leak in;
    // the saved connection without a type must resolve to the default
    // (llama_cpp), NOT strata, so a typeless save never silently becomes
    // a Strata connection.
    assert_ne!(
        cfg["provider"]["type"].as_str(),
        Some("strata"),
        "typeless saved connection must not inherit strata from the env layer, got {cfg}"
    );
    assert_eq!(
        cfg["provider"]["base_url"].as_str(),
        Some("http://192.168.2.128:8080/v1")
    );

    invalidate_config_cache();
    std::env::remove_var("AGY_LOCAL_CONFIG");
    std::env::remove_var("STRATA_HOST");
}
