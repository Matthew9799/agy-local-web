//! Migrated from test_cache_and_push.py, test_config_and_mcp.py, test_edge_config_mcp.py,
//! test_edge_cache_push_providers_strata.py, test_mocks.py, and test_strata_and_providers.py.

mod common;

use std::collections::BTreeMap;

use agy_local_web::cache::*;
use agy_local_web::config::*;
use agy_local_web::mcp::*;
use agy_local_web::providers::*;
use agy_local_web::push::*;
use agy_local_web::strata::*;
use serde_json::{json, Value};

#[test]
fn test_cache_ttl_and_prefix_delete() {
    cache_delete("");
    cache_set("alpha:1", json!({"x": 42}), 2.0);
    cache_set("alpha:2", json!({"y": 99}), 2.0);
    cache_set("beta:1", json!({"z": 7}), 2.0);
    assert_eq!(cache_get("alpha:1"), Some(json!({"x": 42})));
    cache_delete("alpha:");
    assert_eq!(cache_get("alpha:1"), None);
    assert_eq!(cache_get("alpha:2"), None);
    assert_eq!(cache_get("beta:1"), Some(json!({"z": 7})));
}

#[test]
fn test_config_presets_and_docker_loopback_rewrite() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();

    let presets = provider_presets();
    assert!(presets.get("llama_cpp").is_some());
    assert!(presets.get("ollama").is_some());
    assert!(presets.get("strata").is_some());
    assert!(presets.get("gemini").is_some());

    let cfg = load_config_cached(&env.db);
    assert!(cfg["provider"]["type"].is_string());

    env.db
        .set_setting(
            "llm_connection",
            &json!({"type": "ollama", "base_url": "http://127.0.0.1:11434/v1", "model": "qwen3:14b"}),
        )
        .unwrap();
    invalidate_config_cache();
    let cfg2 = load_config_cached(&env.db);
    assert_eq!(cfg2["provider"]["type"], json!("ollama"));
    assert_eq!(cfg2["provider"]["model"], json!("qwen3:14b"));

    std::env::set_var("IN_DOCKER", "1");
    assert_eq!(
        rewrite_loopback_for_docker("http://127.0.0.1:8080/v1"),
        "http://host.docker.internal:8080/v1"
    );
    std::env::remove_var("IN_DOCKER");
}

#[tokio::test]
async fn test_web_push_vapid_aes128gcm_and_pruning() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let pub_key = get_public_key(&env.db, "localhost");
    assert!(pub_key.len() > 40);

    // Generate valid client P-256 ECDH keypair + auth secret
    use rand_core::{OsRng, RngCore};
    let mut ua_sk_bytes = [0u8; 32];
    OsRng.fill_bytes(&mut ua_sk_bytes);
    let ua_sk = p256::SecretKey::from_slice(&ua_sk_bytes).unwrap();
    let ua_pub_b64 = base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        &ua_sk.public_key().to_sec1_bytes()[..],
    );
    let mut auth = [0u8; 16];
    OsRng.fill_bytes(&mut auth);
    let auth_b64 = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, auth);

    let mock_ep_ok = common::start_mock_http(|_, _| (201, "text/plain", String::new())).await;
    let mock_ep_gone = common::start_mock_http(|_, _| (410, "text/plain", String::new())).await;

    // Local mock push endpoints use http://127.0.0.1 — opt in explicitly for this test.
    std::env::set_var("AGY_ALLOW_INSECURE_PUSH", "1");
    add_subscription(
        &env.db,
        &json!({
            "endpoint": format!("{mock_ep_ok}/push/1"),
            "keys": {"p256dh": ua_pub_b64, "auth": auth_b64}
        }),
        "TestAgent",
        "localhost",
    )
    .unwrap();
    add_subscription(
        &env.db,
        &json!({
            "endpoint": format!("{mock_ep_gone}/push/2"),
            "keys": {"p256dh": ua_pub_b64, "auth": auth_b64}
        }),
        "TestAgent",
        "localhost",
    )
    .unwrap();

    let encrypted =
        encrypt_webpush_aes128gcm(&ua_pub_b64, &auth_b64, b"{\"title\":\"Hi\"}").unwrap();
    assert!(encrypted.len() > 86);

    let client = reqwest::Client::new();
    let res = send_push(&env.db, &client, "Done", "Body", "/", "t1", "localhost").await;
    std::env::remove_var("AGY_ALLOW_INSECURE_PUSH");
    assert_eq!(res["sent"], json!(1));
    assert_eq!(res["pruned"], json!(1));
    assert_eq!(list_subscriptions(&env.db).len(), 1);
}

