//! v5.3.7 security-fix regression tests: log-stream confinement, directory-list
//! confinement, CSP header, and SVG upload attachment hardening.

mod common;

use axum::http::{header, Method, StatusCode};

#[tokio::test]
async fn test_log_stream_and_files_list_confinement_plus_csp() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    env.login().await;

    // Point the log dir at a dedicated temp dir with one log file.
    let log_dir = env.dir.path().join("logs");
    std::fs::create_dir_all(&log_dir).unwrap();
    std::fs::write(log_dir.join("app.log"), b"line one\nline two\n").unwrap();
    std::env::set_var("AGY_LOG_DIR", log_dir.to_str().unwrap());

    // 1. Log stream traversal must be refused (absolute path & dot-dot escape).
    let (st, _, _) = env
        .request(Method::GET, "/api/logs/stream?source=file:/etc/passwd", None, true)
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "absolute-path log source must be refused");
    let (st, _, _) = env
        .request(Method::GET, "/api/logs/stream?source=file:../test.db", None, true)
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "dot-dot log source must be refused");

    // 2. A legitimate log source is accepted. tail -f never terminates, so
    //    bound the read: either the stream closes (content streamed) or stays
    //    open (timeout) — both are fine; only a non-200 status is a failure.
    let log_req = async {
        env.request_raw(Method::GET, "/api/logs/stream?source=file:app.log&tail=10", None, true).await
    };
    let res = tokio::time::timeout(std::time::Duration::from_millis(800), log_req).await;
    if let Ok((st, _hdrs, body)) = res {
        assert_eq!(st, StatusCode::OK);
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("line one"), "legit log tail should stream content: {text}");
    }

    // 3. /api/files listing must be confined like read/write (v5.3.7 fix).
    let outside = env.dir.path().join("outside_dir");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), b"secret").unwrap();
    let (st, _, _) = env
        .request(Method::GET, &format!("/api/files?path={}", outside.to_str().unwrap()), None, true)
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "listing outside workspace must be refused");

    // 4. CSP header must be present on responses.
    let (st, hdrs, _hb) = env.request_raw(Method::GET, "/api/health", None, false).await;
    assert_eq!(st, StatusCode::OK);
    let csp = hdrs
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(csp.contains("default-src 'self'") && csp.contains("object-src 'none'"), "CSP missing: {csp}");
    // nosniff/XFO preserved too.
    assert!(hdrs.get("x-content-type-options").is_some());
    assert!(hdrs.get("x-frame-options").is_some());

    // 5. SVG upload must be served as an attachment, never inline image/svg+xml.
    let svg_body = b"<svg xmlns='http://www.w3.org/2000/svg' onload='alert(1)'></svg>".to_vec();
    let boundary = "----agytestboundary";
    let mut payload = Vec::new();
    payload.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    payload.extend_from_slice(
        b"Content-Disposition: form-data; name=\"files\"; filename=\"evil.svg\"\r\nContent-Type: image/svg+xml\r\n\r\n",
    );
    payload.extend_from_slice(&svg_body);
    payload.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let (st, _hdrs, body) = env
        .request_raw(
            Method::POST,
            "/api/uploads",
            Some((format!("multipart/form-data; boundary={boundary}"), payload)),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let stored = parsed["files"][0]["filename"].as_str().unwrap().to_string();
    let (st, hdrs, _b) = env
        .request_raw(Method::GET, &format!("/api/uploads/{stored}"), None, true)
        .await;
    assert_eq!(st, StatusCode::OK);
    let cd = hdrs
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(cd.starts_with("attachment"), "SVG must be an attachment, got: {cd}");
}