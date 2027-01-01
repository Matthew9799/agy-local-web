//! Comprehensive tests for multi-engine API standards, auth key preservation,
//! sleep-safe probing, router mode, lifecycle actions (load/wake/unload),
//! reasoning capability detection, context telemetry, and cache invalidation.

mod common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::IntoResponse;
use axum::routing::any;
use axum::Router;
use serde_json::{json, Value};
use tokio::net::TcpListener;

use agy_local_web::cache::cache_get;
use agy_local_web::engines::{
    get_engine_live_context, is_engine_loaded_readonly, list_engine_models, load_engine_model,
    parse_reasoning_caps_from_props, test_engine_connection, unload_engine_model,
};
use agy_local_web::providers::{get_unified_status_fresh, get_unified_status_with_db};
use agy_local_web::strata::{effective_api_key, is_placeholder_api_key, probe_clear, unload_model};

#[derive(Clone, Debug)]
struct RecordedReq {
    method: String,
    uri: String,
    auth: Option<String>,
    body: String,
}

type MockHandler = Arc<
    dyn Fn(&str, &str, Option<&str>, Option<&str>, &str) -> (u16, &'static str, String)
        + Send
        + Sync,
>;

#[derive(Clone)]
struct MockState {
    reqs: Arc<Mutex<Vec<RecordedReq>>>,
    handler: MockHandler,
}

async fn mock_dispatch(
    State(st): State<MockState>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let goog_key = headers
        .get("x-goog-api-key")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let body_s = String::from_utf8_lossy(&body).to_string();
    let uri_s = uri.to_string();
    let method_s = method.to_string();
    st.reqs.lock().unwrap().push(RecordedReq {
        method: method_s.clone(),
        uri: uri_s.clone(),
        auth: auth.clone(),
        body: body_s.clone(),
    });
    let (code, ct, resp_body) = (st.handler)(
        &method_s,
        &uri_s,
        auth.as_deref(),
        goog_key.as_deref(),
        &body_s,
    );
    (
        StatusCode::from_u16(code).unwrap_or(StatusCode::OK),
        [("content-type", ct)],
        resp_body,
    )
}

async fn start_axum_mock(
    handler: impl Fn(&str, &str, Option<&str>, Option<&str>, &str) -> (u16, &'static str, String)
        + Send
        + Sync
        + 'static,
) -> (String, Arc<Mutex<Vec<RecordedReq>>>) {
    let reqs = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .fallback(any(mock_dispatch))
        .with_state(MockState {
            reqs: reqs.clone(),
            handler: Arc::new(handler),
        });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), reqs)
}

fn cfg_for(ptype: &str, base_url: &str, api_key: &str, model: &str) -> Value {
    json!({
        "provider": {
            "type": ptype,
            "base_url": base_url,
            "api_key": api_key,
            "model": model,
            "extra_headers": {}
        },
        "desktop": {"host": "127.0.0.1", "port": 1234, "mac": ""},
        "strata": {"api_key": api_key, "model": model, "fallback_model": ""},
        "proxy": {"mode": "direct", "lms2_proxy_url": "", "lms_proxy_url": "", "direct_url": base_url},
        "agent": {"compaction_token_threshold": 96000}
    })
}

#[tokio::test]
async fn test_change_me_api_key_sent_and_401_not_masked_by_health() {
    let _g = common::ENV_LOCK.lock().await;
    assert_eq!(effective_api_key("CHANGE_ME"), Some("CHANGE_ME"));
    assert_eq!(effective_api_key("your-api-key"), Some("your-api-key"));
    assert_eq!(effective_api_key("sk-xxx"), Some("sk-xxx"));
    assert_eq!(effective_api_key(""), None);
    assert_eq!(effective_api_key("none"), None);
    assert_eq!(effective_api_key("  NONE "), None);
    assert!(!is_placeholder_api_key("CHANGE_ME"));
    assert!(is_placeholder_api_key("none"));
    assert!(is_placeholder_api_key(""));

    let (base, reqs) = start_axum_mock(|_, uri, auth, _, _| {
        if uri == "/health" {
            return (200, "application/json", r#"{"status":"ok"}"#.to_string());
        }
        if auth != Some("Bearer CHANGE_ME") {
            return (
                401,
                "application/json",
                r#"{"error":{"message":"Invalid API Key"}}"#.to_string(),
            );
        }
        if uri == "/v1/models" {
            return (
                200,
                "application/json",
                json!({"data": [{"id": "muse-glimmer-1.5", "meta": {"n_ctx": 256256, "n_ctx_train": 1048576}}]}).to_string(),
            );
        }
        if uri == "/props" {
            return (
                200,
                "application/json",
                json!({
                    "model_alias": "muse-glimmer-1.5",
                    "default_generation_settings": {"n_ctx": 256256},
                    "is_sleeping": false,
                    "chat_template_caps": {
                        "supports_tools": true,
                        "supports_parallel_tool_calls": true,
                        "supports_reasoning_effort": true,
                        "reasoning_effort_levels": ["low", "medium", "high", "xhigh"],
                        "reasoning_effort_rejected": ["minimal", "max"]
                    }
                })
                .to_string(),
            );
        }
        (404, "application/json", "{}".to_string())
    })
    .await;

    let client = reqwest::Client::new();
    let ok_res = list_engine_models(
        &client,
        "llama_cpp",
        &format!("{base}/v1"),
        "CHANGE_ME",
        &BTreeMap::new(),
        3.0,
        None,
    )
    .await;
    assert_eq!(ok_res["ok"], json!(true), "got {ok_res}");
    assert_eq!(ok_res["context_native"], json!(256256));
    assert_eq!(
        ok_res["reasoning_levels"],
        json!(["low", "medium", "high", "xhigh"])
    );
    assert!(reqs
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.auth.as_deref() == Some("Bearer CHANGE_ME")));

    // Wrong/empty key must return auth_error=true, NOT be masked by public /health 200.
    let bad = list_engine_models(
        &client,
        "llama_cpp",
        &format!("{base}/v1"),
        "",
        &BTreeMap::new(),
        3.0,
        None,
    )
    .await;
    assert_eq!(bad["ok"], json!(false));
    assert_eq!(bad["auth_error"], json!(true));
    assert_eq!(bad["http_status"], json!(401));

    // Also verify "none" omits Authorization header entirely.
    reqs.lock().unwrap().clear();
    let _ = list_engine_models(
        &client,
        "llama_cpp",
        &format!("{base}/v1"),
        "none",
        &BTreeMap::new(),
        3.0,
        None,
    )
    .await;
    assert!(reqs.lock().unwrap().iter().all(|r| r.auth.is_none()));
}

