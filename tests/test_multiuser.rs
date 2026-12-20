//! Integration tests for multi-user authentication, self-registration,
//! root-only user management, conversation ownership isolation, and DB status.

mod common;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use common::TestEnv;

async fn send_json(
    app: axum::Router,
    method: Method,
    uri: &str,
    cookie: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value, Option<String>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(c) = cookie {
        builder = builder.header(header::COOKIE, c);
    }
    let req_body = match body {
        Some(v) => Body::from(serde_json::to_vec(&v).unwrap()),
        None => Body::empty(),
    };
    let mut req = builder.body(req_body).unwrap();
    req.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
    ));
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let set_cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next().map(String::from));
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json, set_cookie)
}

#[tokio::test]
async fn multiuser_registration_isolation_and_admin_lifecycle() {
    let env = TestEnv::new();
    let app = env.router.clone();

    // 1. Self-registration is disabled by default.
    let (st, cfg, _) = send_json(app.clone(), Method::GET, "/api/auth/config", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cfg["registration_enabled"], json!(false));

    let (st, _, _) = send_json(
        app.clone(),
        Method::POST,
        "/api/auth/register",
        None,
        Some(json!({"username": "alice", "password": "alice-password-1"})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 2. Root logs in and sees is_root=true.
    let (st, _, root_cookie_opt) = send_json(
        app.clone(),
        Method::POST,
        "/api/auth/login",
        None,
        Some(json!({"username": env.username, "password": env.password})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let root_cookie = root_cookie_opt.expect("root login must set session cookie");
    let (st, me, _) = send_json(
        app.clone(),
        Method::GET,
        "/api/auth/me",
        Some(&root_cookie),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me["is_root"], json!(true));
    assert_eq!(me["role"], json!("root"));

    // 3. Root can inspect DB status.
    let (st, dbs, _) = send_json(
        app.clone(),
        Method::GET,
        "/api/admin/db-status",
        Some(&root_cookie),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dbs["primary"], json!("postgres"));

    // 4. Root creates a legacy conversation before Alice registers.
    let (st, root_conv_resp, _) = send_json(
        app.clone(),
        Method::POST,
        "/api/conversations",
        Some(&root_cookie),
        Some(json!({"title": "Root Secret Chat"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let root_cid = root_conv_resp["conversation"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 5. Root enables self-registration.
    let (st, reg_toggle, _) = send_json(
        app.clone(),
        Method::PUT,
        "/api/admin/registration",
        Some(&root_cookie),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(reg_toggle["registration_enabled"], json!(true));

    // 6. Alice registers via login-page endpoint; always gets role="user".
    let (st, alice_reg, alice_cookie_opt) = send_json(
        app.clone(),
        Method::POST,
        "/api/auth/register",
        None,
        Some(json!({
            "username": "Alice",
            "display_name": "Alice Tester",
            "password": "alice-password-1",
            "role": "root"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(alice_reg["username"], json!("alice"));
    assert_eq!(alice_reg["role"], json!("user"));
    assert_eq!(alice_reg["is_root"], json!(false));
    let alice_cookie = alice_cookie_opt.expect("registration must set session cookie");

    // 7. Duplicate registration rejected with 409.
    let (st, _, _) = send_json(
        app.clone(),
        Method::POST,
        "/api/auth/register",
        None,
        Some(json!({"username": "alice", "password": "another-password-1"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);

    // 8. Alice cannot access admin, host-ops, global settings/MCP, or schedule endpoints.
    for (method, path) in [
        (Method::GET, "/api/admin/users"),
        (Method::GET, "/api/admin/db-status"),
        (Method::GET, "/api/ops/summary"),
        (Method::GET, "/api/backup/export"),
        (Method::POST, "/api/terminal/run"),
        (Method::GET, "/api/docker/containers"),
        (Method::GET, "/api/files"),
        (Method::GET, "/api/mcp/servers"),
        (Method::GET, "/api/schedules"),
    ] {
        let (st, _, _) = send_json(app.clone(), method, path, Some(&alice_cookie), None).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{path} must forbid non-root");
    }
    for (method, path, body) in [
        (
            Method::POST,
            "/api/mcp/servers",
            json!({"name": "evil", "command": "sh"}),
        ),
        (
            Method::PATCH,
            "/api/settings",
            json!({"idle_unload_minutes": 1}),
        ),
        (
            Method::POST,
            "/api/skills",
            json!({"name": "bad", "content": "evil"}),
        ),
        (
            Method::PUT,
            "/api/subagents/settings",
            json!({"max_parallel": 1}),
        ),
    ] {
        let (st, _, _) =
            send_json(app.clone(), method, path, Some(&alice_cookie), Some(body)).await;
        assert_eq!(
            st,
            StatusCode::FORBIDDEN,
            "{path} must forbid non-root mutation"
        );
    }

    // 9. Conversation isolation: Alice creates her own chat, cannot see or read root's chat.
    let (st, alice_conv_resp, _) = send_json(
        app.clone(),
        Method::POST,
        "/api/conversations",
        Some(&alice_cookie),
        Some(json!({"title": "Alice Private Chat"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let alice_cid = alice_conv_resp["conversation"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (_, alice_list, _) = send_json(
        app.clone(),
        Method::GET,
        "/api/conversations",
        Some(&alice_cookie),
        None,
    )
    .await;
    let alice_ids: Vec<&str> = alice_list["conversations"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert!(alice_ids.contains(&alice_cid.as_str()));
    assert!(!alice_ids.contains(&root_cid.as_str()));

    let (st, _, _) = send_json(
        app.clone(),
        Method::GET,
        &format!("/api/conversations/{root_cid}"),
        Some(&alice_cookie),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Root sees BOTH chats.
    let (_, root_list, _) = send_json(
        app.clone(),
        Method::GET,
        "/api/conversations",
        Some(&root_cookie),
        None,
    )
    .await;
    let root_ids: Vec<&str> = root_list["conversations"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert!(root_ids.contains(&root_cid.as_str()));
    assert!(root_ids.contains(&alice_cid.as_str()));

    // 10. Root cannot disable or delete self.
    let root_name = env.username.to_ascii_lowercase();
    let (st, _, _) = send_json(
        app.clone(),
        Method::PATCH,
        &format!("/api/admin/users/{root_name}"),
        Some(&root_cookie),
        Some(json!({"disabled": true})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _, _) = send_json(
        app.clone(),
        Method::DELETE,
        &format!("/api/admin/users/{root_name}"),
        Some(&root_cookie),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 11. Root disables Alice -> Alice's active session is immediately rejected.
    let (st, _, _) = send_json(
        app.clone(),
        Method::PATCH,
        "/api/admin/users/alice",
        Some(&root_cookie),
        Some(json!({"disabled": true})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _, _) = send_json(
        app.clone(),
        Method::GET,
        "/api/auth/me",
        Some(&alice_cookie),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 12. Root lists users (never leaking password_hash or totp_secret) and deletes Alice.
    let (st, listed, _) = send_json(
        app.clone(),
        Method::GET,
        "/api/admin/users",
        Some(&root_cookie),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let users = listed["users"].as_array().unwrap();
    assert!(users.iter().any(|u| u["username"] == "alice"));
    for u in users {
        assert!(u.get("password_hash").is_none());
        assert!(u.get("totp_secret").is_none());
    }

    let (st, _, _) = send_json(
        app.clone(),
        Method::DELETE,
        "/api/admin/users/alice",
        Some(&root_cookie),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
}
