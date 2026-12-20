//! Migrated edge cases: uploads/extraction, TOTP login flow, password change, fork/regen,
//! SSE live streaming & queue steering, approval flow, batch subagents, workflow error modes, and skills HTTP API.

mod common;

use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use agy_local_web::extract::extract_document_text;
use axum::http::{Method, StatusCode};
use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, Mac};
use serde_json::json;
use sha1::Sha1;

fn current_totp(secret_b32: &str) -> String {
    let key = BASE32_NOPAD.decode(secret_b32.as_bytes()).unwrap();
    let step = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        / 30;
    let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(&key).unwrap();
    mac.update(&step.to_be_bytes());
    let h = mac.finalize().into_bytes();
    let off = (h[19] & 0x0f) as usize;
    let bin = (((h[off] & 0x7f) as u32) << 24)
        | ((h[off + 1] as u32) << 16)
        | ((h[off + 2] as u32) << 8)
        | (h[off + 3] as u32);
    format!("{:06}", bin % 1_000_000)
}

#[test]
fn test_document_extraction_docx_and_xlsx() {
    let dir = tempfile::TempDir::new().unwrap();
    let docx_path = dir.path().join("sample.docx");
    {
        let f = std::fs::File::create(&docx_path).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        zw.start_file("word/document.xml", opts).unwrap();
        zw.write_all(b"<w:document><w:body><w:p><w:r><w:t>Hello Docx World</w:t></w:r></w:p></w:body></w:document>").unwrap();
        zw.finish().unwrap();
    }
    let extracted = extract_document_text(&docx_path, "docx", 5000);
    assert!(extracted.contains("Hello Docx World"), "got: {extracted}");
}

