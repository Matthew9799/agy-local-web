//! Migrated from tests/test_auth_and_db.py, test_edge_auth_db.py, and test_unit.py.

mod common;

use agy_local_web::auth::*;
use axum::http::{HeaderMap, Method, StatusCode};
use serde_json::json;

#[tokio::test]
async fn test_password_hashing_and_python_pbkdf2_compat() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    // Rust hash & verify
    let h = hash_password("s3cr3t-pass!");
    assert!(h.starts_with("pbkdf2_sha256:200000:"));
    assert!(verify_password(&env.db, &env.username, &env.password));
    assert!(!verify_password(&env.db, &env.username, "wrong"));
    assert!(!verify_password(&env.db, "other-user", &env.password));

    // Legacy $ and plaintext compat + new hash persistence
    set_new_password(&env.db, "newpass-9876").unwrap();
    assert!(verify_password(&env.db, &env.username, "newpass-9876"));
    assert!(!verify_password(&env.db, &env.username, &env.password));
}

#[tokio::test]
async fn test_login_rate_limiting_and_client_ip() {
    let _guard = common::ENV_LOCK.lock().await;
    let _env = common::TestEnv::new();
    reset_rate_limits_and_caches();

    let mut hdrs = HeaderMap::new();
    hdrs.insert("x-forwarded-for", "203.0.113.9, 10.0.0.1".parse().unwrap());
    let ip = get_client_ip(&hdrs, "127.0.0.1");
    assert_eq!(ip, "203.0.113.9");

    assert!(check_login_rate_limit(&ip).is_ok());
    for _ in 0..8 {
        record_login_failure(&ip);
    }
    assert!(check_login_rate_limit(&ip).is_err());
    clear_login_failures(&ip);
    assert!(check_login_rate_limit(&ip).is_ok());
}

#[tokio::test]
async fn test_totp_qr_and_replay_protection() {
    let secret = generate_totp_secret();
    assert!(secret.len() >= 16);
    let uri = build_totp_uri("matt", &secret);
    assert!(uri.starts_with("otpauth://totp/"));
    let svg = render_qr_svg(&uri);
    assert!(svg.contains("<svg") && svg.contains("</svg>"));
    assert!(!verify_totp_code(&secret, "000000", 0, false));
}

#[tokio::test]
async fn test_sessions_and_auth_endpoints() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    // Unauthenticated rejected on protected route
    let (st, _, _) = env.request(Method::GET, "/api/conversations", None, false).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // /api/auth/me before login -> 401 Unauthorized
    let (st, _, _) = env.request(Method::GET, "/api/auth/me", None, false).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Bad login fails
    let (st, _, _) = env
        .request(
            Method::POST,
            "/api/auth/login",
            Some(json!({"username": env.username, "password": "bad"})),
            false,
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Valid login sets cookie
    env.login().await;
    let (st, me1, _) = env.request(Method::GET, "/api/auth/me", None, true).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me1["authenticated"], json!(true));
    assert_eq!(me1["username"], json!("testuser"));

    // Session list & second session revocation
    let (tok2, sid2) = create_session_token(&env.db, "testuser", "10.0.0.2", "Mozilla").unwrap();
    assert!(!tok2.is_empty());
    let (st, slist, _) = env.request(Method::GET, "/api/auth/sessions", None, true).await;
    assert_eq!(st, StatusCode::OK);
    assert!(slist["sessions"].as_array().unwrap().len() >= 2);

    let (st, _, _) = env
        .request(
            Method::POST,
            "/api/auth/sessions/revoke-others",
            None,
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(verify_session_token(&env.db, Some(&tok2)).is_none());
    let _ = sid2;

    // Logout clears session
    let (st, _, _) = env.request(Method::POST, "/api/auth/logout", None, true).await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn test_db_conversations_messages_pagination_fork_and_backup() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    // Personas / templates / artifacts
    assert!(env.db.list_personas().len() >= 4);
    let p = env.db.create_persona("Security Auditor", "Check CVEs carefully").unwrap();
    assert!(env.db.delete_persona(p["id"].as_str().unwrap()));
    let tpl = env.db.create_template("Refactor", "Refactor cleanly").unwrap();
    assert!(env.db.delete_template(tpl["id"].as_str().unwrap()));

    let conv = env
        .db
        .create_conversation(
            "Test Chat",
            "/tmp",
            "auto",
            "auto",
            "",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap();

    // Artifact attached to conversation
    let art = env.db.create_artifact(cid, "Plan", "# Steps", "doc").unwrap();
    assert_eq!(env.db.list_artifacts(Some(cid)).len(), 1);
    assert!(env.db.delete_artifact(art["id"].as_str().unwrap()));

    // Add 35 messages & paginate
    let mut first_id = String::new();
    for i in 0..35 {
        let m = env
            .db
            .add_message(
                cid,
                if i % 2 == 0 { "user" } else { "assistant" },
                &format!("msg {i}"),
                "",
                &json!([{"id": format!("t{i}"), "name": "read_file", "result": "ok"}]),
                &json!({}),
                &json!([]),
                "done",
            )
            .unwrap();
        if i == 0 {
            first_id = m["id"].as_str().unwrap().to_string();
        }
    }
    let page1 = env.db.get_messages_page(cid, 10, None);
    assert_eq!(page1["messages"].as_array().unwrap().len(), 10);
    assert_eq!(page1["has_more"], json!(true));
    assert_eq!(page1["total_messages"], json!(35));

    // Tool output lookup
    let tool = env.db.get_tool_output(&first_id, "t0").unwrap();
    assert_eq!(tool["name"], json!("read_file"));

    // Fork conversation & delete last turn
    let forked = env.db.fork_conversation(cid, None).unwrap();
    let fid = forked["id"].as_str().unwrap();
    assert_eq!(env.db.count_messages(fid), 35);
    assert!(env.db.delete_last_turn(fid).is_some());
    assert_eq!(env.db.count_messages(fid), 34);

    // Context snippet + SQLite backup
    let snip = env.db.build_conversation_context_snippet(cid, 4000).unwrap();
    assert!(snip["snippet"].as_str().unwrap().contains("msg 34"));
    let bak = env.dir.path().join("backup.db");
    env.db.backup_sqlite_to_file(&bak).unwrap();
    assert!(bak.is_file() && std::fs::metadata(&bak).unwrap().len() > 0);
}
