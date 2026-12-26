//! Migrated from tests/test_auth_and_db.py, test_edge_auth_db.py, and test_unit.py.

mod common;

use std::collections::HashSet;

use agy_local_web::agent::build_resume_history;
use agy_local_web::auth::*;
use axum::http::{HeaderMap, Method, StatusCode};
use serde_json::json;

#[tokio::test]
async fn test_password_hashing_and_python_pbkdf2_compat() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    // Rust hash & verify
    let h = hash_password("s3cr3t-pass!");
    assert!(h.starts_with("pbkdf2_sha256:600000:"));
    assert!(verify_password(&env.db, &env.username, &env.password));
    assert!(!verify_password(&env.db, &env.username, "wrong"));
    assert!(!verify_password(&env.db, "other-user", &env.password));

    // Legacy $ and plaintext compat + new hash persistence
    set_new_password(&env.db, "newpass-9876").unwrap();
    assert!(verify_password(&env.db, &env.username, "newpass-9876"));
    assert!(!verify_password(&env.db, &env.username, &env.password));
}

#[tokio::test]
async fn test_plaintext_env_password_promoted_to_hash() {
    // Review fix (P1-2): a plaintext AGY_WEB_PASSWORD must be promoted to a
    // PBKDF2 hash in the DB (v5.5.9 does this at startup via
    // ensure_initial_credentials, and again defensively on login), so the
    // plaintext credential stops being the standing compare secret.
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    // TestEnv sets AGY_WEB_PASSWORD=testpass-12345; the DB currently holds a
    // hash from ensure_initial_credentials, so simulate the plaintext-env path.
    env.db.delete_setting("password_hash").unwrap();
    std::env::set_var("AGY_WEB_PASSWORD", "env-plain-pw-123");
    agy_local_web::auth::reset_rate_limits_and_caches();
    // Startup promotion: ensure_initial_credentials hashes the env password.
    agy_local_web::auth::ensure_initial_credentials(&env.db);
    assert!(verify_password(&env.db, &env.username, "env-plain-pw-123"));
    let stored = env.db.get_setting("password_hash").unwrap();
    let stored_s = stored.as_str().unwrap_or("").to_string();
    assert!(
        stored_s.starts_with("pbkdf2_sha256:600000:"),
        "plaintext env password must be promoted to a PBKDF2 hash, got: {stored_s}"
    );
    // Later logins verify against the hash, and the old plaintext no longer matches.
    assert!(verify_password(&env.db, &env.username, "env-plain-pw-123"));
    assert!(!verify_password(&env.db, &env.username, "wrong"));
    std::env::remove_var("AGY_WEB_PASSWORD");
    std::env::set_var("AGY_WEB_PASSWORD", "testpass-12345");
    agy_local_web::auth::reset_rate_limits_and_caches();
}

#[tokio::test]
async fn test_login_rate_limiting_and_client_ip() {
    let _guard = common::ENV_LOCK.lock().await;
    let _env = common::TestEnv::new();
    reset_rate_limits_and_caches();

    let mut hdrs = HeaderMap::new();
    hdrs.insert("x-forwarded-for", "203.0.113.9, 10.0.0.1".parse().unwrap());
    let prev_trusted = std::env::var("AGY_TRUSTED_PROXIES").ok();
    std::env::remove_var("AGY_TRUSTED_PROXIES");
    // v5.5.9 P2-1: loopback peers are NEVER implicitly trusted, so with no
    // trusted-proxy config the XFF header is ignored entirely and the
    // connection peer IP wins (blocks spoofed client entries).
    assert_eq!(get_client_ip(&hdrs, "127.0.0.1"), "127.0.0.1");
    std::env::set_var("AGY_TRUSTED_PROXIES", "127.0.0.1,10.0.0.1");
    let ip = get_client_ip(&hdrs, "127.0.0.1");
    // Trusted peer: rightmost untrusted XFF hop wins over the spoofable leftmost.
    assert_eq!(ip, "203.0.113.9");
    if let Some(v) = prev_trusted {
        std::env::set_var("AGY_TRUSTED_PROXIES", v);
    } else {
        std::env::remove_var("AGY_TRUSTED_PROXIES");
    }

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
    let (st, _, _) = env
        .request(Method::GET, "/api/conversations", None, false)
        .await;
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
    let (st, slist, _) = env
        .request(Method::GET, "/api/auth/sessions", None, true)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(slist["sessions"].as_array().unwrap().len() >= 2);

    let (st, _, _) = env
        .request(Method::POST, "/api/auth/sessions/revoke-others", None, true)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(verify_session_token(&env.db, Some(&tok2)).is_none());
    let _ = sid2;

    // Logout clears session
    let (st, _, _) = env
        .request(Method::POST, "/api/auth/logout", None, true)
        .await;
    assert_eq!(st, StatusCode::OK);
}