#[test]
fn test_mcp_registry_import_and_scan() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();

    let imported = import_mcp_json_config(
        &json!({
            "mcpServers": {
                "notes": {"command": "python3", "args": ["-u", "notes_mcp.py"]},
                "remote": {"url": "http://127.0.0.1:9001/mcp"}
            }
        }),
        "test.json",
        true,
    );
    assert_eq!(imported.len(), 2);
    for s in &imported {
        upsert_server(&env.db, s);
    }
    let servers = list_servers(&env.db);
    assert!(servers.len() >= 2);
    let sid = servers[0]["id"].as_str().unwrap().to_string();
    assert!(set_server_enabled(&env.db, &sid, false).is_some());
    assert!(delete_server(&env.db, &sid));

    // Directory scan discovers .mcp.json
    let scan_dir = env.dir.path().join("mcp_scan");
    std::fs::create_dir_all(&scan_dir).unwrap();
    std::fs::write(
        scan_dir.join("test_mcp.py"),
        "from mcp.server.fastmcp import FastMCP\nmcp = FastMCP('demo')\n",
    )
    .unwrap();
    let out = scan_directories(&env.db, Some(&[scan_dir.to_string_lossy().to_string()]), 2);
    assert!(out["found_count"].as_u64().unwrap_or(0) >= 1);
}

#[tokio::test]
async fn test_strata_and_providers_mock_endpoints() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let (levels, def_lvl) = parse_reasoning_levels_from_template(
        "{% if reasoning_effort in ('low', 'medium', 'high') %}{% endif %}",
    );
    assert!(
        levels.iter().any(|l| l == "low")
            && levels.iter().any(|l| l == "medium")
            && levels.iter().any(|l| l == "high"),
        "expected parsed levels, got {levels:?} (default={def_lvl:?})"
    );

    assert_eq!(
        clean_model_display_name("/models/Qwen3-Coder-30B-A3B-Q4_K_M.gguf"),
        "Qwen3-Coder-30B-A3B-Q4_K_M"
    );

    let mock_llm = common::start_mock_http(|path, _| {
        if path.ends_with("/models") {
            (
                200,
                "application/json",
                json!({"data": [{"id": "qwen3-coder-32b", "meta": {"n_ctx_train": 131072}}]})
                    .to_string(),
            )
        } else if path.ends_with("/v1/status") {
            (
                200,
                "application/json",
                json!({
                    "state": "serving",
                    "model": {"id": "qwen3-coder-32b", "name": "Qwen3 Coder 32B"},
                    "context": {"native": 131072},
                    "machine": {"gpu": {"name": "RX 9070 XT"}}
                })
                .to_string(),
            )
        } else if path.ends_with("/slots") {
            (
                200,
                "application/json",
                json!([{"id": 0, "is_processing": false, "n_ctx": 131072, "n_past": 512}])
                    .to_string(),
            )
        } else {
            (200, "application/json", "{}".to_string())
        }
    })
    .await;

    let client = reqwest::Client::new();
    let listed = list_provider_models(
        &client,
        "llama_cpp",
        &format!("{mock_llm}/v1"),
        "",
        &BTreeMap::new(),
        3.0,
        None,
    )
    .await;
    assert_eq!(listed["ok"], json!(true));
    assert_eq!(listed["models"][0], json!("qwen3-coder-32b"));

    let cfg = json!({
        "provider": {"type": "llama_cpp", "base_url": format!("{mock_llm}/v1"), "model": "qwen3-coder-32b"},
        "desktop": {"host": "127.0.0.1", "port": 1234},
        "proxy": {"direct_url": format!("{mock_llm}/v1")},
        "strata": {"base_url": mock_llm}
    });
    let st = get_unified_status(&client, &cfg, "").await;
    assert_eq!(st["desktop_reachable"], json!(true));
    let _ = Value::Null;
    let _ = env;
}