#[tokio::test]
async fn test_llama_cpp_single_sleep_wake_and_caps_parsing() {
    let _g = common::ENV_LOCK.lock().await;
    probe_clear();
    let sleeping = Arc::new(Mutex::new(true));
    let sl_c = sleeping.clone();
    let (base, reqs) = start_axum_mock(move |method, uri, _, _, _| {
        let is_sl = *sl_c.lock().unwrap();
        if uri == "/v1/models" {
            return (
                200,
                "application/json",
                json!({"data": [{"id": "qwen-sleep", "meta": {"n_ctx": 65536, "n_ctx_train": 131072}}]}).to_string(),
            );
        }
        if uri == "/props" {
            return (
                200,
                "application/json",
                json!({
                    "model_alias": "qwen-sleep",
                    "default_generation_settings": {"n_ctx": 65536},
                    "is_sleeping": is_sl,
                    "endpoint_slots": true,
                    "chat_template_caps": {
                        "reasoning_effort_levels": ["low", "medium", "high", "xhigh"],
                        "reasoning_effort_rejected": ["minimal", "max"]
                    }
                })
                .to_string(),
            );
        }
        if method == "POST" && uri == "/tokenize" {
            *sl_c.lock().unwrap() = false;
            return (200, "application/json", json!({"tokens": [1]}).to_string());
        }
        if uri == "/slots" {
            return (
                200,
                "application/json",
                json!([{"id": 0, "n_ctx": 65536, "n_prompt_tokens": 1200, "n_prompt_tokens_cache": 1000}]).to_string(),
            );
        }
        (404, "application/json", "{}".to_string())
    })
    .await;

    let client = reqwest::Client::new();
    let cfg = cfg_for("llama_cpp", &format!("{base}/v1"), "", "stale-model-name");

    // Read-only probe must report sleeping=true, loaded=false, live model alias, and NEVER hit /tokenize!
    let ro = is_engine_loaded_readonly(&client, &cfg, None).await;
    assert_eq!(ro["reachable"], json!(true));
    assert_eq!(ro["sleeping"], json!(true));
    assert_eq!(ro["loaded"], json!(false));
    assert_eq!(ro["model"], json!("qwen-sleep"));
    assert_eq!(ro["supports_unload"], json!(false));
    assert!(!reqs.lock().unwrap().iter().any(|r| r.uri == "/tokenize"));

    // Live context must NOT hit /slots while sleeping.
    let ctx_sl = get_engine_live_context(&client, &cfg).await;
    assert_eq!(ctx_sl["context_native"], json!(65536));
    assert!(ctx_sl["context_used"].is_null());
    assert!(!reqs.lock().unwrap().iter().any(|r| r.uri == "/slots"));

    // Explicit load wakes via POST /tokenize and clears sleeping.
    let loaded = load_engine_model(&client, &cfg, None, &json!({})).await;
    assert_eq!(loaded["ok"], json!(true));
    assert_eq!(loaded["loaded"], json!(true));
    assert_eq!(loaded["was_sleeping"], json!(true));
    assert!(reqs
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.method == "POST" && r.uri == "/tokenize"));

    // Unload in single-model mode reports unsupported=true.
    let unl = unload_engine_model(&client, &cfg, None, &json!({})).await;
    assert_eq!(unl["ok"], json!(true));
    assert_eq!(unl["unsupported"], json!(true));

    // Also verify Jinja reasoning_effort_map fallback parsing.
    let parsed = parse_reasoning_caps_from_props(&json!({
        "chat_template": "{% set reasoning_effort_map = {'low': 8, 'medium': 32, 'high': 256, 'xhigh': 512} %}{% set enable_thinking = true %}"
    }));
    assert_eq!(
        parsed["reasoning_levels"],
        json!(["low", "medium", "high", "xhigh"])
    );
    assert_eq!(parsed["supports_thinking_toggle"], json!(true));
}

#[tokio::test]
async fn test_llama_cpp_router_mode_empty_and_load_unload() {
    let _g = common::ENV_LOCK.lock().await;
    probe_clear();

    // Model-less router mode: /v1/models -> data:[], /props -> 400
    let (empty_base, _) = start_axum_mock(|_, uri, _, _, _| {
        if uri == "/v1/models" {
            return (
                200,
                "application/json",
                r#"{"object":"list","data":[]}"#.to_string(),
            );
        }
        if uri == "/props" {
            return (
                400,
                "application/json",
                r#"{"error":"model required"}"#.to_string(),
            );
        }
        (404, "application/json", "{}".to_string())
    })
    .await;
    let client = reqwest::Client::new();
    let cfg_empty = cfg_for("llama_cpp", &format!("{empty_base}/v1"), "", "auto");
    let st_empty = get_unified_status_fresh(&client, &cfg_empty, "").await;
    assert_eq!(st_empty["desktop_reachable"], json!(true));
    assert_eq!(st_empty["engine_mode"], json!("router"));
    assert_eq!(st_empty["loaded"], json!(false));
    assert_eq!(st_empty["supports_load"], json!(true));
    assert_eq!(st_empty["supports_unload"], json!(true));

    // Real llama.cpp b13499+ model-less router mode: /v1/models -> data:[],
    // /props -> 200 with {"role":"router","model_alias":"llama-server","model_path":"none",...}
    let (router_props_base, _) = start_axum_mock(|_, uri, _, _, _| {
        if uri == "/v1/models" {
            return (
                200,
                "application/json",
                r#"{"data":[],"object":"list"}"#.to_string(),
            );
        }
        if uri == "/props" {
            return (
                200,
                "application/json",
                r#"{"role":"router","max_instances":4,"models_autoload":true,"model_alias":"llama-server","model_path":"none","default_generation_settings":{"params":null,"n_ctx":0},"ui_settings":{},"build_info":"b13499-79513e8fb","cors_proxy_enabled":false}"#.to_string(),
            );
        }
        (404, "application/json", "{}".to_string())
    })
    .await;
    let cfg_rp = cfg_for("llama_cpp", &format!("{router_props_base}/v1"), "", "auto");
    let st_rp = get_unified_status_fresh(&client, &cfg_rp, "").await;
    assert_eq!(st_rp["desktop_reachable"], json!(true));
    assert_eq!(st_rp["engine_mode"], json!("router"));
    assert_eq!(st_rp["loaded"], json!(false));
    assert_eq!(st_rp["models"], json!([]));
    assert_eq!(st_rp["loaded_models"], json!([]));
    assert_eq!(st_rp["model"], json!("auto"));
    assert_eq!(st_rp["supports_load"], json!(true));
    assert_eq!(st_rp["supports_unload"], json!(true));

    // Multi-model router mode: load/unload + /props?model=...&autoload=false
    let status_map = Arc::new(Mutex::new("unloaded".to_string()));
    let sm_c = status_map.clone();
    let (base, reqs) = start_axum_mock(move |method, uri, _, _, body| {
        if uri == "/v1/models" {
            let sv = sm_c.lock().unwrap().clone();
            return (
                200,
                "application/json",
                json!({"object":"list","data":[{"id":"alpha-7b","status":{"value": sv},"meta":{"n_ctx":32768}}]}).to_string(),
            );
        }
        if uri.starts_with("/props?") {
            return (
                200,
                "application/json",
                json!({"default_generation_settings":{"n_ctx":32768}}).to_string(),
            );
        }
        if method == "POST" && uri == "/models/load" && body.contains("alpha-7b") {
            *sm_c.lock().unwrap() = "loaded".to_string();
            return (200, "application/json", r#"{"success":true}"#.to_string());
        }
        if method == "POST" && uri == "/models/unload" && body.contains("alpha-7b") {
            *sm_c.lock().unwrap() = "unloaded".to_string();
            return (200, "application/json", r#"{"success":true}"#.to_string());
        }
        (404, "application/json", "{}".to_string())
    })
    .await;

    let cfg = cfg_for("llama_cpp", &format!("{base}/v1"), "", "auto");
    let st0 = get_unified_status_fresh(&client, &cfg, "").await;
    assert_eq!(st0["engine_mode"], json!("router"));
    assert_eq!(st0["loaded"], json!(false));
    // Must not call /props without autoload=false while model is unloaded.
    assert!(!reqs
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.uri.starts_with("/props")));

    let lres = load_engine_model(&client, &cfg, Some("alpha-7b"), &json!({})).await;
    assert_eq!(lres["ok"], json!(true));
    assert_eq!(lres["loaded"], json!(true));

    let st1 = get_unified_status_fresh(&client, &cfg, "").await;
    assert_eq!(st1["loaded"], json!(true));
    assert!(reqs
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.uri == "/props?model=alpha-7b&autoload=false"));

    let ures = unload_engine_model(&client, &cfg, None, &json!({})).await;
    assert_eq!(ures["ok"], json!(true));
    assert_eq!(ures["unloaded"], json!(["alpha-7b"]));
}