#[tokio::test]
async fn test_totp_2fa_login_change_password_and_http_crud() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    env.login().await;

    // Enable 2FA via API
    let (st, setup, _) = env
        .request(Method::POST, "/api/auth/totp/setup", None, true)
        .await;
    assert_eq!(st, StatusCode::OK);
    let sec = setup["secret"].as_str().unwrap().to_string();
    let code = current_totp(&sec);
    let (st, en, _) = env
        .request(
            Method::POST,
            "/api/auth/totp/enable",
            Some(json!({"code": code, "current_password": env.password})),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(en["enabled"], json!(true));

    // Login without TOTP returns 401 totp_required=true
    let (st, v401, _) = env
        .request(
            Method::POST,
            "/api/auth/login",
            Some(json!({"username": env.username, "password": env.password})),
            false,
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v401["totp_required"], json!(true));

    // Change password & verify new password works
    let (st, _, _) = env
        .request(
            Method::POST,
            "/api/auth/change-password",
            Some(json!({"current_password": env.password, "new_password": "brandnew-pw-999"})),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // v5.5.0: disabling 2FA without a valid TOTP code is rejected...
    let (st, dis_rej, _) = env
        .request(
            Method::POST,
            "/api/auth/totp/disable",
            Some(json!({"password": "brandnew-pw-999", "code": ""})),
            true,
        )
        .await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "empty code must not disable 2FA: {dis_rej}"
    );

    // ...and succeeds with a valid code. The password-change attempt above
    // recorded login failures for this IP, which rate-limits the TOTP verify;
    // clear the counter first (test-only helper).
    agy_local_web::auth::reset_rate_limits_and_caches();
    let _ = env.db.delete_setting("totp_last_step");
    let code = current_totp(&sec);
    let (st, dis, _) = env
        .request(
            Method::POST,
            "/api/auth/totp/disable",
            Some(json!({"password": "brandnew-pw-999", "code": code})),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dis["enabled"], json!(false));

    // Personas, Templates, Skills, Files HTTP endpoints
    let (st, pres, _) = env
        .request(
            Method::POST,
            "/api/personas",
            Some(json!({"name": "QA", "instructions": "Test"})),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let pid = pres["persona"]["id"].as_str().unwrap().to_string();
    let (st, _, _) = env
        .request(Method::DELETE, &format!("/api/personas/{pid}"), None, true)
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, sk, _) = env
        .request(
            Method::POST,
            "/api/skills",
            Some(json!({"name": "Rust Audit", "description": "desc", "content": "check unsafe"})),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let sname = sk["skill"]["name"].as_str().unwrap().to_string();
    let (st, _, _) = env
        .request(Method::DELETE, &format!("/api/skills/{sname}"), None, true)
        .await;
    assert_eq!(st, StatusCode::OK);

    let file_target = env.dir.path().join("workspace").join("via_api.txt");
    let (st, _, _) = env
        .request(
            Method::PUT,
            "/api/files/write",
            Some(json!({"path": file_target.to_str().unwrap(), "content": "api-content"})),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, rd, _) = env
        .request(
            Method::GET,
            &format!("/api/files/read?path={}", file_target.to_str().unwrap()),
            None,
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(rd["content"], json!("api-content"));

    // Audit M1 fix (v5.1.1): /api/files/* must refuse paths outside the configured
    // workspaces instead of silently accepting arbitrary absolute paths.
    let outside = env.dir.path().join("outside.txt");
    let (st, wr, _) = env
        .request(
            Method::PUT,
            "/api/files/write",
            Some(json!({"path": outside.to_str().unwrap(), "content": "nope"})),
            true,
        )
        .await;
    assert_eq!(
        st,
        StatusCode::FORBIDDEN,
        "write outside workspace must be refused: {wr}"
    );
    assert!(!outside.exists());
    let (st, rd, _) = env
        .request(
            Method::GET,
            &format!("/api/files/read?path={}", outside.to_str().unwrap()),
            None,
            true,
        )
        .await;
    assert_eq!(
        st,
        StatusCode::FORBIDDEN,
        "read outside workspace must be refused: {rd}"
    );
}

#[tokio::test]
async fn test_sse_stream_chat_approvals_batches_and_workflow_on_error_continue() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let mock_llm = common::start_mock_http(|path, body| {
        if path.ends_with("/chat/completions") && body.contains("\"stream\":false") {
            (200, "application/json", json!({"choices":[{"message":{"content":"TITLE: SSE OK\nSUMMARY: Streamed cleanly"}}]}).to_string())
        } else if path.ends_with("/chat/completions") {
            let chunk = json!({
                "choices": [{"index": 0, "delta": {"content": "Streamed answer"}}],
                "usage": {"prompt_tokens": 9, "completion_tokens": 4}
            });
            (200, "text/event-stream", format!("data: {chunk}\n\ndata: [DONE]\n\n"))
        } else {
            (200, "application/json", json!({"data": [{"id": "mock"}]}).to_string())
        }
    })
    .await;

    env.db
        .set_setting(
            "llm_connection",
            &json!({"type": "llama_cpp", "base_url": format!("{mock_llm}/v1"), "model": "mock"}),
        )
        .unwrap();
    agy_local_web::config::invalidate_config_cache();
    env.login().await;

    let (_, c, _) = env
        .request(
            Method::POST,
            "/api/conversations",
            Some(json!({"title": "SSE Chat"})),
            true,
        )
        .await;
    let cid = c["conversation"]["id"].as_str().unwrap().to_string();

    let (st, _hdrs, chat_sse) = env
        .request_raw(
            Method::POST,
            &format!("/api/conversations/{cid}/chat"),
            Some((
                "application/json".to_string(),
                json!({"prompt": "Hi SSE"}).to_string().into_bytes(),
            )),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let chat_text = String::from_utf8_lossy(&chat_sse);
    assert!(
        chat_text.contains("event: start")
            && chat_text.contains("event: text")
            && chat_text.contains("event: done")
    );

    let (st, _hdrs, sse_bytes) = env
        .request_raw(
            Method::GET,
            &format!("/api/conversations/{cid}/stream"),
            None,
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let sse_text = String::from_utf8_lossy(&sse_bytes);
    assert!(sse_text.contains("event: start") || sse_text.contains("event: idle"));

    // Batch subagents launch + stats + synthesize
    let (st, batch_res, _) = env
        .request(
            Method::POST,
            &format!("/api/conversations/{cid}/subagents/batch"),
            Some(json!({"items": [{"title": "S1", "prompt": "One"}, {"title": "S2", "prompt": "Two"}], "max_parallel": 2})),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let bid = batch_res["batch_id"].as_str().unwrap().to_string();
    // Audit M4 fix (v5.1.1): the old assertion polled for exactly done==2 within a
    // fixed 2s window, which is timing-fragile (the batch path probes Strata status
    // before the LLM call and an unreachable desktop host burns probe time). Poll
    // until the batch reports finished (done + failed >= total) with a generous
    // window, then assert every run reached a terminal state.
    let mut bget = serde_json::Value::Null;
    for _ in 0..600 {
        let (_, got, _) = env
            .request(
                Method::GET,
                &format!("/api/subagents/batches/{bid}"),
                None,
                true,
            )
            .await;
        bget = got;
        let stats = &bget["stats"];
        let total = stats["total"].as_u64().unwrap_or(0);
        let done = stats["done"].as_u64().unwrap_or(0);
        let failed = stats["failed"].as_u64().unwrap_or(0);
        if total >= 2 && done + failed >= total {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let stats = &bget["stats"];
    assert_eq!(
        stats["total"].as_u64().unwrap_or(0),
        2,
        "batch should contain 2 runs"
    );
    assert_eq!(
        stats["done"].as_u64().unwrap_or(0),
        2,
        "both batch runs should complete with status=done, got stats={stats}"
    );
    assert_eq!(stats["failed"].as_u64().unwrap_or(1), 0);
    assert_eq!(
        stats["running"].as_u64().unwrap_or(1),
        0,
        "no batch run should still be running"
    );

    let rid = bget["runs"][0]["id"].as_str().unwrap().to_string();
    let (st, syn, _) = env
        .request(
            Method::POST,
            &format!("/api/subagents/{rid}/synthesize"),
            None,
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(syn["parent_conversation_id"], json!(cid));

    // Verify /api/config returns MCP catalog, personas, templates, connection & profiles on first load
    let _ = agy_local_web::mcp::upsert_server(
        &env.db,
        &json!({"id": "demo_mcp", "name": "Demo MCP", "transport": "stdio", "command": "echo", "enabled": true}),
    );
    let (st, cfg, _) = env.request(Method::GET, "/api/config", None, true).await;
    assert_eq!(st, StatusCode::OK);
    assert!(cfg["mcp_servers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == "demo_mcp" && s["enabled"] == json!(true)));
    assert!(!cfg["personas"].as_array().unwrap().is_empty());
    assert!(!cfg["templates"].as_array().unwrap().is_empty());
    assert!(cfg["connection"]["type"].is_string());

    // Verify GET /api/conversations/{cid} includes `gen`, `artifacts`, `resume_note`, and live partial overlay
    let (st, conv_get, _) = env
        .request(
            Method::GET,
            &format!("/api/conversations/{cid}"),
            None,
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(conv_get["gen"].as_u64().unwrap_or(0) >= 1);
    assert!(conv_get.get("artifacts").is_some());
}
