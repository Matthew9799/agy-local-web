//! Round 5 regression tests proving concrete backend bugs.
//! Run BEFORE fixes to confirm every bug reproduces cleanly.

mod common;

use agy_local_web::agent::sanitize_live_transcript;
use agy_local_web::auth::{
    check_login_rate_limit, clear_login_failures, reset_rate_limits_and_caches,
};
use agy_local_web::tools::resolve_workspace_path;
use axum::http::Method;
use serde_json::json;

#[test]
fn test_sanitize_live_transcript_strips_orphaned_tools_and_incomplete_before_user_steer() {
    // Case 1: incomplete multi-tool-call block followed by a queued steer user message.
    let msgs_with_steer = vec![
        json!({"role": "system", "content": "sys"}),
        json!({"role": "user", "content": "first"}),
        json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "a", "arguments": "{}"}},
                {"id": "c2", "type": "function", "function": {"name": "b", "arguments": "{}"}}
            ]
        }),
        json!({"role": "tool", "tool_call_id": "c1", "content": "ok"}),
        json!({"role": "user", "content": "queued steer message"}),
    ];
    let clean = sanitize_live_transcript(&msgs_with_steer);
    let has_c2 = clean.iter().any(|m| {
        m.get("tool_calls")
            .and_then(|v| v.as_array())
            .is_some_and(|a| a.iter().any(|tc| tc["id"] == "c2"))
    });
    assert!(
        !has_c2,
        "incomplete assistant(tool_calls) before trailing user steer must be stripped: {clean:?}"
    );

    // Case 2: orphaned trailing role=tool message with no preceding assistant(tool_calls).
    let orphaned = vec![
        json!({"role": "system", "content": "sys"}),
        json!({"role": "user", "content": "hi"}),
        json!({"role": "tool", "tool_call_id": "ghost", "content": "stray"}),
    ];
    let clean2 = sanitize_live_transcript(&orphaned);
    assert!(
        !clean2.iter().any(|m| m["role"] == "tool"),
        "orphaned trailing tool message must be stripped: {clean2:?}"
    );
}

#[tokio::test]
async fn test_totp_prompt_rate_limit_does_not_poison_global_bucket() {
    let _guard = common::ENV_LOCK.lock().await;
    reset_rate_limits_and_caches();
    let env = common::TestEnv::new();
    // Enable TOTP on the test user.
    let secret = agy_local_web::auth::generate_totp_secret();
    env.db
        .set_user_totp_enabled(&env.username, true, &secret)
        .expect("enable totp");

    // 6 password-valid, empty-TOTP step-1 requests from one user must NOT exhaust GLOBAL_RATE_LIMIT
    // for unrelated IP/user logins.
    for _ in 0..6 {
        let _ = env
            .request(
                Method::POST,
                "/api/auth/login",
                Some(json!({"username": env.username, "password": env.password})),
                false,
            )
            .await;
    }
    let unrelated = check_login_rate_limit("203.0.113.99");
    assert!(
        unrelated.is_ok(),
        "totp_prompt bucket must not poison unrelated IPs via GLOBAL_RATE_LIMIT: {unrelated:?}"
    );

    // Even better: 100 totp_prompt hits must still not trigger global lockout.
    clear_login_failures("127.0.0.1");
    let _ = env.db.set_user_totp_enabled(&env.username, false, "");
}

#[test]
fn test_cross_conversation_tool_spill_file_blocked_without_matching_cid() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();
    let db_dir = env.db.db_dir();
    let victim_dir = db_dir.join("tool_spill").join("conv_a");
    std::fs::create_dir_all(&victim_dir).unwrap();
    let victim_file = victim_dir.join("turn1_call1_abcd1234.txt");
    std::fs::write(&victim_file, "VICTIM_SECRET").unwrap();

    let ws = env.dir.path().join("ws_b");
    std::fs::create_dir_all(&ws).unwrap();

    // Another conversation (no matching cid) must NOT be able to read conv_a's spill file.
    let res = resolve_workspace_path(
        victim_file.to_str().unwrap(),
        ws.to_str().unwrap(),
        false,
        false,
        Some(db_dir),
    );
    assert!(
        res.is_err(),
        "cross-conversation tool_spill/<cid>/<file> must be blocked when cid does not match, got: {res:?}"
    );
}
