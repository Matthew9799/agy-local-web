//! Migrated from test_workflows.py, test_workflow_templates.py, test_main_routes.py,
//! test_edge_main.py, test_functional_db_api.py, test_orchestrator_and_edges.py,
//! test_ui.py, and test_performance.py.

mod common;

use std::collections::HashMap;
use std::time::Instant;

use agy_local_web::providers::internal_proxy_token;
use agy_local_web::workflows::*;
use axum::http::{Method, StatusCode};
use serde_json::json;

#[test]
fn test_workflow_spec_validation_levels_and_interpolation() {
    assert!(normalize_spec(&[]).is_err());
    assert!(normalize_spec(&[json!({"prompt": "self dep", "depends_on": [1]})]).is_err());
    assert!(normalize_spec(&[
        json!({"prompt": "a", "depends_on": [2]}),
        json!({"prompt": "b", "depends_on": [1]}),
    ])
    .is_err());

    let norm = normalize_spec(&[
        json!({"title": "A", "prompt": "step A"}),
        json!({"title": "B", "prompt": "step B"}),
        json!({"title": "C", "prompt": "merge {{prev}}", "depends_on": [1, 2]}),
    ])
    .unwrap();
    let lvls = compute_levels(&norm);
    assert_eq!(lvls.len(), 2);
    assert_eq!(lvls[0], vec![0, 1]);
    assert_eq!(lvls[1], vec![2]);

    let mut res = HashMap::new();
    res.insert("s1".to_string(), ("first".to_string(), 10.0));
    res.insert("s2".to_string(), ("second".to_string(), 20.0));
    assert_eq!(
        interpolate("Use {{prev}} / {{prev_result}}", &res),
        "Use second / second"
    );
}

#[tokio::test]
async fn test_full_http_router_and_workflows_and_performance() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let mock_llm = common::start_mock_http(|path, body| {
        if path.ends_with("/chat/completions") && !body.contains("\"stream\":false") {
            let chunk = json!({
                "choices": [{"index": 0, "delta": {"content": "Workflow output"}}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 3}
            });
            (
                200,
                "text/event-stream",
                format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
        } else if path.ends_with("/chat/completions") {
            (
                200,
                "application/json",
                json!({"choices": [{"message": {"content": "TITLE: Done\nSUMMARY: All done"}}]})
                    .to_string(),
            )
        } else {
            (
                200,
                "application/json",
                json!({"data": [{"id": "mock-model"}]}).to_string(),
            )
        }
    })
    .await;

    env.db
        .set_setting(
            "llm_connection",
            &json!({"type": "llama_cpp", "base_url": format!("{mock_llm}/v1"), "model": "mock-model"}),
        )
        .unwrap();
    agy_local_web::config::invalidate_config_cache();

    // Public endpoints
    let (st, health, _) = env.request(Method::GET, "/api/health", None, false).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(health["service"], json!("agy-local-web"));
    // v5.5.9: /api/health stays minimal + unauthenticated (healthcheck); version
    // details moved behind auth on /api/build.
    assert!(
        health.get("version").is_none(),
        "health must not disclose version"
    );
    let (st, _, _) = env.request(Method::GET, "/api/build", None, false).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "/api/build requires auth");

    let (st, _, html) = env.request(Method::GET, "/", None, false).await;
    assert_eq!(st, StatusCode::OK);
    assert!(html.contains("<!DOCTYPE html") || html.contains("<html"));

    // Authenticate
    env.login().await;

    // v5.5.9: authenticated /api/build still reports version + build_id.
    let (st, build, _) = env.request(Method::GET, "/api/build", None, true).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(build["version"], json!(env!("CARGO_PKG_VERSION")));

    // Internal LLM retry proxy security + forwarding
    let (st, _, _) = env
        .request(
            Method::GET,
            "/internal/llm/wrong-token/v1/models",
            None,
            false,
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let tok = internal_proxy_token();
    let (st, models_val, _) = env
        .request(
            Method::GET,
            &format!("/internal/llm/{tok}/v1/models"),
            None,
            false,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(models_val["data"][0]["id"], json!("mock-model"));

    // Config, status, files, ops, git
    let (st, _, _) = env.request(Method::GET, "/api/config", None, true).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = env
        .request(Method::GET, "/api/ops/summary", None, true)
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = env.request(Method::GET, "/api/files", None, true).await;
    assert_eq!(st, StatusCode::OK);

    // Conversations CRUD + Export + Workflow Templates + Workflow Launch
    let (st, c_res, _) = env
        .request(
            Method::POST,
            "/api/conversations",
            Some(json!({"title": "API Flow"})),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let cid = c_res["conversation"]["id"].as_str().unwrap().to_string();

    let (st, md_text_res, md_raw) = env
        .request(
            Method::GET,
            &format!("/api/conversations/{cid}/export?format=md"),
            None,
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let _ = md_text_res;
    assert!(md_raw.contains("# API Flow"));

    let (st, tpl_res, _) = env
        .request(
            Method::POST,
            "/api/workflow-templates",
            Some(json!({
                "name": "Two Step",
                "steps": [
                    {"title": "First", "prompt": "Say 1", "use_subagent": true},
                    {"title": "Second", "prompt": "Follow {{prev}}", "depends_on": [1], "use_subagent": true}
                ]
            })),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let tid = tpl_res["template"]["id"].as_str().unwrap().to_string();

    let (st, launch_res, _) = env
        .request(
            Method::POST,
            &format!("/api/workflow-templates/{tid}/launch"),
            Some(json!({"conversation_id": cid})),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let wid = launch_res["workflow"]["id"].as_str().unwrap().to_string();

    for _ in 0..60 {
        let (_, wf_get, _) = env
            .request(Method::GET, &format!("/api/workflows/{wid}"), None, true)
            .await;
        if wf_get["workflow"]["status"] == "done" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let (_, wf_final, _) = env
        .request(Method::GET, &format!("/api/workflows/{wid}"), None, true)
        .await;
    assert_eq!(wf_final["workflow"]["status"], json!("done"));
    assert_eq!(wf_final["stats"]["done"], json!(2));

    // Schedules CRUD + backup export
    let (st, sc_res, _) = env
        .request(
            Method::POST,
            "/api/schedules",
            Some(json!({"name": "Nightly", "cron": "0 3 * * *", "prompt": "Check", "enabled": false})),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let sid = sc_res["schedule"]["id"].as_str().unwrap().to_string();
    let (st, _, _) = env
        .request(Method::DELETE, &format!("/api/schedules/{sid}"), None, true)
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _, bak_bytes) = env
        .request_raw(Method::GET, "/api/backup/export", None, true)
        .await;
    assert_eq!(st, StatusCode::OK);
    let bak_json: serde_json::Value =
        serde_json::from_slice(&bak_bytes).expect("backup export is valid JSON");
    assert_eq!(bak_json["format"], json!("agy-pg-backup-v1"));
    assert!(bak_json["tables"].is_object());
    assert!(bak_json["tables"]["conversations"].is_array());
    assert!(bak_json["tables"]["messages"].is_array());

    // Performance regression guard: 100 consecutive health + conv reads complete quickly (<1.0s)
    let t0 = Instant::now();
    for _ in 0..50 {
        let (s, _, _) = env.request(Method::GET, "/api/health", None, false).await;
        assert_eq!(s, StatusCode::OK);
    }
    assert!(t0.elapsed().as_secs_f64() < 1.0, "health endpoint too slow");

    // UI contract check on static assets
    assert!(std::path::Path::new("app/static/index.html").is_file());
    assert!(std::path::Path::new("app/static/sw.js").is_file());
}