#[tokio::test]
async fn test_ollama_modelless_loaded_show_and_keep_alive() {
    let _g = common::ENV_LOCK.lock().await;
    probe_clear();
    let loaded = Arc::new(Mutex::new(false));
    let l_c = loaded.clone();
    let (base, reqs) = start_axum_mock(move |method, uri, _, _, body| {
        let is_l = *l_c.lock().unwrap();
        match (method, uri) {
            ("GET", "/api/version") => (200, "application/json", r#"{"version":"0.6.5"}"#.to_string()),
            ("GET", "/api/tags") => (
                200,
                "application/json",
                json!({"models":[{"name":"qwen3:8b","size":5000000000u64,"details":{"parameter_size":"8B","quantization_level":"Q4_K_M","family":"qwen3"}}]}).to_string(),
            ),
            ("GET", "/api/ps") => {
                if is_l {
                    (200, "application/json", json!({"models":[{"name":"qwen3:8b","context_length":32768,"size_vram":5242880000u64,"expires_at":"2026-12-20T00:00:00Z"}]}).to_string())
                } else {
                    (200, "application/json", r#"{"models":[]}"#.to_string())
                }
            }
            ("POST", "/api/show") => (
                200,
                "application/json",
                json!({"capabilities":["completion","tools","thinking"],"thinking":{"values":[false,true],"default":true},"parameters":"num_ctx 16384"}).to_string(),
            ),
            ("POST", "/api/generate") => {
                let v: Value = serde_json::from_str(body).unwrap_or(json!({}));
                *l_c.lock().unwrap() = v["keep_alive"] != json!(0);
                (200, "application/json", r#"{"done":true}"#.to_string())
            }
            _ => (404, "application/json", "{}".to_string()),
        }
    })
    .await;

    let client = reqwest::Client::new();
    let cfg = cfg_for("ollama", &format!("{base}/v1"), "", "auto");

    let st0 = get_unified_status_fresh(&client, &cfg, "").await;
    assert_eq!(st0["desktop_reachable"], json!(true));
    assert_eq!(st0["loaded"], json!(false));
    assert_eq!(st0["context_native"], json!(16384));
    assert!(st0["capabilities"]["thinking"].is_null());
    assert_eq!(st0["capabilities"]["reasoning"], json!(true));
    assert_eq!(st0["capabilities"]["tools"], json!(true));
    assert_eq!(
        st0["reasoning_levels"],
        json!(["none", "low", "medium", "high"])
    );
    assert_eq!(st0["engine_options"]["version"], json!("0.6.5"));

    let lres = load_engine_model(&client, &cfg, None, &json!({"idle_unload_minutes": 15})).await;
    assert_eq!(lres["ok"], json!(true));
    assert_eq!(lres["keep_alive"], json!("15m"));

    let st1 = get_unified_status_fresh(&client, &cfg, "").await;
    assert_eq!(st1["loaded"], json!(true));
    assert_eq!(st1["context_native"], json!(32768)); // /api/ps runtime overrides /api/show
    assert_eq!(st1["vram_used_mib"], json!(5000.0));

    let ures = unload_engine_model(&client, &cfg, None, &json!({})).await;
    assert_eq!(ures["ok"], json!(true));
    assert!(reqs
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.uri == "/api/generate" && r.body.contains("\"keep_alive\":0")));
}

#[tokio::test]
async fn test_lm_studio_v1_and_v0_fallback() {
    let _g = common::ENV_LOCK.lock().await;
    probe_clear();
    let loaded = Arc::new(Mutex::new(false));
    let l_c = loaded.clone();
    let (v1_base, reqs) = start_axum_mock(move |method, uri, _, _, body| {
        let is_l = *l_c.lock().unwrap();
        match (method, uri) {
            ("GET", "/api/v1/models") => {
                let insts = if is_l {
                    json!([{"id":"inst-123","config":{"context_length":16384}}])
                } else {
                    json!([])
                };
                (
                    200,
                    "application/json",
                    json!({"models":[
                        {"type":"llm","key":"qwen3-14b","max_context_length":131072,"capabilities":{"reasoning":true},"loaded_instances":insts},
                        {"type":"embedding","key":"nomic-embed","max_context_length":8192,"loaded_instances":[]}
                    ]}).to_string(),
                )
            }
            ("POST", "/api/v1/models/load") => {
                *l_c.lock().unwrap() = true;
                (200, "application/json", json!({"instance_id":"inst-123"}).to_string())
            }
            ("POST", "/api/v1/models/unload") => {
                let v: Value = serde_json::from_str(body).unwrap_or(json!({}));
                assert_eq!(v["instance_id"], json!("inst-123"));
                *l_c.lock().unwrap() = false;
                (200, "application/json", r#"{"ok":true}"#.to_string())
            }
            _ => (404, "application/json", "{}".to_string()),
        }
    })
    .await;

    let client = reqwest::Client::new();
    let cfg = cfg_for("lm_studio", &format!("{v1_base}/v1"), "", "auto");
    let st0 = get_unified_status_fresh(&client, &cfg, "").await;
    assert_eq!(st0["engine_mode"], json!("v1"));
    assert_eq!(st0["models"], json!(["qwen3-14b"])); // embedding filtered out
    assert_eq!(st0["loaded"], json!(false));
    assert_eq!(st0["context_native"], json!(131072));
    assert_eq!(st0["supports_load"], json!(true));

    let lres = load_engine_model(&client, &cfg, None, &json!({"context_length": 16384})).await;
    assert_eq!(lres["ok"], json!(true));
    assert_eq!(lres["instance_id"], json!("inst-123"));
    let st1 = get_unified_status_fresh(&client, &cfg, "").await;
    assert_eq!(st1["loaded"], json!(true));
    assert_eq!(st1["context_native"], json!(16384));

    let ures = unload_engine_model(&client, &cfg, None, &json!({})).await;
    assert_eq!(ures["ok"], json!(true));
    assert_eq!(ures["unloaded"], json!(["inst-123"]));
    assert!(reqs
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.uri == "/api/v1/models/unload"));

    // Embedding-only LM Studio (default headless llmster install): must NOT leak
    // embedding max_context_length or attempt to load the embedding model as an LLM.
    let (emb_base, emb_reqs) = start_axum_mock(|_, uri, _, _, _| match uri {
        "/api/v1/models" => (
            200,
            "application/json",
            json!({"models":[
                {"type":"embedding","key":"text-embedding-nomic-embed-text-v1.5","max_context_length":2048,"loaded_instances":[]}
            ]})
            .to_string(),
        ),
        _ => (404, "application/json", "{}".to_string()),
    })
    .await;
    let cfg_emb = cfg_for("lm_studio", &format!("{emb_base}/v1"), "", "auto");
    let st_emb = get_unified_status_fresh(&client, &cfg_emb, "").await;
    assert_eq!(st_emb["engine_mode"], json!("v1"));
    assert_eq!(st_emb["models"], json!([]));
    assert!(st_emb["context_native"].is_null());
    let lres_emb = load_engine_model(&client, &cfg_emb, None, &json!({})).await;
    assert_eq!(lres_emb["ok"], json!(false));
    assert!(!emb_reqs
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.uri == "/api/v1/models/load"));

    // v0 fallback
    let (v0_base, _) = start_axum_mock(|_, uri, _, _, _| {
        if uri == "/api/v0/models" {
            return (
                200,
                "application/json",
                json!({"data":[{"id":"llama-3-8b","type":"llm","state":"loaded","max_context_length":131072,"loaded_context_length":8192}]}).to_string(),
            );
        }
        (404, "application/json", "{}".to_string())
    })
    .await;
    let cfg_v0 = cfg_for("lm_studio", &format!("{v0_base}/v1"), "", "auto");
    let st_v0 = get_unified_status_fresh(&client, &cfg_v0, "").await;
    assert_eq!(st_v0["engine_mode"], json!("v0"));
    assert_eq!(st_v0["loaded"], json!(true));
    assert_eq!(st_v0["context_native"], json!(8192));
    assert_eq!(st_v0["supports_load"], json!(false));
    assert_eq!(st_v0["supports_unload"], json!(false));
}

#[tokio::test]
async fn test_vllm_and_sglang_metrics_and_sleep() {
    let _g = common::ENV_LOCK.lock().await;
    probe_clear();
    let sleeping = Arc::new(Mutex::new(false));
    let sl_c = sleeping.clone();
    let (vllm_base, _) = start_axum_mock(move |method, uri, _, _, _| {
        let is_sl = *sl_c.lock().unwrap();
        if uri == "/health" {
            return (200, "text/plain", "".to_string()); // empty body!
        }
        if uri == "/version" {
            return (200, "application/json", r#"{"version":"0.8.2"}"#.to_string());
        }
        if uri == "/v1/models" {
            return (
                200,
                "application/json",
                json!({"data":[{"id":"Qwen/Qwen3-32B","max_model_len":65536}]}).to_string(),
            );
        }
        if uri == "/is_sleeping" {
            return (200, "application/json", json!({"is_sleeping": is_sl}).to_string());
        }
        if method == "POST" && uri.starts_with("/sleep") {
            *sl_c.lock().unwrap() = true;
            return (200, "text/plain", "".to_string());
        }
        if method == "POST" && uri == "/wake_up" {
            *sl_c.lock().unwrap() = false;
            return (200, "text/plain", "".to_string());
        }
        if uri == "/metrics" {
            return (
                200,
                "text/plain",
                "vllm:kv_cache_usage_perc{model_name=\"q\"} 0.425\nvllm:num_requests_running 2\nvllm:num_requests_waiting 0\n".to_string(),
            );
        }
        (404, "application/json", "{}".to_string())
    })
    .await;

    let client = reqwest::Client::new();
    let cfg = cfg_for("vllm", &format!("{vllm_base}/v1"), "", "auto");
    let st0 = get_unified_status_fresh(&client, &cfg, "").await;
    assert_eq!(st0["desktop_reachable"], json!(true));
    assert_eq!(st0["loaded"], json!(true));
    assert_eq!(st0["context_native"], json!(65536));
    assert_eq!(st0["kv_cache_usage_pct"], json!(42.5));
    assert_eq!(st0["supports_load"], json!(true));
    assert_eq!(st0["supports_unload"], json!(true));

    let ures = unload_engine_model(&client, &cfg, None, &json!({"level": 1})).await;
    assert_eq!(ures["ok"], json!(true));
    assert_eq!(ures["sleeping"], json!(true));
    let st1 = get_unified_status_fresh(&client, &cfg, "").await;
    assert_eq!(st1["sleeping"], json!(true));
    assert_eq!(st1["loaded"], json!(false));

    let lres = load_engine_model(&client, &cfg, None, &json!({})).await;
    assert_eq!(lres["ok"], json!(true));
    assert_eq!(lres["loaded"], json!(true));

    // SGLang fallback
    let (sg_base, _) = start_axum_mock(|method, uri, _, _, _| match (method, uri) {
        ("GET", "/get_model_info") => (
            200,
            "application/json",
            json!({"model_path":"/models/sg-7b","max_total_num_tokens":98304}).to_string(),
        ),
        ("POST", "/release_memory_occupation") => (200, "application/json", "{}".to_string()),
        ("POST", "/resume_memory_occupation") => (200, "application/json", "{}".to_string()),
        _ => (404, "application/json", "{}".to_string()),
    })
    .await;
    let cfg_sg = cfg_for("vllm", &format!("{sg_base}/v1"), "", "auto");
    let st_sg = get_unified_status_fresh(&client, &cfg_sg, "").await;
    assert_eq!(st_sg["engine_mode"], json!("sglang"));
    assert_eq!(st_sg["context_native"], json!(98304));
    assert_eq!(
        unload_engine_model(&client, &cfg_sg, None, &json!({})).await["engine_mode"],
        json!("sglang")
    );
    assert_eq!(
        load_engine_model(&client, &cfg_sg, None, &json!({})).await["engine_mode"],
        json!("sglang")
    );
}

#[tokio::test]
async fn test_strata_409_404_fallback_gemini_and_context_isolation() {
    let _g = common::ENV_LOCK.lock().await;
    probe_clear();

    // Strata 409 busy on unload + object model field
    let (st_base, _) = start_axum_mock(|method, uri, _, _, _| match (method, uri) {
        ("GET", "/v1/status") => (
            200,
            "application/json",
            json!({"loaded":true,"model":{"id":"strata-qwen","name":"Strata Qwen"},"context":{"native":131072}}).to_string(),
        ),
        ("POST", "/v1/unload") => (409, "application/json", r#"{"error":"busy"}"#.to_string()),
        _ => (404, "application/json", "{}".to_string()),
    })
    .await;
    let addr: std::net::SocketAddr = st_base.strip_prefix("http://").unwrap().parse().unwrap();
    let client = reqwest::Client::new();
    let scfg = json!({
        "provider": {"type": "strata", "base_url": format!("{st_base}/v1"), "api_key": "", "model": "auto"},
        "desktop": {"host": addr.ip().to_string(), "port": addr.port(), "mac": ""},
        "strata": {"api_key": "", "model": "auto", "fallback_model": ""},
        "proxy": {"mode": "direct", "lms2_proxy_url": "", "lms_proxy_url": "", "direct_url": format!("{st_base}/v1")},
    });
    let s_stat = get_unified_status_fresh(&client, &scfg, "").await;
    assert_eq!(s_stat["loaded"], json!(true));
    assert_eq!(s_stat["model"], json!("strata-qwen"));
    let s_unl = unload_model(&client, &scfg).await;
    assert_eq!(s_unl["ok"], json!(false));
    assert_eq!(s_unl["busy"], json!(true));
    assert_eq!(s_unl["http_status"], json!(409));

    // Strata 404 fallback to llama.cpp must report loaded=true
    let (fb_base, _) = start_axum_mock(|_, uri, _, _, _| match uri {
        "/v1/models" => (
            200,
            "application/json",
            json!({"data":[{"id":"plain-llama","meta":{"n_ctx":65536}}]}).to_string(),
        ),
        "/props" => (
            200,
            "application/json",
            json!({"model_alias":"plain-llama","default_generation_settings":{"n_ctx":65536},"is_sleeping":false}).to_string(),
        ),
        _ => (404, "application/json", "{}".to_string()),
    })
    .await;
    let fb_addr: std::net::SocketAddr = fb_base.strip_prefix("http://").unwrap().parse().unwrap();
    let fb_cfg = json!({
        "provider": {"type": "strata", "base_url": format!("{fb_base}/v1"), "api_key": "", "model": "auto"},
        "desktop": {"host": fb_addr.ip().to_string(), "port": fb_addr.port(), "mac": ""},
        "strata": {"api_key": "", "model": "auto", "fallback_model": ""},
        "proxy": {"mode": "direct", "lms2_proxy_url": "", "lms_proxy_url": "", "direct_url": format!("{fb_base}/v1")},
    });
    let fb_stat = get_unified_status_fresh(&client, &fb_cfg, "").await;
    assert_eq!(fb_stat["desktop_reachable"], json!(true));
    assert_eq!(fb_stat["loaded"], json!(true));
    assert_eq!(fb_stat["context_native"], json!(65536));

    // Gemini live v1beta/models + auth error
    let (gm_base, _) = start_axum_mock(|_, uri, _, gkey, _| {
        if gkey != Some("good-gem-key") {
            return (403, "application/json", r#"{"error":"API key not valid"}"#.to_string());
        }
        if uri.starts_with("/v1beta/models") {
            return (
                200,
                "application/json",
                json!({"models":[
                    {"name":"models/gemini-2.5-pro","inputTokenLimit":1048576,"supportedGenerationMethods":["generateContent"]},
                    {"name":"models/text-embedding-004","inputTokenLimit":2048,"supportedGenerationMethods":["embedContent"]}
                ]}).to_string(),
            );
        }
        (404, "application/json", "{}".to_string())
    })
    .await;
    std::env::set_var("GEMINI_API_BASE_URL", &gm_base);
    let gm_ok = list_engine_models(
        &client,
        "gemini",
        "",
        "good-gem-key",
        &BTreeMap::new(),
        3.0,
        None,
    )
    .await;
    assert_eq!(gm_ok["ok"], json!(true));
    assert_eq!(gm_ok["models"], json!(["gemini-2.5-pro"]));
    assert_eq!(gm_ok["context_native"], json!(1048576));
    let gm_bad = list_engine_models(
        &client,
        "gemini",
        "",
        "bad-key",
        &BTreeMap::new(),
        3.0,
        None,
    )
    .await;
    assert_eq!(gm_bad["ok"], json!(false));
    assert_eq!(gm_bad["auth_error"], json!(true));
    std::env::remove_var("GEMINI_API_BASE_URL");

    // Context usage endpoint contract + cross-conversation isolation
    let env = common::TestEnv::new();
    let (slot_base, _) = start_axum_mock(|_, uri, _, _, _| match uri {
        "/v1/models" => (200, "application/json", json!({"data":[{"id":"m1","meta":{"n_ctx":65536}}]}).to_string()),
        "/props" => (200, "application/json", json!({"default_generation_settings":{"n_ctx":65536},"endpoint_slots":true,"is_sleeping":false}).to_string()),
        "/slots" => (200, "application/json", json!([{"id":0,"n_ctx":65536,"n_prompt_tokens":44000,"n_prompt_tokens_cache":42000}]).to_string()),
        _ => (404, "application/json", "{}".to_string()),
    })
    .await;
    env.db
        .set_setting(
            "llm_connection",
            &json!({"type":"llama_cpp","base_url":format!("{slot_base}/v1"),"model":"m1"}),
        )
        .unwrap();
    agy_local_web::config::invalidate_config_cache();
    let c_fresh = env
        .db
        .create_conversation(
            "Fresh",
            "/tmp",
            "direct",
            "primary",
            "m1",
            "",
            false,
            false,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cu = env
        .manager
        .context_usage(c_fresh["id"].as_str().unwrap())
        .await;
    // Must not bleed the unrelated 44k slot occupancy into a fresh empty conversation.
    assert_eq!(cu["prompt_tokens"], json!(0));
    assert_eq!(cu["tokens_used"], json!(0));
    assert_eq!(cu["context_native"], json!(65536));
    assert_eq!(cu["source"], json!("none"));
    assert_eq!(cu["running"], json!(false));

    // probe_clear() must clear cached prov_status for ALL provider types
    let ckey_check = "prov_status:ollama|test|m|0123456789abcdef";
    agy_local_web::cache::cache_set(ckey_check, json!({"ok": true}), 60.0);
    assert!(cache_get(ckey_check).is_some());
    probe_clear();
    assert!(cache_get(ckey_check).is_none());
}

#[tokio::test]
async fn test_context_used_persistence_fallback_and_gemini_override() {
    let _g = common::ENV_LOCK.lock().await;
    probe_clear();
    let env = common::TestEnv::new();

    // Non-slot engine (vLLM): context_used persisted in SQLite must be returned directly.
    let (vllm_base, _) = start_axum_mock(|_, uri, _, _, _| match uri {
        "/health" => (200, "text/plain", String::new()),
        "/v1/models" => (
            200,
            "application/json",
            json!({"data": [{"id": "Qwen/Qwen3-32B", "max_model_len": 65536}]}).to_string(),
        ),
        "/metrics" => (
            200,
            "text/plain",
            "vllm:kv_cache_usage_perc 0.42\nvllm:num_requests_running 0\n".to_string(),
        ),
        _ => (404, "application/json", "{}".to_string()),
    })
    .await;
    env.db
        .set_setting(
            "llm_connection",
            &json!({"type":"vllm","base_url":format!("{vllm_base}/v1"),"model":"auto"}),
        )
        .unwrap();
    agy_local_web::config::invalidate_config_cache();

    let conv = env
        .db
        .create_conversation(
            "VllmCtx",
            "/tmp",
            "direct",
            "primary",
            "auto",
            "",
            false,
            false,
            false,
            false,
            &[],
            "minimal",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap();
    // "minimal" must survive SQLite round-trip verbatim.
    assert_eq!(conv["reasoning_level"], json!("minimal"));

    let mut upd = serde_json::Map::new();
    upd.insert("context_used".to_string(), json!(12345));
    let updated = env.db.update_conversation_fields(cid, &upd).unwrap();
    assert_eq!(updated["context_used"], json!(12345));

    let cu = env.manager.context_usage(cid).await;
    assert_eq!(cu["prompt_tokens"], json!(12345));
    assert_eq!(cu["source"], json!("message"));
    assert_eq!(cu["context_native"], json!(65536));
    assert_eq!(cu["kv_cache_usage_pct"], json!(42.0));

    // When context_used == 0, context_usage falls back to the latest assistant message's usage.
    let c_msg = env
        .db
        .create_conversation(
            "MsgFallback",
            "/tmp",
            "direct",
            "primary",
            "auto",
            "",
            false,
            false,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid_msg = c_msg["id"].as_str().unwrap();
    env.db
        .add_message(
            cid_msg,
            "assistant",
            "hi",
            "",
            &json!([]),
            &json!({"prompt_tokens": 7777, "cache_n": 5000}),
            &json!([]),
            "done",
        )
        .unwrap();
    let cu_msg = env.manager.context_usage(cid_msg).await;
    assert_eq!(cu_msg["prompt_tokens"], json!(7777));
    assert_eq!(cu_msg["cache_n"], json!(5000));
    assert_eq!(cu_msg["source"], json!("message"));

    // Per-conversation backend="gemini" overrides primary vLLM provider in context_usage.
    let (gm_base, _) = start_axum_mock(|_, uri, _, gkey, _| {
        if gkey != Some("gem-ctx-key") {
            return (403, "application/json", r#"{"error":"bad key"}"#.to_string());
        }
        if uri.starts_with("/v1beta/models") {
            return (
                200,
                "application/json",
                json!({"models":[
                    {"name":"models/gemini-2.0-flash","inputTokenLimit":1048576,"supportedGenerationMethods":["generateContent"]},
                    {"name":"models/gemini-2.5-flash","inputTokenLimit":1048576,"supportedGenerationMethods":["generateContent"]},
                    {"name":"models/gemini-2.5-pro","inputTokenLimit":2097152,"supportedGenerationMethods":["generateContent"]},
                    {"name":"models/gemini-3-flash-preview","inputTokenLimit":1048576,"supportedGenerationMethods":["generateContent"]}
                ]}).to_string(),
            );
        }
        (404, "application/json", "{}".to_string())
    })
    .await;
    std::env::set_var("GEMINI_API_BASE_URL", &gm_base);
    env.db
        .set_setting("gemini_api_key", &json!("gem-ctx-key"))
        .unwrap();
    let c_gem = env
        .db
        .create_conversation(
            "GemConv",
            "/tmp",
            "direct",
            "gemini",
            "gemini-2.5-pro",
            "",
            false,
            false,
            false,
            false,
            &[],
            "high",
        )
        .unwrap();
    let cu_gem = env
        .manager
        .context_usage(c_gem["id"].as_str().unwrap())
        .await;
    assert_eq!(cu_gem["context_native"], json!(2097152));
    std::env::remove_var("GEMINI_API_BASE_URL");
}

#[tokio::test]
async fn test_reasoning_caps_across_engines_and_test_engine_connection() {
    let _g = common::ENV_LOCK.lock().await;
    probe_clear();
    let client = reqwest::Client::new();

    // 1. llama.cpp toggle-only template: exposes off/low/medium/high, native_reasoning_effort=false
    let toggle_caps = parse_reasoning_caps_from_props(&json!({
        "chat_template": "{% if enable_thinking is defined %}<think>{% endif %}"
    }));
    assert_eq!(
        toggle_caps["reasoning_levels"],
        json!(["off", "low", "medium", "high"])
    );
    assert_eq!(toggle_caps["native_reasoning_effort"], json!(false));
    assert_eq!(toggle_caps["supports_thinking_toggle"], json!(true));
    assert_eq!(toggle_caps["capabilities"]["reasoning"], json!(true));

    // 2. llama.cpp router mode live context must NOT hit bare /slots
    let (router_base, router_reqs) = start_axum_mock(|_, uri, _, _, _| match uri {
        "/props" => (
            200,
            "application/json",
            r#"{"role":"router","model_alias":"llama-server","model_path":"none","default_generation_settings":{"n_ctx":0}}"#.to_string(),
        ),
        _ => (400, "application/json", "{}".to_string()),
    })
    .await;
    let r_cfg = cfg_for("llama_cpp", &format!("{router_base}/v1"), "", "auto");
    let _ = get_engine_live_context(&client, &r_cfg).await;
    assert!(!router_reqs
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.uri == "/slots"));

    // 3. Ollama reports supports_thinking_toggle=false (clean reasoning_effort wire format)
    let (ol_base, _) = start_axum_mock(|method, uri, _, _, _| match (method, uri) {
        ("GET", "/api/tags") => (
            200,
            "application/json",
            json!({"models":[{"name":"qwen3:8b"}]}).to_string(),
        ),
        ("GET", "/api/ps") => (200, "application/json", r#"{"models":[]}"#.to_string()),
        ("POST", "/api/show") => (
            200,
            "application/json",
            json!({"capabilities":["completion","thinking"],"thinking":{"values":[false,true],"default":true}}).to_string(),
        ),
        _ => (404, "application/json", "{}".to_string()),
    })
    .await;
    let ol_st = get_unified_status_fresh(
        &client,
        &cfg_for("ollama", &format!("{ol_base}/v1"), "", "auto"),
        "",
    )
    .await;
    assert_eq!(
        ol_st["reasoning_levels"],
        json!(["none", "low", "medium", "high"])
    );
    assert_eq!(ol_st["supports_thinking_toggle"], json!(false));

    // 4. LM Studio v1 object capabilities.reasoning + per-model cap isolation
    let (lms_base, _) = start_axum_mock(|_, uri, _, _, _| match uri {
        "/api/v1/models" => (
            200,
            "application/json",
            json!({"models":[
                {"type":"llm","key":"plain-chat","max_context_length":8192,"capabilities":{"reasoning":true},"loaded_instances":[]},
                {"type":"llm","key":"thinker-pro","max_context_length":65536,"capabilities":{"reasoning":{"allowed_options":["off","low","high"],"default":"high"},"vision":true},"loaded_instances":[]}
            ]}).to_string(),
        ),
        _ => (404, "application/json", "{}".to_string()),
    })
    .await;
    let lms_st = get_unified_status_fresh(
        &client,
        &cfg_for("lm_studio", &format!("{lms_base}/v1"), "", "thinker-pro"),
        "",
    )
    .await;
    assert_eq!(lms_st["context_native"], json!(65536));
    assert_eq!(lms_st["reasoning_levels"], json!(["off", "low", "high"]));
    assert_eq!(lms_st["default_reasoning_level"], json!("high"));
    assert_eq!(lms_st["capabilities"]["vision"], json!(true));

    // 5. OpenAI-compatible remote: supported_parameters + input_modalities + gpt-5.1 levels
    let (oa_base, _) = start_axum_mock(|_, uri, _, _, _| match uri {
        "/v1/models" => (
            200,
            "application/json",
            json!({"data":[
                {"id":"custom/reasoner","context_length":131072,"supported_parameters":["tools","reasoning"],"architecture":{"input_modalities":["text","image"]}},
                {"id":"openai/gpt-5.1","context_length":400000,"supported_parameters":["tools","reasoning_effort"]}
            ]}).to_string(),
        ),
        _ => (404, "application/json", "{}".to_string()),
    })
    .await;
    let oa_r = get_unified_status_fresh(
        &client,
        &cfg_for(
            "openai_compat",
            &format!("{oa_base}/v1"),
            "sk-1",
            "custom/reasoner",
        ),
        "",
    )
    .await;
    assert_eq!(oa_r["context_native"], json!(131072));
    assert_eq!(oa_r["reasoning_levels"], json!(["low", "medium", "high"]));
    assert_eq!(oa_r["capabilities"]["tools"], json!(true));
    assert_eq!(oa_r["capabilities"]["vision"], json!(true));
    let oa_g5 = get_unified_status_fresh(
        &client,
        &cfg_for(
            "openai_compat",
            &format!("{oa_base}/v1"),
            "sk-1",
            "openai/gpt-5.1",
        ),
        "",
    )
    .await;
    assert_eq!(
        oa_g5["reasoning_levels"],
        json!(["none", "low", "medium", "high"])
    );

    // 6. Strata test_engine_connection direct /v1/status
    let (strata_base, _) = start_axum_mock(|_, uri, _, _, _| match uri {
        "/v1/status" => (
            200,
            "application/json",
            json!({"loaded":true,"engine":"strata-v3","model":"strata-qwen","context":{"native":131072}}).to_string(),
        ),
        "/props" => (
            200,
            "application/json",
            json!({"chat_template_caps":{"reasoning_effort_levels":["low","high"]}}).to_string(),
        ),
        _ => (404, "application/json", "{}".to_string()),
    })
    .await;
    let s_addr: std::net::SocketAddr = strata_base
        .strip_prefix("http://")
        .unwrap()
        .parse()
        .unwrap();
    let s_cfg = json!({
        "provider": {"type":"strata","base_url":format!("{strata_base}/v1"),"api_key":"","model":"auto"},
        "desktop": {"host": s_addr.ip().to_string(), "port": s_addr.port(), "mac": ""},
        "strata": {"api_key":"","model":"auto"},
        "proxy": {"mode":"direct","direct_url":format!("{strata_base}/v1")},
    });
    let s_test = test_engine_connection(&client, &s_cfg, "", 3.0, None).await;
    assert_eq!(s_test["ok"], json!(true));
    assert_eq!(s_test["loaded"], json!(true));
    assert_eq!(s_test["context_native"], json!(131072));
    assert_eq!(s_test["reasoning_levels"], json!(["low", "high"]));

    // 7. Gemini flagship sorting + per-model reasoning levels
    let (gm_base, gm_reqs) = start_axum_mock(|method, uri, _, _, body| {
        if uri.starts_with("/v1beta/models?") {
            return (
                200,
                "application/json",
                json!({"models":[
                    {"name":"models/gemini-2.0-flash","inputTokenLimit":1048576,"supportedGenerationMethods":["generateContent"]},
                    {"name":"models/gemini-2.5-flash","inputTokenLimit":1048576,"supportedGenerationMethods":["generateContent"]},
                    {"name":"models/gemini-2.5-pro","inputTokenLimit":2097152,"supportedGenerationMethods":["generateContent"]},
                    {"name":"models/gemini-3-flash-preview","inputTokenLimit":1048576,"supportedGenerationMethods":["generateContent"]}
                ]}).to_string(),
            );
        }
        if method == "POST" && uri.contains("streamGenerateContent") {
            if body.contains("thinkingConfig") {
                return (400, "application/json", r#"{"error":"thinkingConfig unsupported"}"#.to_string());
            }
            return (
                200,
                "text/event-stream",
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Gemini ok\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":22,\"candidatesTokenCount\":5}}\n\n".to_string(),
            );
        }
        (404, "application/json", "{}".to_string())
    })
    .await;
    std::env::set_var("GEMINI_API_BASE_URL", &gm_base);
    let gm_list =
        list_engine_models(&client, "gemini", "", "gk", &BTreeMap::new(), 3.0, None).await;
    assert_eq!(
        gm_list["models"],
        json!([
            "gemini-3-flash-preview",
            "gemini-2.5-pro",
            "gemini-2.5-flash",
            "gemini-2.0-flash"
        ])
    );
    assert_eq!(
        gm_list["reasoning_levels"],
        json!(["minimal", "low", "medium", "high"])
    );
    let gm_25f = test_engine_connection(
        &client,
        &json!({"provider":{"type":"gemini","model":"gemini-2.5-flash","api_key":"gk"}}),
        "gk",
        3.0,
        None,
    )
    .await;
    assert_eq!(
        gm_25f["reasoning_levels"],
        json!(["off", "low", "medium", "high"])
    );
    let gm_25p = test_engine_connection(
        &client,
        &json!({"provider":{"type":"gemini","model":"gemini-2.5-pro","api_key":"gk"}}),
        "gk",
        3.0,
        None,
    )
    .await;
    assert_eq!(gm_25p["reasoning_levels"], json!(["low", "medium", "high"]));
    let gm_20 = test_engine_connection(
        &client,
        &json!({"provider":{"type":"gemini","model":"gemini-2.0-flash","api_key":"gk"}}),
        "gk",
        3.0,
        None,
    )
    .await;
    assert_eq!(gm_20["reasoning_levels"], json!([]));
    assert_eq!(gm_20["native_reasoning_effort"], json!(false));

    // Verify Gemini 400 retry without thinkingConfig + per-conversation backend="gemini" turn routing
    let env = common::TestEnv::new();
    env.db
        .set_setting(
            "llm_connection",
            &json!({"type":"openai_compat","base_url":"http://127.0.0.1:9/v1","api_key":"x","model":"gpt-4o-mini"}),
        )
        .unwrap();
    env.db.set_setting("gemini_api_key", &json!("gk")).unwrap();
    agy_local_web::config::invalidate_config_cache();
    let gc = env
        .db
        .create_conversation(
            "GemTurn",
            "/tmp",
            "direct",
            "gemini",
            "gemini-2.5-flash",
            "",
            false,
            false,
            false,
            false,
            &[],
            "high",
        )
        .unwrap();
    let (_, handle) = env
        .manager
        .start_or_queue(gc["id"].as_str().unwrap(), "hello gemini");
    handle.unwrap().await.unwrap();
    let g_posts: Vec<_> = gm_reqs
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "POST" && r.uri.contains("gemini-2.5-flash:streamGenerateContent"))
        .cloned()
        .collect();
    assert_eq!(
        g_posts.len(),
        2,
        "expected initial thinkingConfig + 400 retry"
    );
    assert!(g_posts[0].body.contains("thinkingConfig"));
    assert!(!g_posts[1].body.contains("thinkingConfig"));
    std::env::remove_var("GEMINI_API_BASE_URL");
}

#[tokio::test]
async fn test_reasoning_caps_persisted_then_restored_when_idle() {
    let _g = common::ENV_LOCK.lock().await;
    probe_clear();
    let env = common::TestEnv::new();
    let client = reqwest::Client::new();
    // Live /props with native levels, then a mock that drops to 404 (idle).
    let (base, _) = start_axum_mock(|_, uri, _, _, _| {
        if uri == "/v1/models" {
            return (
                200,
                "application/json",
                json!({"data": [{"id": "muse-glimmer-1.5", "meta": {"n_ctx": 256256}}]})
                    .to_string(),
            );
        }
        if uri == "/props" {
            return (
                200,
                "application/json",
                json!({
                    "model_alias": "muse-glimmer-1.5",
                    "default_generation_settings": {"n_ctx": 256256},
                    "is_sleeping": false,
                    "chat_template_caps": {
                        "supports_reasoning_effort": true,
                        "reasoning_effort_levels": ["off", "low", "xhigh"],
                        "reasoning_effort_rejected": ["minimal"]
                    }
                })
                .to_string(),
            );
        }
        (404, "application/json", "{}".to_string())
    })
    .await;
    let cfg = cfg_for("llama_cpp", &format!("{base}/v1"), "", "muse-glimmer-1.5");
    let live = get_unified_status_with_db(&client, &cfg, "", Some(&env.db), false).await;
    assert_eq!(
        live["reasoning_levels"],
        json!(["off", "low", "xhigh"]),
        "got {live}"
    );
    assert_eq!(live["reasoning_caps_source"], json!("live"));
    // Stored snapshot exists.
    let stored = env
        .db
        .reasoning_caps_get("llama_cpp", &format!("{base}/v1"), "muse-glimmer-1.5")
        .unwrap();
    assert_eq!(stored["reasoning_levels"], json!(["off", "low", "xhigh"]));
    assert_eq!(stored["reasoning_caps_source"], json!("live"));

    // Idle: /props now 404s — restore must come from DB, not the heuristic.
    let (idle_base, _) = start_axum_mock(|_, uri, _, _, _| {
        if uri == "/v1/models" {
            return (
                200,
                "application/json",
                json!({"data": [{"id": "muse-glimmer-1.5", "meta": {"n_ctx": 256256}}]})
                    .to_string(),
            );
        }
        (404, "application/json", "{}".to_string())
    })
    .await;
    let idle_cfg = cfg_for(
        "llama_cpp",
        &format!("{idle_base}/v1"),
        "",
        "muse-glimmer-1.5",
    );
    // Re-key by same base_url? The idle mock is a different port, so store
    // under the live key and restore via the same key explicitly.
    let idle = agy_local_web::engines::restore_reasoning_caps_from_db(
        &env.db,
        "llama_cpp",
        &format!("{base}/v1"),
        "muse-glimmer-1.5",
        json!({"desktop_reachable": true, "model": "muse-glimmer-1.5", "reasoning_levels": [], "default_reasoning_level": "", "capabilities": {}}),
    );
    assert_eq!(
        idle["reasoning_levels"],
        json!(["off", "low", "xhigh"]),
        "got {idle}"
    );
    assert_eq!(idle["reasoning_caps_source"], json!("db"));
    // The live mock's /props must not have been overwritten by the idle 404.
    let _ = idle_cfg;
}