/// Regression: the UI's "Load earlier messages" sends `?before=<id>` while the
/// handler historically only accepted `before_id`. Serde ignores unknown query
/// fields, so the older-page request silently returned the LATEST page again
/// and the button looped. Both spellings must page backwards.
#[tokio::test]
async fn test_conv_get_before_alias_paging() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    env.login().await;

    let (st, created, _) = env
        .request(
            Method::POST,
            "/api/conversations",
            Some(json!({"workspace": "/tmp"})),
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let cid = created["conversation"]["id"].as_str().unwrap().to_string();
    for i in 0..12 {
        env.db
            .add_message(
                &cid,
                if i % 2 == 0 { "user" } else { "assistant" },
                &format!("alias msg {i}"),
                "",
                &json!([]),
                &json!({}),
                &json!([]),
                "done",
            )
            .unwrap();
    }

    let (st, latest, _) = env
        .request(
            Method::GET,
            &format!("/api/conversations/{cid}?limit=5"),
            None,
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(latest["messages"].as_array().unwrap().len(), 5);
    assert_eq!(latest["has_more"], json!(true));
    let cutoff = latest["oldest_id"].as_str().unwrap().to_string();

    // The exact query the UI sends (messages.js:383).
    let (st, older, _) = env
        .request(
            Method::GET,
            &format!("/api/conversations/{cid}?limit=5&before={cutoff}"),
            None,
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let older_msgs = older["messages"].as_array().unwrap();
    assert_eq!(older_msgs.len(), 5);
    assert!(
        !older_msgs
            .iter()
            .any(|m| m["id"].as_str() == Some(cutoff.as_str())),
        "before= must exclude the cutoff message"
    );
    assert!(
        older["oldest_id"].as_str().unwrap() != cutoff,
        "before= must advance oldest_id"
    );
    // The canonical spelling must behave identically.
    let (st, older2, _) = env
        .request(
            Method::GET,
            &format!("/api/conversations/{cid}?limit=5&before_id={cutoff}"),
            None,
            true,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        older2["messages"].as_array().unwrap().len(),
        older_msgs.len()
    );
}

#[tokio::test]
async fn test_db_conversations_messages_pagination_fork_and_backup() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    // Personas / templates / artifacts
    assert!(env.db.list_personas().len() >= 4);
    let p = env
        .db
        .create_persona("Security Auditor", "Check CVEs carefully")
        .unwrap();
    assert!(env.db.delete_persona(p["id"].as_str().unwrap()));
    let tpl = env
        .db
        .create_template("Refactor", "Refactor cleanly")
        .unwrap();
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
    let art = env
        .db
        .create_artifact(cid, "Plan", "# Steps", "doc")
        .unwrap();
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

    // Older-page walk (the "Load earlier messages" path): paging before the
    // oldest id of page 1 must return the PREVIOUS window, not the latest page
    // again, and must advance oldest_id / has_more monotonically.
    let page1_oldest = page1["oldest_id"].as_str().unwrap().to_string();
    let page2 = env.db.get_messages_page(cid, 10, Some(&page1_oldest));
    let page2_msgs = page2["messages"].as_array().unwrap();
    assert_eq!(page2_msgs.len(), 10);
    assert_eq!(page2["has_more"], json!(true));
    assert_ne!(
        page2["oldest_id"].as_str().unwrap(),
        page1_oldest,
        "older page must advance oldest_id"
    );
    assert!(
        !page2_msgs
            .iter()
            .any(|m| m["id"].as_str() == Some(page1_oldest.as_str())),
        "older page must not include the cutoff message"
    );
    assert!(
        page2_msgs
            .iter()
            .all(|m| m["content"].as_str().unwrap_or("").starts_with("msg ")),
        "older page returns message rows"
    );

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
    let snip = env
        .db
        .build_conversation_context_snippet(cid, 4000)
        .unwrap();
    assert!(snip["snippet"].as_str().unwrap().contains("msg 34"));
    let bak = env.dir.path().join("backup.json");
    env.db.backup_pg_to_file(&bak).unwrap();
    assert!(bak.is_file() && std::fs::metadata(&bak).unwrap().len() > 0);
}

// ---------- v5.1.5: hidden bookkeeping messages (push summaries) ----------

#[tokio::test]
async fn test_hidden_messages_ui_filtering_and_preservation_v5_1_5() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let conv = env
        .db
        .create_conversation(
            "Hidden Test",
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

    // Visible pair + a hidden bookkeeping row (the LLM-authored push summary).
    env.db
        .add_message(
            cid,
            "user",
            "do the thing",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    env.db
        .add_message(
            cid,
            "assistant",
            "all done",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    let hidden = env
        .db
        .add_message_with_flags(
            cid,
            "assistant",
            "PUSH: did the thing",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
            true,
        )
        .unwrap();
    assert_eq!(
        hidden["hidden"],
        json!(true),
        "hidden flag persisted on insert"
    );

    // Full transcript (LLM context replay) INCLUDES the hidden row...
    let all = env.db.get_messages(cid);
    assert_eq!(all.len(), 3);
    // ...but every UI-facing view excludes it.
    assert_eq!(env.db.count_messages(cid), 2);
    let page = env.db.get_messages_page(cid, 10, None);
    assert_eq!(page["total_messages"], json!(2));
    assert_eq!(page["messages"].as_array().unwrap().len(), 2);
    assert!(page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .all(|m| !m["hidden"].as_bool().unwrap_or(false)));

    // Fork preserves the hidden flag so the forked transcript keeps its
    // bookkeeping rows intact for LLM context replay.
    let forked = env.db.fork_conversation(cid, None).unwrap();
    let fid = forked["id"].as_str().unwrap();
    assert_eq!(env.db.get_messages(fid).len(), 3, "fork keeps hidden rows");
    assert_eq!(
        env.db.count_messages(fid),
        2,
        "fork UI count excludes hidden rows"
    );
    assert!(env
        .db
        .get_messages(fid)
        .iter()
        .any(|m| m["hidden"].as_bool().unwrap_or(false)));

    // Regenerate deletes the last VISIBLE pair — and, as of v5.1.6, the
    // trailing hidden bookkeeping row(s) written after that pair too, so a
    // stale push summary is never spliced into the middle of the regenerated
    // transcript on the next replay. Earlier hidden rows (before the deleted
    // pair) stay intact.
    assert!(env.db.delete_last_turn(fid).is_some());
    let after = env.db.get_messages(fid);
    assert!(
        after.is_empty(),
        "trailing hidden bookkeeping row removed with the regenerated turn, got {after:?}"
    );

    // v5.1.6: hidden rows from EARLIER turns (written before the deleted pair)
    // survive regeneration untouched — only bookkeeping rows belonging to the
    // turn being regenerated are dropped.
    env.db
        .add_message(
            fid,
            "user",
            "older turn",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    let older_hidden = env
        .db
        .add_message_with_flags(
            fid,
            "assistant",
            "older push summary",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
            true,
        )
        .unwrap();
    env.db
        .add_message(
            fid,
            "assistant",
            "older reply",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    env.db
        .add_message(
            fid,
            "user",
            "newer turn",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    env.db
        .add_message(
            fid,
            "assistant",
            "newer reply",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    env.db
        .add_message_with_flags(
            fid,
            "assistant",
            "newer push summary",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
            true,
        )
        .unwrap();
    assert!(env.db.delete_last_turn(fid).is_some());
    let after2 = env.db.get_messages(fid);
    assert_eq!(
        after2.len(),
        3,
        "earlier turn + its hidden row survive; newer pair + its hidden row deleted, got {after2:?}"
    );
    assert_eq!(after2[0]["content"].as_str().unwrap(), "older turn");
    assert_eq!(
        after2[1]["id"].as_str().unwrap(),
        older_hidden["id"].as_str().unwrap(),
        "older hidden row preserved by id"
    );
    assert_eq!(after2[2]["content"].as_str().unwrap(), "older reply");

    // add_message (no flags) still defaults to visible.
    let plain = env
        .db
        .add_message(
            fid,
            "user",
            "visible again",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    assert_eq!(plain["hidden"], json!(false));
}

// ---------- v5.1.6: in-context bookkeeping replay ----------

#[tokio::test]
async fn test_hidden_rows_replay_into_resume_history_v5_1_6() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let conv = env
        .db
        .create_conversation(
            "Replay Test",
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

    env.db
        .add_message(
            cid,
            "user",
            "fix the deploy",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    env.db
        .add_message(
            cid,
            "assistant",
            "deploy fixed and verified",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    env.db
        .add_message_with_flags(
            cid,
            "assistant",
            "Deploy pipeline repaired and verified end to end",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
            true,
        )
        .unwrap();

    // The hidden row must replay into the LLM context transcript so the next
    // request carries the conversation prefix (KV warmth) — this is the whole
    // point of the v5.1.6 in-context bookkeeping fix.
    let (hist, _count, _est) =
        build_resume_history(&env.db, cid, &HashSet::new(), usize::MAX, false);
    assert!(
        hist.contains("Deploy pipeline repaired and verified end to end"),
        "hidden bookkeeping row replays into resume history: {hist}"
    );
    assert!(hist.contains("fix the deploy") && hist.contains("deploy fixed and verified"));

    // A compaction anchor placed AFTER the hidden row keeps the hidden row out
    // of the replay (the snapshot replaces everything up to the anchor) — pins
    // the splice semantics the post-turn path relies on.
    // v5.3.3: the ROOT (first) user request is the one exception — it is pinned
    // verbatim at the head of the replay and survives the anchor splice.
    let msgs = env.db.get_messages(cid);
    let last_id = msgs.last().unwrap()["id"].as_str().unwrap().to_string();
    env.db
        .set_setting(
            &format!("compaction_anchor:{cid}"),
            &json!({"after_msg_id": last_id, "summary": "snapshot", "ts": 1.0}),
        )
        .unwrap();
    let (hist2, _, _) = build_resume_history(&env.db, cid, &HashSet::new(), usize::MAX, false);
    assert!(hist2.contains("[COMPACTED STATE SNAPSHOT]"));
    assert!(
        !hist2.contains("deploy fixed and verified"),
        "pre-anchor messages replaced by snapshot: {hist2}"
    );
    assert!(
        hist2.contains("fix the deploy"),
        "v5.3.3: root user request pinned verbatim through the anchor splice: {hist2}"
    );
}
