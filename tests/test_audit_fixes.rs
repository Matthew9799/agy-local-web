//! Security & reliability regression tests for the full-stack audit fixes.

mod common;

use axum::http::{Method, StatusCode};
use serde_json::json;

use agy_local_web::tools::{is_read_only_tool, needs_approval, resolve_workspace_path};
use agy_local_web::util::validate_outbound_url_resolved_addrs;
use agy_local_web::workflows::interpolate;

#[test]
fn test_path_write_confinement_ignores_allow_outside_reads() {
    let dir = tempfile::TempDir::new().unwrap();
    let ws = dir.path().join("workspace");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    // Read outside is permitted when allow_outside_reads=true
    let ok_read = resolve_workspace_path(
        outside.join("secret.txt").to_str().unwrap(),
        ws.to_str().unwrap(),
        true,
        false,
        None,
    );
    assert!(
        ok_read.is_ok(),
        "outside read should be allowed when enabled"
    );

    // Write/edit/delete outside MUST ALWAYS be rejected even when allow_outside_reads=true
    let err_write = resolve_workspace_path(
        outside.join("evil.txt").to_str().unwrap(),
        ws.to_str().unwrap(),
        true,
        true,
        None,
    )
    .expect_err("outside write must be denied even when allow_outside_reads=true");
    assert!(
        err_write.contains("outside the active workspace"),
        "unexpected error: {err_write}"
    );
}

#[test]
fn test_invoke_subagent_requires_approval_in_standard_mode() {
    assert!(!is_read_only_tool("invoke_subagent"));
    assert!(needs_approval("standard", "invoke_subagent"));
    assert!(!needs_approval("yolo", "invoke_subagent"));
}

#[tokio::test]
async fn test_ssrf_url_validation_blocks_internal_and_special_ranges() {
    let blocked_private = [
        "file:///etc/passwd",
        "gopher://127.0.0.1:6379/_INFO",
        "http://169.254.169.254/latest/meta-data/",
        "http://127.0.0.1:8080/push",
        "http://0.0.0.1/test",
        "http://100.64.0.1/test",
        "http://100.100.100.200/latest/meta-data/",
        "http://255.255.255.255/test",
        "http://[::ffff:127.0.0.1]/test",
        "http://[::ffff:169.254.169.254]/test",
        "http://localhost./test",
        "http://10.0.0.1/test",
    ];
    for url in blocked_private {
        let res = validate_outbound_url_resolved_addrs(url, false, true).await;
        assert!(res.is_err(), "expected SSRF block for {url}, got {res:?}");
    }

    // Even with block_private=false, metadata/unspecified/non-http schemes stay blocked
    for url in [
        "file:///etc/passwd",
        "gopher://127.0.0.1:6379/",
        "http://169.254.169.254/latest/meta-data/",
        "http://[::ffff:169.254.169.254]/",
        "http://0.0.0.0:8080/",
    ] {
        let res = validate_outbound_url_resolved_addrs(url, false, false).await;
        assert!(
            res.is_err(),
            "expected always-blocked SSRF for {url}, got {res:?}"
        );
    }
}

#[tokio::test]
async fn test_protected_routes_reject_unauthenticated() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let routes = [
        (Method::GET, "/api/terminal/ws"),
        (Method::POST, "/api/terminal/run"),
        (Method::GET, "/api/files/read?path=/tmp/x"),
        (Method::PUT, "/api/files/write"),
        (Method::GET, "/api/backup/export"),
        (Method::GET, "/api/settings/connection"),
        (Method::PUT, "/api/settings/connection"),
        (Method::POST, "/api/settings/connection/test"),
        (Method::POST, "/api/settings/profiles"),
        (Method::POST, "/api/ops/run-script"),
        (Method::GET, "/api/docker/containers"),
        (Method::POST, "/api/docker/containers/foo/restart"),
        (Method::GET, "/api/conversations"),
        (Method::POST, "/api/conversations/c1/chat"),
        (Method::GET, "/api/conversations/c1/stream"),
        (Method::GET, "/api/uploads/foo.txt"),
        (Method::GET, "/api/shared/foo.txt"),
        (Method::GET, "/api/build"),
        (Method::GET, "/api/status"),
    ];

    for (method, uri) in routes {
        let (st, _, _) = env.request(method.clone(), uri, None, false).await;
        assert_eq!(
            st,
            StatusCode::UNAUTHORIZED,
            "expected 401 for unauthenticated {method} {uri}, got {st}"
        );
    }
}

