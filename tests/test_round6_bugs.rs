//! Round 6 final convergence regression tests.
//! Run BEFORE fixes to verify every remaining concrete bug reproduces cleanly.

mod common;

use agy_local_web::agent::sanitize_live_transcript;
use agy_local_web::config::load_config;
use agy_local_web::tools::{
    execute_sync_fs_tool_with_turn_scope_and_cid, spill_subdir_name, ShellPool,
};
use serde_json::json;

#[test]
fn test_own_conversation_tool_spill_read_and_search_succeed_while_other_conv_blocked() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();
    let db_dir = env.db.db_dir();
    let own_dir = db_dir
        .join("tool_spill")
        .join(spill_subdir_name("conv_own"));
    let other_dir = db_dir
        .join("tool_spill")
        .join(spill_subdir_name("conv_other"));
    std::fs::create_dir_all(&own_dir).unwrap();
    std::fs::create_dir_all(&other_dir).unwrap();
    let own_file = own_dir.join("t1_c1_aaaa1111.txt");
    let other_file = other_dir.join("t2_c2_bbbb2222.txt");
    std::fs::write(&own_file, "OWN_SPILL_CONTENT_42").unwrap();
    std::fs::write(&other_file, "OTHER_SECRET_99").unwrap();
    let ws = env.dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let pool = ShellPool::new();

    // Own conversation CAN read and search its own spill file.
    let (read_own, _) = execute_sync_fs_tool_with_turn_scope_and_cid(
        "read_file",
        &json!({"Path": own_file.to_str().unwrap()}),
        ws.to_str().unwrap(),
        false,
        false,
        &pool,
        None,
        Some(db_dir),
        None,
        Some("conv_own"),
    );
    assert!(
        read_own.contains("OWN_SPILL_CONTENT_42"),
        "conversation must be able to read its own spill file, got: {read_own}"
    );

    let (search_own, _) = execute_sync_fs_tool_with_turn_scope_and_cid(
        "search_directory",
        &json!({"SearchPath": own_file.to_str().unwrap(), "Query": "OWN_SPILL_CONTENT_42"}),
        ws.to_str().unwrap(),
        false,
        false,
        &pool,
        None,
        Some(db_dir),
        None,
        Some("conv_own"),
    );
    assert!(
        search_own.contains("OWN_SPILL_CONTENT_42"),
        "conversation must be able to search its own spill file, got: {search_own}"
    );

    // Other conversation CANNOT read it.
    let (read_other, _) = execute_sync_fs_tool_with_turn_scope_and_cid(
        "read_file",
        &json!({"Path": other_file.to_str().unwrap()}),
        ws.to_str().unwrap(),
        false,
        false,
        &pool,
        None,
        Some(db_dir),
        None,
        Some("conv_own"),
    );
    assert!(
        read_other.contains("forbidden") || read_other.contains("outside"),
        "cross-conversation spill file must remain blocked, got: {read_other}"
    );
}

#[test]
fn test_sanitize_live_transcript_preserves_plain_assistant_before_orphaned_tool() {
    let msgs = vec![
        json!({"role": "system", "content": "sys"}),
        json!({"role": "user", "content": "hi"}),
        json!({"role": "assistant", "content": "DONE_KEEP_ME"}),
        json!({"role": "tool", "tool_call_id": "stray", "content": "orphan"}),
    ];
    let clean = sanitize_live_transcript(&msgs);
    assert!(
        clean.iter().any(|m| m["content"] == "DONE_KEEP_ME"),
        "valid plain assistant reply before orphaned tool must be preserved: {clean:?}"
    );
    assert!(
        !clean.iter().any(|m| m["role"] == "tool"),
        "orphaned tool message must be stripped: {clean:?}"
    );
}

#[test]
fn test_apply_db_layer_rejects_malformed_ipv6_strata_host() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();
    env.db
        .set_setting(
            "connection",
            &json!({
                "type": "strata",
                "strata_host": "127.0.0.1:8080",
                "strata_port": 1234
            }),
        )
        .expect("set connection");
    let cfg = load_config(&env.db);
    let url = cfg["proxy"]["direct_url"].as_str().unwrap_or("");
    assert!(
        !url.contains("[127.0.0.1:8080]"),
        "non-IPv6 colon string must not be bracketed as IPv6: {url}"
    );
}