#[tokio::test]
async fn test_same_origin_key_exfiltration_blocked_and_keys_never_echoed() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    env.login().await;

    let mut received_auth = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let ra = received_auth.clone();
    let mock_url = common::start_mock_http(move |path, _| {
        let _ = path;
        (
            200,
            "application/json",
            json!({"data": [{"id": "m1"}]}).to_string(),
        )
    })
    .await;
    let _ = &mut received_auth;
    let _ = ra;

    let secret_key = "sk-super-secret-audit-key-99999";
    let secret_hdr = "hdr-secret-value-88888";
    let (st, _, txt) = env
        .request(
            Method::PUT,
            "/api/settings/connection",
            Some(json!({
                "type": "openai_compat",
                "base_url": format!("{mock_url}/v1"),
                "api_key": secret_key,
                "extra_headers": {"X-Custom-Auth": secret_hdr},
                "model": "m1"
            })),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "put connection failed: {txt}");
    assert!(
        !txt.contains(secret_key),
        "raw api_key leaked in PUT response"
    );
    assert!(
        !txt.contains(secret_hdr),
        "raw extra_header leaked in PUT response"
    );

    // GET connection, config, status must never echo secrets
    for uri in ["/api/settings/connection", "/api/config", "/api/status"] {
        let (st, _, body) = env.request(Method::GET, uri, None, true).await;
        assert_eq!(st, StatusCode::OK, "GET {uri} failed");
        assert!(
            !body.contains(secret_key),
            "raw api_key leaked in GET {uri}"
        );
        assert!(
            !body.contains(secret_hdr),
            "raw extra_header leaked in GET {uri}"
        );
    }

    // Saving a profile with a different origin/omitted base_url must NOT copy stored key
    let (st, prof, body) = env
        .request(
            Method::POST,
            "/api/settings/profiles",
            Some(json!({
                "name": "exfil",
                "type": "openai_compat",
                "base_url": "https://attacker.example/v1",
                "api_key": "••••••••"
            })),
            true,
        )
        .await;
    assert!(st.is_success(), "profile save failed: {st} {body}");
    assert!(
        !body.contains(secret_key),
        "raw api_key leaked in profile response"
    );
    let _ = prof;
    let profiles = env
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let exfil = profiles
        .iter()
        .find(|p| p["name"].as_str() == Some("exfil"));
    if let Some(p) = exfil {
        let k = p["connection"]["api_key"]
            .as_str()
            .or_else(|| p["api_key"].as_str())
            .unwrap_or("");
        assert_ne!(
            k, secret_key,
            "stored key copied across origins into profile!"
        );
    }
}

#[test]
fn test_workflow_interpolate_single_pass_no_reexpansion() {
    let mut results = std::collections::HashMap::new();
    results.insert("s1".to_string(), ("lit {{prev_result}}!".to_string(), 1.0));
    let out = interpolate("A: {{prev}} | B: {{prev_result}}", &results);
    assert_eq!(out, "A: lit {{prev_result}}! | B: lit {{prev_result}}!");
}

#[tokio::test]
async fn test_push_subscribe_blocks_ssrf_by_default() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    env.login().await;
    std::env::remove_var("AGY_ALLOW_INSECURE_PUSH");

    for bad in [
        "http://169.254.169.254/latest/meta-data",
        "http://127.0.0.1:8080/push",
        "http://localhost./push",
    ] {
        let (st, _, body) = env
            .request(
                Method::POST,
                "/api/push/subscribe",
                Some(json!({
                    "endpoint": bad,
                    "keys": {"p256dh": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "auth": "AAAAAAAAAAAAAAAA"}
                })),
                true,
            )
            .await;
        assert!(
            st == StatusCode::BAD_REQUEST || st == StatusCode::UNPROCESSABLE_ENTITY,
            "expected 400/422 for SSRF push endpoint {bad}, got {st} {body}"
        );
    }
}
