//! Migrated from test_agent_manager.py, test_edge_agent_manager.py, test_regression.py,
//! test_conversation_summaries.py, test_subagents.py, and test_v42_features.py.

mod common;

use std::collections::HashSet;

use agy_local_web::agent::*;
use agy_local_web::skills::*;
use agy_local_web::tools::*;
use serde_json::json;

#[test]
fn test_build_bookkeeping_messages_reuses_turn_prefix_v5_3_9() {
    // v5.3.9: the push-summary helper must replay the MAIN TURN'S OWN final
    // message array verbatim (byte-identical KV prefix) plus the final reply
    // and the bookkeeping ask — never a foreign DB-rebuilt transcript.
    let turn_messages = vec![
        json!({"role": "system", "content": "SYS PROMPT"}),
        json!({"role": "user", "content": "<initial_user_request>do the thing</initial_user_request>"}),
        json!({"role": "user", "content": "current prompt"}),
    ];
    let msgs = build_bookkeeping_messages(&turn_messages, "All done and verified.");
    assert_eq!(msgs.len(), 5, "turn prefix + final reply + ask");
    assert_eq!(
        msgs[0], turn_messages[0],
        "system prompt identical to turn's"
    );
    assert_eq!(msgs[1], turn_messages[1], "pinned root identical to turn's");
    assert_eq!(msgs[2], turn_messages[2], "prompt identical to turn's");
    assert_eq!(msgs[3]["role"], json!("assistant"));
    assert_eq!(msgs[3]["content"], json!("All done and verified."));
    assert!(msgs[4]["content"]
        .as_str()
        .unwrap()
        .starts_with("[BOOKKEEPING]"));
    // The turn's prefix is untouched (verbatim replay).
    assert_eq!(turn_messages.len(), 3);

    // Empty transcript -> empty helper transcript (caller falls back).
    assert!(build_bookkeeping_messages(&[], "x").is_empty());

    // When the final reply is already the last assistant message, it is NOT
    // duplicated.
    let with_reply = vec![
        json!({"role": "system", "content": "SYS"}),
        json!({"role": "assistant", "content": "the reply"}),
    ];
    let msgs2 = build_bookkeeping_messages(&with_reply, "the reply");
    assert_eq!(msgs2.len(), 3);
    assert_eq!(msgs2[1]["content"], json!("the reply"));
    assert!(msgs2[2]["content"]
        .as_str()
        .unwrap()
        .starts_with("[BOOKKEEPING]"));
}

#[test]
fn test_warm_continuation_preserves_exact_kv_prefix_v5_4_0() {
    // v5.4.0: Turn 1 -> Push bookkeeping -> Turn 2 -> Turn 3 must keep the
    // exact byte-identical OpenAI message prefix (including tool calls, tool
    // results, and push bookkeeping pair) instead of rebuilding a mutating
    // `<prior_conversation_history>` wrapper on every turn.
    let turn1_end = vec![
        json!({"role": "system", "content": "SYS PROMPT v1"}),
        json!({"role": "user", "content": "Fix foo.rs"}),
        json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"foo.rs\"}"}}]
        }),
        json!({"role": "tool", "tool_call_id": "c1", "content": "fn main() {}"}),
        json!({"role": "assistant", "content": "Fixed foo.rs."}),
    ];

    // Push bookkeeping appends [user(BOOKKEEPING), assistant(summary)]
    let mut after_push = build_bookkeeping_messages(&turn1_end, "Fixed foo.rs.");
    assert_eq!(
        &after_push[..turn1_end.len()],
        &turn1_end[..],
        "push prefix identical to turn 1"
    );
    after_push.push(json!({"role": "assistant", "content": "Fixed foo.rs successfully."}));

    // Turn 2 continues directly from `after_push`
    let turn2 = prepare_continuation_messages(&after_push, "SYS PROMPT v1", "Now add tests")
        .expect("valid warm continuation");
    assert_eq!(turn2.len(), after_push.len() + 1);
    assert_eq!(
        &turn2[..after_push.len()],
        &after_push[..],
        "Turn 2 prefix 100% byte-identical"
    );
    assert_eq!(
        turn2.last().unwrap(),
        &json!({"role": "user", "content": "Now add tests"})
    );

    // A drifted system prompt must NOT rewrite message[0]: that would invalidate the KV prefix.
    let turn2_new_sys =
        prepare_continuation_messages(&after_push, "SYS PROMPT v2", "Now add tests")
            .expect("valid continuation with drifted system prompt");
    assert_eq!(turn2_new_sys[0]["content"], json!("SYS PROMPT v1"));
    assert_eq!(&turn2_new_sys[..after_push.len()], &after_push[..]);

    // Defensive guard: trailing dangling assistant tool_calls (e.g. crash mid-tool) are stripped
    let dangling = vec![
        json!({"role": "system", "content": "SYS"}),
        json!({"role": "user", "content": "hi"}),
        json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{"id": "c9", "type": "function", "function": {"name": "run_command", "arguments": "{}"}}]
        }),
    ];
    let sanitized =
        prepare_continuation_messages(&dangling, "SYS", "retry").expect("sanitized continuation");
    assert_eq!(sanitized.len(), 3);
    assert_eq!(sanitized[1]["content"], json!("hi"));
    assert_eq!(sanitized[2]["content"], json!("retry"));

    // Invalid / empty transcripts return None so caller falls back to cold DB rebuild
    assert!(prepare_continuation_messages(&[], "SYS", "hi").is_none());
    assert!(prepare_continuation_messages(
        &[json!({"role": "user", "content": "hi"})],
        "SYS",
        "next"
    )
    .is_none());
}

#[test]
fn test_bookkeeping_request_body_matches_turn_kv_prefix_v5_4_0() {
    // v5.4.0: push bookkeeping must send the exact same `tools` + `tool_choice`
    // as `stream_openai_step` and must NOT override `reasoning_effort` or
    // `chat_template_kwargs`, which mutate the Jinja system prompt and evict KV.
    let msgs = vec![
        json!({"role": "system", "content": "SYS"}),
        json!({"role": "user", "content": "hello"}),
    ];
    let tools = vec![json!({
        "type": "function",
        "function": {"name": "read_file", "description": "Read", "parameters": {"type": "object"}}
    })];

    let body = build_bookkeeping_request_body("qwen-32b", &msgs, &tools, 128);
    assert_eq!(body["model"], json!("qwen-32b"));
    assert_eq!(body["messages"], json!(msgs));
    assert_eq!(
        body["tools"],
        json!(tools),
        "tools must be present for KV prefix identity"
    );
    assert_eq!(body["tool_choice"], json!("auto"));
    assert_eq!(body["stream"], json!(false));
    assert!(body["max_tokens"].as_i64().unwrap() >= 1024);
    assert!(
        body.get("reasoning_effort").is_none(),
        "must not override reasoning_effort"
    );
    assert!(
        body.get("chat_template_kwargs").is_none(),
        "must not override chat_template_kwargs"
    );

    // Empty tools -> `tools` omitted (matches stream_openai_step)
    let body_no_tools = build_bookkeeping_request_body("qwen-32b", &msgs, &[], 128);
    assert!(body_no_tools.get("tools").is_none());
    assert!(body_no_tools.get("tool_choice").is_none());
}

#[test]
fn test_live_transcript_persistence_and_invalidation_v5_4_0() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();

    let conv = env
        .db
        .create_conversation(
            "Warm KV",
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

    let transcript = vec![
        json!({"role": "system", "content": "SYS"}),
        json!({"role": "user", "content": "turn 1"}),
        json!({"role": "assistant", "content": "reply 1"}),
    ];
    env.manager.save_live_transcript(cid, &transcript);
    assert_eq!(
        env.manager.load_live_transcript(cid).as_deref(),
        Some(transcript.as_slice())
    );

    // Simulate web container restart: fresh AgentManager backed by the same DB
    // still loads the persisted `live_transcript:{cid}` so the desktop LLM's
    // warm KV cache stays a 100% hit.
    let restarted = AgentManager::new(env.db.clone());
    assert_eq!(
        restarted.load_live_transcript(cid).as_deref(),
        Some(transcript.as_slice()),
        "live transcript must survive container restart via SQLite"
    );

    // Regenerate (`delete_last_turn`) invalidates persisted transcript in DB
    env.db
        .add_message(
            cid,
            "user",
            "turn 1",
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
            "reply 1",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    let _ = env.db.delete_last_turn(cid);
    assert!(
        env.db
            .get_setting(&format!("live_transcript:{cid}"))
            .is_none(),
        "delete_last_turn must clear persisted live_transcript"
    );

    // Explicit invalidation clears both memory and DB
    env.manager.save_live_transcript(cid, &transcript);
    env.manager.invalidate_live_transcript(cid);
    assert!(env.manager.load_live_transcript(cid).is_none());
    assert!(env
        .db
        .get_setting(&format!("live_transcript:{cid}"))
        .is_none());

    // Delete conversation clears persisted transcript in DB
    env.manager.save_live_transcript(cid, &transcript);
    assert!(env.db.delete_conversation(cid));
    assert!(env
        .db
        .get_setting(&format!("live_transcript:{cid}"))
        .is_none());
}

#[test]
fn test_is_pinned_root_message_and_anchor_cap_keeps_newest_v5_4_0() {
    // Both wrapped and raw Turn-1 user prompts are recognized as pinned roots
    assert!(is_pinned_root_message(
        &json!({"role": "user", "content": "<initial_user_request>\nBuild app\n</initial_user_request>"})
    ));
    assert!(is_pinned_root_message(
        &json!({"role": "user", "content": "Build app"})
    ));
    // Framework wrappers and non-user roles are rejected
    assert!(!is_pinned_root_message(
        &json!({"role": "assistant", "content": "Build app"})
    ));
    assert!(!is_pinned_root_message(
        &json!({"role": "user", "content": "<prior_conversation_history>\n...</prior_conversation_history>"})
    ));
    assert!(!is_pinned_root_message(
        &json!({"role": "user", "content": "[MID-TURN COMPACTED CONTEXT SNAPSHOT]\n..."})
    ));
    assert!(!is_pinned_root_message(
        &json!({"role": "user", "content": "[BOOKKEEPING] Internal..."})
    ));

    // Regression for `.iter().rev().skip(1)` bug: with a compaction anchor and
    // a tight cap that fits only 1 post-anchor message, the NEWEST message must
    // survive (not be skipped!).
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();
    let conv = env
        .db
        .create_conversation(
            "Anchor Tail",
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
            "root ask",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    let anc = env
        .db
        .add_message(
            cid,
            "assistant",
            "old",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    env.db
        .set_setting(
            &format!("compaction_anchor:{cid}"),
            &json!({"after_msg_id": anc["id"], "summary": "SNAP-1"}),
        )
        .unwrap();
    // 2 post-anchor messages, ~900 chars each; cap fits root + anchor + 1 message
    env.db
        .add_message(
            cid,
            "user",
            &format!("older-post {}", "a".repeat(900)),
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
            &format!("newest-post {}", "b".repeat(900)),
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();

    let (capped, _, _) =
        build_resume_history_capped(&env.db, cid, &HashSet::new(), usize::MAX, false, 500);
    assert!(capped.contains("SNAP-1"), "anchor survives: {capped}");
    assert!(
        capped.contains("newest-post"),
        "newest post-anchor message must survive: {capped}"
    );
    assert!(
        !capped.contains("older-post"),
        "older post-anchor message trimmed first: {capped}"
    );
}

#[test]
fn test_leaked_markup_helpers_v5_0_8() {
    // floor_char_boundary clamps non-boundary indices instead of panicking
    assert_eq!(floor_char_boundary("héllo", 2), 1); // 'é' spans bytes 1..3
    assert_eq!(floor_char_boundary("abc", 99), 3);
    assert_eq!(floor_char_boundary("abc", 1), 1);

    // contains_leaked_tool_markup catches complete + partial fragments
    assert!(contains_leaked_tool_markup(&format!(
        "text ${}",
        "<tool".to_string() + "_call> ..."
    )));
    assert!(contains_leaked_tool_markup(
        &("partial fragment ".to_string() + "<fun" + "ction=")
    ));
    assert!(!contains_leaked_tool_markup("Normal reply with no markup."));

    // strip_complete_leaked_calls_from_turn removes well-formed blocks only
    let open = "<".to_string() + "tool_call>";
    let close = "</".to_string() + "tool_call>";
    let mut turn = LiveTurn::new("c1", 1, "p", false);
    turn.content = format!(
        "Before block.\n{open}\n<function=view_file>\n<parameter=path>x.rs</parameter>\n</function>\n{close}\nAfter."
    );
    strip_complete_leaked_calls_from_turn(&mut turn);
    assert!(!turn.content.contains("view_file"));
    assert!(turn.content.contains("Before block.") && turn.content.contains("After."));

    // Incomplete (unclosed) fragment is NOT removed by the complete-block stripper
    let mut turn2 = LiveTurn::new("c2", 1, "p", false);
    turn2.content = format!("Working... {open}\n<function=run_command>");
    let before = turn2.content.clone();
    strip_complete_leaked_calls_from_turn(&mut turn2);
    assert_eq!(
        turn2.content, before,
        "unclosed fragment must survive for the nudge path"
    );

    // strip_leaked_tool_call_from_turn truncates at the LAST marker, char-boundary safe
    let mut turn3 = LiveTurn::new("c3", 1, "p", false);
    turn3.content = format!("café done {open}\n<function=edit_file>trunc");
    strip_leaked_tool_call_from_turn(&mut turn3);
    assert!(
        turn3.content.ends_with("café done"),
        "got: {}",
        turn3.content
    );
}

#[test]
fn test_strip_thinking_blocks_v5_3_5() {
    // Single complete block removed, surrounding text preserved.
    assert_eq!(strip_thinking_blocks("a<think>hidden</think>b"), "ab");
    // Case-insensitive match.
    assert_eq!(strip_thinking_blocks("a<THINK>hidden</THINK>b"), "ab");
    // Multiple blocks.
    assert_eq!(
        strip_thinking_blocks("a<think>1</think>b<think>2</think>c"),
        "abc"
    );
    // Unclosed block drops the tail.
    assert_eq!(strip_thinking_blocks("keep<think>forever"), "keep");
    // No markers: unchanged (trimmed).
    assert_eq!(strip_thinking_blocks("  plain text  "), "plain text");
    // Multi-byte UTF-8 around blocks keeps boundaries valid.
    assert_eq!(strip_thinking_blocks("café<think>x</think>été"), "caféété");
}

#[test]
fn test_skills_extract_diffs_steps_and_compaction_history() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();

    // Shared skills CRUD & prompt block
    let sk = save_skill(
        &env.db,
        "Code Reviewer",
        "Audit diffs cleanly",
        "Always inspect edge cases.",
        true,
    )
    .unwrap();
    assert_eq!(sk.name, "code-reviewer");
    assert_eq!(list_skills(&env.db).len(), 1);
    let block = build_skills_prompt_block(&env.db, 8000);
    assert!(block.contains("<shared_skills>") && block.contains("code-reviewer"));
    assert!(set_skill_enabled(&env.db, &sk.name, false).is_some());
    assert!(build_skills_prompt_block(&env.db, 8000).is_empty());
    assert!(delete_skill(&env.db, &sk.name));

    // Diff & approval helpers
    let p = env.dir.path().join("workspace").join("demo.rs");
    std::fs::write(&p, "fn main() {\n    println!(\"v2\");\n}\n").unwrap();
    let diff = build_file_diff_entry(
        &p,
        env.dir.path().join("workspace").to_str().unwrap(),
        Some("fn main() {\n    println!(\"v1\");\n}\n"),
        Some("fn main() {\n    println!(\"v2\");\n}\n"),
    )
    .unwrap();
    assert_eq!(diff["added"], json!(1));
    assert_eq!(diff["removed"], json!(1));

    let ap_diff = compute_approval_diff(
        "edit_file",
        &json!({"path": "demo.rs", "Target": "v2", "Replacement": "v3"}),
        env.dir.path().join("workspace").to_str().unwrap(),
    );
    assert!(ap_diff.contains("-    println!(\"v2\")") && ap_diff.contains("+    println!(\"v3\")"));

    // Leaked <tool_call> detection
    assert_eq!(
        detect_leaked_tool_call("I'll check\n<tool_call>\n<function=read_file>"),
        Some("read_file".to_string())
    );
    assert_eq!(detect_leaked_tool_call("Normal reply."), None);

    // Step checklist normalization (only 1 in_progress)
    let norm = normalize_steps(
        &json!([
            {"title": "Read code", "status": "completed"},
            {"title": "Edit bug", "status": "running"},
            {"title": "Run tests", "status": "in_progress"}
        ]),
        1,
    );
    assert_eq!(norm[0]["status"], json!("done"));
    assert_eq!(norm[1]["status"], json!("in_progress"));
    assert_eq!(norm[2]["status"], json!("pending"));
    let fin = finalize_steps(&norm, "done");
    assert_eq!(fin[1]["status"], json!("done"));

    // v5.1.0: replay is budget-free (usize::MAX). With a compaction anchor the
    // anchor replaces everything up to and including the anchored message; messages
    // after the anchor are kept verbatim. A fresh (unanchored) conversation replays
    // the entire transcript with zero omission.
    // v5.3.3: the ROOT (first) user request is pinned verbatim and survives both
    // the cap and the anchor splice (agy CLI INITIAL_USER_REQUEST parity).
    let conv = env
        .db
        .create_conversation(
            "Compact",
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
    let _m1 = env
        .db
        .add_message(
            cid,
            "user",
            "first prompt",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    let m2 = env
        .db
        .add_message(
            cid,
            "assistant",
            "first reply",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    let _m3 = env
        .db
        .add_message(
            cid,
            "user",
            "after compact",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();

    // Fresh, no anchor: everything is replayed, nothing omitted.
    let (fresh, fresh_count, _) =
        build_resume_history(&env.db, cid, &HashSet::new(), usize::MAX, false);
    assert!(fresh.contains("first prompt"));
    assert!(fresh.contains("first reply"));
    assert!(fresh.contains("after compact"));
    assert_eq!(fresh_count, 3);
    assert!(!fresh.contains("omitted"));

    env.db
        .set_setting(
            &format!("compaction_anchor:{cid}"),
            &json!({"after_msg_id": m2["id"], "summary": "STATE=v1"}),
        )
        .unwrap();
    let (hist, count, _) = build_resume_history(&env.db, cid, &HashSet::new(), usize::MAX, true);
    assert!(hist.contains("STATE=v1"));
    // v5.3.3: the root request survives the anchor splice verbatim (pinned at
    // the head); only the middle assistant reply is replaced by the snapshot.
    assert!(
        hist.contains("first prompt"),
        "root request must survive anchor splice: {hist}"
    );
    assert!(!hist.contains("first reply"));
    assert!(hist.contains("after compact"));
    // root (pinned) + snapshot + post-anchor message
    assert_eq!(count, 3);
}

#[test]
fn test_cold_resume_cap_limits_history_to_75_percent_of_compaction_limit() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();

    // A large conversation that has been compacted several times: anchor after the
    // 4th message, then ~40 more messages (the "cold resume" tail) that would
    // otherwise blow the context window when the chat is picked up again.
    let conv = env
        .db
        .create_conversation(
            "Cold Resume",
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
    let mut last = env
        .db
        .add_message(
            cid,
            "user",
            "first",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    for i in 0..3 {
        last = env
            .db
            .add_message(
                cid,
                "assistant",
                &format!("reply {i}"),
                "",
                &json!([]),
                &json!({}),
                &json!([]),
                "done",
            )
            .unwrap();
    }
    env.db
        .set_setting(
            &format!("compaction_anchor:{cid}"),
            &json!({"after_msg_id": last["id"], "summary": "STATE=v9-compacted"}),
        )
        .unwrap();
    // 40 post-anchor messages, each ~500 chars (~150 tokens at 3.3 chars/tok).
    for i in 0..40 {
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        env.db
            .add_message(
                cid,
                role,
                &format!("msg {i} {}", "x".repeat(500)),
                "",
                &json!([]),
                &json!({}),
                &json!([]),
                "done",
            )
            .unwrap();
    }

    // Small limit so the test data (41 msgs x ~500 chars ~ 6.2k tokens) actually
    // exceeds the cap and trimming is observable; production uses the UI-set value.
    let compaction_limit = 6_000usize;
    let cold_start_cap = (compaction_limit / 4) * 3; // 75% -> 4_500 tokens

    // Uncapped replay (legacy behavior): everything comes back.
    // v5.3.3: the root ("first") user request is pinned at the head even under
    // the anchor splice, so the uncapped replay is snapshot + root + 40 = 42.
    let (uncapped, uncapped_count, _) =
        build_resume_history_capped(&env.db, cid, &HashSet::new(), usize::MAX, false, 0);
    assert_eq!(
        uncapped_count, 42,
        "anchor snapshot + pinned root + 40 post-anchor messages"
    );
    assert!(uncapped.contains("STATE=v9-compacted"));
    assert!(uncapped.contains("msg 39"));
    assert!(uncapped.contains("msg 0"));

    // Capped cold-start replay: only the newest messages that fit 75% of the
    // compaction limit are sent; the snapshot and the newest messages survive.
    let (capped, capped_count, capped_toks) = build_resume_history_capped(
        &env.db,
        cid,
        &HashSet::new(),
        usize::MAX,
        false,
        cold_start_cap,
    );
    assert!(
        capped.contains("STATE=v9-compacted"),
        "snapshot must always survive the cap"
    );
    assert!(
        capped.contains("msg 39"),
        "newest messages must survive the cap"
    );
    assert!(
        capped_count < uncapped_count,
        "cap must trim older messages: {capped_count} vs {uncapped_count}"
    );
    assert!(
        capped_toks <= cold_start_cap,
        "capped transcript must fit the cold-start cap: {capped_toks} > {cold_start_cap}"
    );
    assert!(
        capped.contains("older message(s) omitted"),
        "omission note expected: {capped}"
    );
}

#[test]
fn test_cold_resume_cap_preserves_recent_window_when_anchor_missing() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();

    // Unanchored conversation: the cap still trims from the OLDEST end and keeps
    // the most recent window intact.
    let conv = env
        .db
        .create_conversation(
            "Cold Resume No Anchor",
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
    for i in 0..40 {
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        env.db
            .add_message(
                cid,
                role,
                &format!("msg {i} {}", "y".repeat(500)),
                "",
                &json!([]),
                &json!({}),
                &json!([]),
                "done",
            )
            .unwrap();
    }

    let cold_start_cap = 2_000usize; // tiny cap: only the newest few messages fit
    let (capped, capped_count, capped_toks) = build_resume_history_capped(
        &env.db,
        cid,
        &HashSet::new(),
        usize::MAX,
        false,
        cold_start_cap,
    );
    assert!(capped.contains("msg 39"), "newest message must survive");
    assert!(
        capped_count < 40,
        "older messages must be trimmed: {capped_count}"
    );
    assert!(
        capped_toks <= cold_start_cap + 600,
        "cap leaves formatter slack only: {capped_toks}"
    );
    // v5.3.3: msg 0 is the conversation ROOT (first user request) — it is pinned
    // verbatim and must survive the cap (agy CLI INITIAL_USER_REQUEST parity).
    // The middle (msg 1..29) is dropped; the newest contiguous tail survives.
    assert!(
        capped.contains("msg 0"),
        "root request must be pinned through the cap: {capped}"
    );
    assert!(
        capped.contains("msg 30 "),
        "contiguous tail above the dropped middle survives: {capped}"
    );
    assert!(
        !capped.contains("msg 15 "),
        "middle messages are dropped by the cap: {capped}"
    );
    assert!(
        !capped.contains("msg 1 \n"),
        "oldest middle message dropped: {capped}"
    );
}

#[test]
fn test_cold_resume_cap_user_preference_pass_keeps_older_user_messages() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();

    // Layout: assistant intro, six SMALL user messages, one HUGE assistant
    // message, six more small user messages. The contiguous tail walk stops at
    // the huge message; the v5.3.3 user-preference pass must then reach back
    // and keep the older small USER messages that still fit (agy CLI
    // USER_MESSAGES parity), while the huge assistant message stays dropped.
    let conv = env
        .db
        .create_conversation(
            "Pref Pass",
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
            "assistant",
            "intro a0",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    for i in 0..6 {
        env.db
            .add_message(
                cid,
                "user",
                &format!("user msg {i}"),
                "",
                &json!([]),
                &json!({}),
                &json!([]),
                "done",
            )
            .unwrap();
    }
    env.db
        .add_message(
            cid,
            "assistant",
            &format!("huge {}", "z".repeat(3000)),
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    for i in 6..12 {
        env.db
            .add_message(
                cid,
                "user",
                &format!("user msg {i}"),
                "",
                &json!([]),
                &json!({}),
                &json!([]),
                "done",
            )
            .unwrap();
    }

    // Tiny cap: the tail keeps only the newest small user messages; the huge
    // assistant message blocks the contiguous walk.
    let (capped, _count, _toks) =
        build_resume_history_capped(&env.db, cid, &HashSet::new(), usize::MAX, false, 1_000);
    assert!(
        capped.contains("user msg 0"),
        "root user request pinned: {capped}"
    );
    assert!(capped.contains("user msg 11"), "newest tail kept: {capped}");
    assert!(
        capped.contains("user msg 1"),
        "preference pass keeps older user msg 1: {capped}"
    );
    assert!(
        capped.contains("user msg 5"),
        "preference pass keeps older user msg 5: {capped}"
    );
    assert!(
        !capped.contains("zzzz"),
        "huge assistant message must stay dropped: {capped}"
    );
    assert!(
        !capped.contains("intro a0"),
        "assistant intro dropped: {capped}"
    );
}

#[test]
fn test_compaction_digest_preserves_user_messages_verbatim() {
    // v5.3.3: the compaction digest keeps USER messages verbatim (agy CLI
    // USER_MESSAGES parity), condenses assistant text, and reduces tool
    // outputs to one-line action-log markers.
    let middle = vec![
        json!({"role": "user", "content": "Please refactor the auth module to use argon2 and keep the session TTL at 3600 seconds"}),
        json!({"role": "assistant", "content": "I will refactor auth.rs now. The argon2 dependency needs adding to Cargo.toml with the rand feature."}),
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "edit_file", "arguments": "{}"}}]}),
        json!({"role": "tool", "tool_call_id": "c1", "content": "x".repeat(5000)}),
        json!({"role": "user", "content": "[LOOP-RECOVERY NOTICE] framework injected"}),
    ];
    let digest = build_compaction_digest(&middle);
    // User's own words survive verbatim.
    assert!(digest.contains("Please refactor the auth module to use argon2 and keep the session TTL at 3600 seconds"), "user message must be verbatim: {digest}");
    assert!(
        digest.contains("<user_message>"),
        "user message wrapped in user_message tag: {digest}"
    );
    // Framework-injected context is condensed to an action-log line (the raw
    // content must not appear as a verbatim <user_message> block).
    assert!(
        !digest.contains("<user_message>\n[LOOP-RECOVERY NOTICE]"),
        "framework context not verbatim: {digest}"
    );
    assert!(
        digest.contains("user: [LOOP-RECOVERY NOTICE]"),
        "framework context condensed to action log: {digest}"
    );
    // Assistant text condensed but present.
    assert!(
        digest.contains("argon2 dependency needs adding"),
        "assistant state kept: {digest}"
    );
    // Tool output bulk omitted — only a size marker remains.
    assert!(
        !digest.contains("xxxxx"),
        "tool output bulk must be omitted: {digest}"
    );
    assert!(
        digest.contains("tool_result("),
        "tool result marker kept: {digest}"
    );
    assert!(
        digest.contains("call edit_file"),
        "tool call logged: {digest}"
    );
    assert!(
        digest.contains("<action_log>"),
        "action log present: {digest}"
    );
}

#[test]
fn test_rebuild_compacted_messages_preserves_root_and_system() {
    // v5.3.3: rebuild always keeps [system, pinned root, snapshot, ack, tail];
    // the pinned root survives byte-for-byte.
    let sys = json!({"role": "system", "content": "SYS"});
    let root = json!({"role": "user", "content": "<initial_user_request>\nROOT TASK\n</initial_user_request>"});
    let tail = vec![json!({"role": "user", "content": "continue"})];
    let mut messages = vec![
        sys.clone(),
        root.clone(),
        json!({"role": "user", "content": "middle"}),
        json!({"role": "assistant", "content": "more middle"}),
        tail[0].clone(),
    ];
    rebuild_compacted_messages(&mut messages, &sys, Some(&root), "SUMMARY TEXT", &tail);
    assert_eq!(messages.len(), 5);
    assert_eq!(
        messages[0]["content"],
        json!("SYS"),
        "system prompt preserved"
    );
    assert_eq!(messages[1], root, "pinned root preserved verbatim");
    assert!(messages[2]["content"]
        .as_str()
        .unwrap()
        .contains("SUMMARY TEXT"));
    assert!(messages[2]["content"]
        .as_str()
        .unwrap()
        .starts_with("[MID-TURN COMPACTED CONTEXT SNAPSHOT]"));
    assert_eq!(messages[3]["role"], json!("assistant"));
    assert_eq!(messages[4], tail[0], "tail preserved");

    // No-root variant: [system, snapshot, ack, tail]
    let mut messages2 = vec![
        sys.clone(),
        json!({"role": "user", "content": "x"}),
        json!({"role": "user", "content": "y"}),
        tail[0].clone(),
    ];
    rebuild_compacted_messages(&mut messages2, &sys, None, "S2", &tail);
    assert_eq!(messages2.len(), 4);
    assert_eq!(messages2[0]["content"], json!("SYS"));
    assert!(messages2[1]["content"].as_str().unwrap().contains("S2"));
    assert_eq!(messages2[3], tail[0]);

    // Orphaned tool results at the tail head are re-attached under a synthetic
    // assistant message (v5.0.8 guard) instead of being dropped.
    let orphan_tail = vec![
        json!({"role": "tool", "tool_call_id": "t1", "content": "result"}),
        json!({"role": "user", "content": "next"}),
    ];
    let mut messages3 = vec![sys.clone(), json!({"role": "user", "content": "z"})];
    rebuild_compacted_messages(&mut messages3, &sys, None, "S3", &orphan_tail);
    // [sys, snapshot, ack, synthetic-assistant, tool, user]
    assert_eq!(messages3.len(), 6);
    assert_eq!(messages3[3]["role"], json!("assistant"));
    assert!(messages3[3]["tool_calls"].is_array());
    assert_eq!(messages3[4]["role"], json!("tool"));
    assert_eq!(messages3[5]["role"], json!("user"));
}

#[test]
fn test_compaction_preserves_later_user_messages_across_multiple_compactions_v5_4_3() {
    let sys = json!({"role": "system", "content": "INITIAL SYSTEM PROMPT"});
    let root = json!({"role": "user", "content": "<initial_user_request>\nBuild auth service\n</initial_user_request>"});

    // Compaction #1 middle contains a real later user message, tool calls/results
    // (work during a message), and a framework-injected System notice.
    let middle_1 = vec![
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"src/auth.rs\"}"}}]}),
        json!({"role": "tool", "tool_call_id": "c1", "content": "Error: file not found"}),
        json!({"role": "user", "content": "Also support WebAuthn passkeys and keep TTL at 3600s."}),
        json!({"role": "user", "content": "System notice: You attempted to conclude while plan steps remain incomplete."}),
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c2", "type": "function", "function": {"name": "create_file", "arguments": "{\"path\":\"src/auth.rs\"}"}}]}),
        json!({"role": "tool", "tool_call_id": "c2", "content": "Created src/auth.rs"}),
    ];

    let extracted_1 = extract_preserved_user_messages(&middle_1);
    assert_eq!(
        extracted_1,
        vec!["Also support WebAuthn passkeys and keep TTL at 3600s.".to_string()],
        "must extract real later user message and exclude System notice"
    );

    let digest_1 = build_compaction_digest(&middle_1);
    assert!(
        digest_1.contains("src/auth.rs"),
        "digest must include compact tool-call args so silent-chat turns retain file context: {digest_1}"
    );
    assert!(
        digest_1.contains("Error: file not found"),
        "digest must surface tool errors: {digest_1}"
    );
    assert!(
        !digest_1.contains("<user_message>\nSystem notice:"),
        "System notice must never be wrapped as a real <user_message>: {digest_1}"
    );

    let tail_1 = vec![json!({"role": "user", "content": "Now wire up the login route."})];
    let mut messages = vec![sys.clone(), root.clone()];
    messages.extend(middle_1.clone());
    messages.extend(tail_1.clone());
    rebuild_compacted_messages_with_users(
        &mut messages,
        &sys,
        Some(&root),
        &extracted_1,
        "Created src/auth.rs with WebAuthn scaffolding.",
        &tail_1,
    );

    assert_eq!(messages[0], sys, "system prompt preserved verbatim");
    assert_eq!(messages[1], root, "initial user request preserved verbatim");
    let snap_1 = messages[2]["content"].as_str().unwrap();
    assert!(snap_1.starts_with("[MID-TURN COMPACTED CONTEXT SNAPSHOT]"));
    assert!(snap_1.contains("<preserved_user_messages>"));
    assert!(snap_1.contains("Also support WebAuthn passkeys and keep TTL at 3600s."));
    assert!(snap_1.contains("<compacted_work_summary>"));
    assert!(snap_1.contains("Created src/auth.rs with WebAuthn scaffolding."));

    // Compaction #2: the previous snapshot AND the newer user message ("Now wire up the login route.")
    // both land in middle_2. Both user messages must survive verbatim in chronological order!
    let middle_2 = vec![
        messages[2].clone(),
        messages[3].clone(),
        messages[4].clone(),
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c3", "type": "function", "function": {"name": "edit_file", "arguments": "{\"path\":\"src/server/auth.rs\"}"}}]}),
        json!({"role": "tool", "tool_call_id": "c3", "content": "ok"}),
    ];
    let extracted_2 = extract_preserved_user_messages(&middle_2);
    assert_eq!(
        extracted_2,
        vec![
            "Also support WebAuthn passkeys and keep TTL at 3600s.".to_string(),
            "Now wire up the login route.".to_string(),
        ],
        "second compaction must carry forward prior preserved user messages AND add new ones"
    );

    let tail_2 = vec![json!({"role": "user", "content": "Run cargo test."})];
    rebuild_compacted_messages_with_users(
        &mut messages,
        &sys,
        Some(&root),
        &extracted_2,
        "Wired login route in src/server/auth.rs.",
        &tail_2,
    );
    let snap_2 = messages[2]["content"].as_str().unwrap();
    assert!(snap_2.contains("Also support WebAuthn passkeys and keep TTL at 3600s."));
    assert!(snap_2.contains("Now wire up the login route."));
    assert!(snap_2.contains("Wired login route in src/server/auth.rs."));
}

#[test]
fn test_manual_compact_anchor_preserves_later_user_messages_v5_4_3() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();
    let conv = env
        .db
        .create_conversation(
            "ManualCompact",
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
    let _m1 = env
        .db
        .add_message(
            cid,
            "user",
            "Initial ask: migrate DB",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    let _m2 = env
        .db
        .add_message(
            cid,
            "assistant",
            "migrated step 1",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    let _m3 = env
        .db
        .add_message(
            cid,
            "user",
            "Second ask: add WAL index",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    let m4 = env
        .db
        .add_message(
            cid,
            "assistant",
            "added WAL index",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    let _m5 = env
        .db
        .add_message(
            cid,
            "user",
            "Third ask: verify backups",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();

    // Anchor placed at m4 with preserved_user_messages (and also works via backfill if omitted).
    env.db
        .set_setting(
            &format!("compaction_anchor:{cid}"),
            &json!({
                "after_msg_id": m4["id"],
                "summary": "DB migrated and WAL index added.",
                "preserved_user_messages": ["Second ask: add WAL index"],
            }),
        )
        .unwrap();

    let (hist, _count, _toks) =
        build_resume_history(&env.db, cid, &HashSet::new(), usize::MAX, false);
    assert!(
        hist.contains("Initial ask: migrate DB"),
        "root user ask preserved: {hist}"
    );
    assert!(
        hist.contains("Second ask: add WAL index"),
        "pre-anchor later user ask preserved verbatim: {hist}"
    );
    assert!(
        hist.contains("DB migrated and WAL index added."),
        "compacted work summary preserved: {hist}"
    );
    assert!(
        !hist.contains("migrated step 1"),
        "pre-anchor assistant work compacted away: {hist}"
    );
    assert!(
        !hist.contains("added WAL index"),
        "pre-anchor assistant work compacted away: {hist}"
    );
    assert!(
        hist.contains("Third ask: verify backups"),
        "post-anchor user ask preserved: {hist}"
    );
}

#[test]
fn test_tools_workspace_isolation_and_run_command() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();
    let ws = env.dir.path().join("workspace");
    let ws_str = ws.to_str().unwrap();
    let pool = ShellPool::new();

    let (out, _) = execute_sync_fs_tool(
        "create_file",
        &json!({"path": "hello.txt", "Content": "line1\nline2\n"}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(out.contains("Wrote"));

    let (read_out, _) = execute_sync_fs_tool(
        "read_file",
        &json!({"path": "hello.txt"}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(read_out.contains("line1") && read_out.contains("line2"));

    // Outside read blocked when allow_outside_reads=false
    let (denied, _) = execute_sync_fs_tool(
        "read_file",
        &json!({"path": "/etc/passwd"}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(denied.contains("outside the active workspace"));

    // Read-only blocks edits & commands
    let (ro_err, _) = execute_sync_fs_tool(
        "run_command",
        &json!({"CommandLine": "echo hi"}),
        ws_str,
        false,
        true,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(ro_err.contains("read-only"));

    let (cmd_out, tid) = execute_sync_fs_tool(
        "run_command",
        &json!({"CommandLine": "export FOO=bar123 && echo $FOO", "RunPersistent": true}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(cmd_out.contains("bar123") && tid.is_some());
    pool.kill_term(tid.as_deref().unwrap());
}

// v5.5.3: strict file-CRUD enforcement — shell CRUD shapes are rejected with a
// pointer to the dedicated tools; directory-level ops remain allowed.
#[test]
fn test_run_command_blocks_shell_file_crud_v5_5_3() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();
    let ws = env.dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_str().unwrap();
    let pool = ShellPool::new();

    let blocked = [
        "sed -i s/a/b/ file.txt",
        "echo hi > file.txt",
        "cat x >> notes.md",
        "rm file.txt",
        "mv a.txt b.txt",
        "cp a.txt b.txt",
        "perl -pi -e s/a/b/ x.txt",
        "tee out.txt",
    ];
    for cmd in blocked {
        let (out, _) = execute_sync_fs_tool(
            "run_command",
            &json!({"CommandLine": cmd}),
            ws_str,
            false,
            false,
            &pool,
            None,
            Some(env.db.db_dir()),
        );
        assert!(out.contains("may NOT perform file CRUD"), "{cmd} -> {out}");
        assert!(
            out.contains("create_file") || out.contains("edit_file") || out.contains("delete_file"),
            "{cmd} -> {out}"
        );
    }

    // Directory-level and non-CRUD commands still run.
    let (ok1, _) = execute_sync_fs_tool(
        "run_command",
        &json!({"CommandLine": "mkdir -p sub && echo hello"}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(!ok1.contains("may NOT perform"), "{ok1}");
    assert!(ws.join("sub").is_dir());
    let (ok2, _) = execute_sync_fs_tool(
        "run_command",
        &json!({"CommandLine": "git -C . status --porcelain > /dev/null || true; echo done"}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(ok2.contains("done"), "{ok2}");
}

// v5.6.7: the file-CRUD guard must not fire on container-runtime object removal or on
// `>` characters that live inside quoted strings / heredoc bodies (they are not shell
// redirection). Both were real false positives that blocked legitimate commands.
#[test]
fn test_file_crud_guard_exempts_containers_and_quoted_redirection_v5_6_7() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();
    let ws = env.dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_str().unwrap();
    let pool = ShellPool::new();

    // Must NOT be blocked: Docker/Podman object removal targets containers/images,
    // never workspace files, so it cannot defeat UI diff tracking.
    let allowed = [
        "docker rm -f mycontainer",
        "docker rm serena-a serena-b serena-c",
        "docker rmi myimage:latest",
        "docker image rm some/image:tag",
        "podman rm -f acontainer",
        "sudo docker rm acontainer",
        // fd-prefixed redirects to /dev/null are explicitly allowed.
        "docker rm acontainer 1>/dev/null 2>&1",
        "docker rmi amage >/dev/null 2>&1 && echo removed",
        // `>` inside a quoted string is not redirection.
        "echo 'use a > b here'",
        "echo \"print(1 > 0)\"",
        // A heredoc body containing `>` is not redirection.
        "cat <<'EOF'\nx = 1 > 0\nEOF",
    ];
    for cmd in allowed {
        let (out, _) = execute_sync_fs_tool(
            "run_command",
            &json!({"CommandLine": cmd}),
            ws_str,
            false,
            false,
            &pool,
            None,
            Some(env.db.db_dir()),
        );
        assert!(
            !out.contains("may NOT perform file CRUD"),
            "false positive: {cmd} -> {out}"
        );
    }

    // Must STILL be blocked: genuine file CRUD regression cases.
    let blocked = [
        "rm file.txt",
        "rm -f notes.md",
        "mv a.txt b.txt",
        "cp a.txt b.txt",
        "echo hi > file.txt",
        "sed -i s/a/b/ file.txt",
        "cat x >> notes.md",
        // A redirect to a real path still fires even next to an allowed command.
        "docker rm acontainer > out.txt",
    ];
    for cmd in blocked {
        let (out, _) = execute_sync_fs_tool(
            "run_command",
            &json!({"CommandLine": cmd}),
            ws_str,
            false,
            false,
            &pool,
            None,
            Some(env.db.db_dir()),
        );
        assert!(
            out.contains("may NOT perform file CRUD"),
            "should be blocked: {cmd} -> {out}"
        );
    }
}

// v5.5.3: delete_file handles directories (Recursive), create_file rejects dirs,
// edit_file reports no-op edits.
#[test]
fn test_file_tools_directory_and_noop_handling_v5_5_3() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();
    let ws = env.dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_str().unwrap();
    let pool = ShellPool::new();

    // create_file into nested path auto-creates parents.
    let (w, _) = execute_sync_fs_tool(
        "create_file",
        &json!({"path": "nested/deep/f.txt", "Content": "alpha
"}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(w.contains("Wrote"), "{w}");

    // delete_file on a directory errors clearly without Recursive.
    let (d1, _) = execute_sync_fs_tool(
        "delete_file",
        &json!({"path": "nested"}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(d1.contains("is a directory"), "{d1}");

    // Recursive delete removes the whole tree.
    let (d2, _) = execute_sync_fs_tool(
        "delete_file",
        &json!({"path": "nested", "Recursive": true}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(d2.contains("Deleted directory"), "{d2}");
    assert!(!ws.join("nested").exists());

    // create_file on a directory path errors.
    std::fs::create_dir_all(ws.join("adir")).unwrap();
    let (w2, _) = execute_sync_fs_tool(
        "create_file",
        &json!({"path": "adir", "Content": "x"}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(w2.contains("is a directory"), "{w2}");

    // edit_file with a missing target errors atomically; no-op on missing file errors clearly.
    let (e0, _) = execute_sync_fs_tool(
        "edit_file",
        &json!({"path": "f2.txt", "Target": "nope", "Replacement": "x"}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(e0.contains("Error reading"), "{e0}");
    let (e1, _) = execute_sync_fs_tool(
        "edit_file",
        &json!({"path": "adir/x.txt", "Target": "nope", "Replacement": "x"}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(e1.contains("Error reading"), "{e1}");
}

#[tokio::test]
async fn test_mock_openai_turn_summaries_and_subagents() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let mock_llm = common::start_mock_http(|path, body| {
        if path.ends_with("/chat/completions") && !body.contains("\"stream\":false") {
            let chunk1 = json!({
                "choices": [{"index": 0, "delta": {"content": "Hello from Rust LLM!"}}],
                "usage": {"prompt_tokens": 12, "completion_tokens": 6}
            });
            let sse = format!("data: {chunk1}\n\ndata: [DONE]\n\n");
            (200, "text/event-stream", sse)
        } else if path.ends_with("/chat/completions") {
            (
                200,
                "application/json",
                json!({
                    "choices": [{"message": {"content": "TITLE: Rust Backend Test\nSUMMARY: Verified mocked OpenAI streaming turn."}}]
                })
                .to_string(),
            )
        } else {
            (200, "application/json", json!({"data": [{"id": "mock-model"}]}).to_string())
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

    let conv = env
        .db
        .create_conversation(
            "New Chat",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_, handle) = env.manager.start_or_queue(&cid, "Say hello");
    if let Some(h) = handle {
        h.await.unwrap();
    }
    // The in-context bookkeeping reply is stored as a HIDDEN message; only visible ones count.
    let msgs: Vec<_> = env
        .db
        .get_messages(&cid)
        .into_iter()
        .filter(|m| m["hidden"].as_bool() != Some(true) && m["hidden"].as_i64() != Some(1))
        .collect();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[1]["content"], json!("Hello from Rust LLM!"));

    let sum_res = env.manager.refresh_conversation_summary(&cid, true).await;
    assert_eq!(sum_res["ok"], json!(true));
    let conv_after = env.db.get_conversation(&cid).unwrap();
    assert_eq!(conv_after["title"], json!("Rust Backend Test"));

    // Launch a subagent run
    let run = env
        .manager
        .launch_subagent(
            &cid,
            "Audit readme",
            "Audit",
            "",
            "Reviewer",
            "mock-model",
            "",
            true,
        )
        .unwrap();
    let rid = run["id"].as_str().unwrap().to_string();
    for _ in 0..40 {
        if env.db.subagent_run_get(&rid).unwrap()["status"] == "done" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let final_run = env.db.subagent_run_get(&rid).unwrap();
    assert_eq!(final_run["status"], json!("done"));
    assert_eq!(final_run["result"], json!("Hello from Rust LLM!"));
}

#[test]
fn test_stream_meta_parser_split_chunks_and_plain_passthrough() {
    // Title-Case normalization with technical acronyms
    assert_eq!(
        format_clean_chat_title("run docker ffmpeg version."),
        "Run Docker FFmpeg Version"
    );
    assert_eq!(
        format_clean_chat_title("uninstall unsloth and daemon"),
        "Uninstall Unsloth And Daemon"
    );
    assert_eq!(
        format_clean_chat_title("web server access troubleshooting"),
        "Web Server Access Troubleshooting"
    );
    assert_eq!(
        format_clean_chat_title("install sportarr docker container"),
        "Install Sportarr Docker Container"
    );
    assert_eq!(
        format_clean_chat_title("Install Sportarr Docker Container"),
        "Install Sportarr Docker Container"
    );

    // Plain text must flush immediately on first non-`[` token with zero buffering
    let mut plain = StreamMetaParser::new(true);
    let (m0, v0) = plain.push("Hello ");
    assert!(m0.is_none());
    assert_eq!(v0, "Hello ");
    let (m1, v1) = plain.push("world");
    assert!(m1.is_none());
    assert_eq!(v1, "world");

    // Split [[CHAT_TITLE: ...]] across arbitrary chunk boundaries + leading whitespace/newline
    let mut tagged = StreamMetaParser::new(true);
    for ch in [
        "  [",
        "[CHAT_",
        "TITLE: run docker ",
        "ffmpeg version",
        "]]\nActual ",
        "answer",
    ] {
        let (meta, vis) = tagged.push(ch);
        if ch.contains("Actual") {
            let (t, s) = meta.expect("expected parsed title when ]] arrives");
            assert_eq!(t, "Run Docker FFmpeg Version");
            assert_eq!(s, "");
            assert_eq!(vis, "Actual ");
        } else if ch == "answer" {
            assert!(meta.is_none());
            assert_eq!(vis, "answer");
        } else {
            assert!(meta.is_none());
            assert!(vis.is_empty());
        }
    }
    assert!(tagged.finish().is_empty());

    // [[CHAT_META: ...]] parses both title & summary and strips cleanly (including optional backticks)
    let mut legacy = StreamMetaParser::new(true);
    let (lm, lv) = legacy.push(
        "[[CHAT_META: title=\"web server access troubleshooting\" | summary=\"Checked nginx logs and fixed 502 error\"]]\nOK",
    );
    let (lm_title, lm_summary) = lm.unwrap();
    assert_eq!(lm_title, "Web Server Access Troubleshooting");
    assert_eq!(lm_summary, "Checked nginx logs and fixed 502 error");
    assert_eq!(lv, "OK");

    let mut backticked = StreamMetaParser::new(true);
    let (bm1, bv1) = backticked.push("`[[CHAT_META: ");
    assert!(bm1.is_none() && bv1.is_empty());
    let (bm2, bv2) = backticked.push("title=\u{201c}docker health check\u{201d} | summary=\u{201c}Verified all containers running\u{201d}]]`\nAll good.");
    let (bm_title, bm_summary) = bm2.unwrap();
    assert_eq!(bm_title, "Docker Health Check");
    assert_eq!(bm_summary, "Verified all containers running");
    assert_eq!(bv2, "All good.");

    // Malformed / short bracket is flushed cleanly on finish
    let mut short = StreamMetaParser::new(true);
    assert_eq!(short.push("[").1, "");
    assert_eq!(short.finish(), "[");
}

#[test]
fn test_strip_chat_meta_tags_v5_3_8() {
    // Leading tag + trailing newlines removed; prose kept verbatim
    assert_eq!(
        strip_chat_meta_tags(
            "[[CHAT_TITLE: Workspace Directory Summary]]\n\n## Workspace Overview"
        ),
        "## Workspace Overview"
    );
    // Case-insensitive, leading whitespace tolerated
    assert_eq!(
        strip_chat_meta_tags("  [[chat_title: some title]]\nHello"),
        "Hello"
    );
    // Legacy CHAT_META also stripped
    assert_eq!(
        strip_chat_meta_tags("[[CHAT_META: title=\"web server access\" | summary=\"x\"]]\nOK"),
        "OK"
    );
    // Duplicate headers: a second one mid-message is removed too, gap preserved
    assert_eq!(
        strip_chat_meta_tags("[[CHAT_TITLE: a b]]\nBody [[CHAT_TITLE: c d]] more"),
        "Body  more"
    );
    // Unterminated tag is never eaten — prose survives verbatim
    let unterminated = "[[CHAT_TITLE: partial never closes prose stays";
    assert_eq!(strip_chat_meta_tags(unterminated), unterminated);
    // Untouched passthrough (no tag marker at all)
    assert_eq!(
        strip_chat_meta_tags("Plain answer [[not a meta"),
        "Plain answer [[not a meta"
    );
    // clean_push_text no longer leaks a raw header into notifications
    assert_eq!(
        clean_push_text(
            "[[CHAT_TITLE: Workspace Directory Summary]]\nVerified workspace layout.",
            140
        ),
        "Verified workspace layout."
    );
    // parse_title_and_summary tolerates a stray header line before TITLE:
    assert_eq!(
        parse_title_and_summary("[[CHAT_TITLE: x y]]\nTITLE: Run Docker FFmpeg Version"),
        ("Run Docker FFmpeg Version".to_string(), String::new())
    );
    // Plain unprefixed replies (summary prompt contract) land in the summary
    // slot, not the title slot — unprefixed + empty summary means summary text.
    assert_eq!(
        parse_title_and_summary("Delivered capybara overview covering size and habitat."),
        (
            String::new(),
            "Delivered capybara overview covering size and habitat.".to_string()
        )
    );
    // Explicit TITLE: prefix still wins for the title slot with no summary.
    assert_eq!(
        parse_title_and_summary("TITLE: Run Docker FFmpeg Version"),
        ("Run Docker FFmpeg Version".to_string(), String::new())
    );
}

#[test]
fn test_chat_meta_single_closing_bracket_leak_stripped() {
    let leaked = "[[CHAT_META: title=\"Docker Container Health Summary\" | summary=\"All 33 containers running and healthy; none unhealthy or stopped.\"]\n\nSummary\n33 containers, all running — 0 stopped/exited";

    // 1. Live StreamMetaParser extracts meta and strips the single-`]` header cleanly.
    let mut parser = StreamMetaParser::new(true);
    let (meta, vis) = parser.push(leaked);
    assert_eq!(
        meta,
        Some((
            "Docker Container Health Summary".to_string(),
            "All 33 containers running and healthy; none unhealthy or stopped.".to_string(),
        ))
    );
    assert_eq!(
        vis,
        "Summary\n33 containers, all running — 0 stopped/exited"
    );
    assert!(parser.finish().is_empty());

    // 2. Split SSE chunk boundary: single `]` at chunk end waits for next delta.
    let mut split_double = StreamMetaParser::new(true);
    let (m1, v1) = split_double.push("[[CHAT_META: title=\"Docker Health\" | summary=\"OK\"]");
    assert!(m1.is_none() && v1.is_empty());
    let (m2, v2) = split_double.push("]\nAll good.");
    assert_eq!(m2, Some(("Docker Health".to_string(), "OK".to_string())));
    assert_eq!(v2, "All good.");
    assert!(split_double.finish().is_empty());

    let mut split_single = StreamMetaParser::new(true);
    let (s1, sv1) = split_single.push("[[CHAT_META: title=\"Docker Health\" | summary=\"OK\"]");
    assert!(s1.is_none() && sv1.is_empty());
    let (s2, sv2) = split_single.push("\nAll good.");
    assert_eq!(s2, Some(("Docker Health".to_string(), "OK".to_string())));
    assert_eq!(sv2, "All good.");
    assert!(split_single.finish().is_empty());

    // 3. Backtick-wrapped single-`]` tag.
    let mut bt = StreamMetaParser::new(true);
    let (bm, bv) = bt.push("`[[CHAT_META: title=\"docker health\" | summary=\"ok\"]`\nAll good.");
    assert_eq!(bm, Some(("Docker Health".to_string(), "ok".to_string())));
    assert_eq!(bv, "All good.");

    // 4. Brackets inside quoted fields must not truncate early.
    let mut inner_br = StreamMetaParser::new(true);
    let (ibm, ibv) =
        inner_br.push("[[CHAT_META: title=\"[Bug] Fix login\" | summary=\"Fixed [v2] bug\"]\nDone");
    assert_eq!(
        ibm,
        Some(("[Bug] Fix Login".to_string(), "Fixed [v2] bug".to_string()))
    );
    assert_eq!(ibv, "Done");

    // 5. Defense-in-depth strip_chat_meta_tags catches exact leak, EOF, and avoids eating later lines.
    assert_eq!(
        strip_chat_meta_tags(leaked),
        "Summary\n33 containers, all running — 0 stopped/exited"
    );
    assert_eq!(
        strip_chat_meta_tags("[[CHAT_META: title=\"Docker Health\" | summary=\"All up\"]"),
        ""
    );
    assert_eq!(
        strip_chat_meta_tags("[[CHAT_META: title=\"T\" | summary=\"S\"]\nCode: `a[b[0]]`"),
        "Code: `a[b[0]]`"
    );
    assert_eq!(
        strip_chat_meta_tags("[[CHAT_TITLE: Docker Health]\nBody"),
        "Body"
    );
    // Single-`]` tag flushed at EOF by StreamMetaParser::finish() must not leak.
    let mut eof_single = StreamMetaParser::new(true);
    let (em, ev) = eof_single.push("[[CHAT_META: title=\"Docker Health\" | summary=\"All up\"]");
    assert!(em.is_none() && ev.is_empty());
    assert!(eof_single.finish().is_empty());
}

#[test]
fn test_strip_and_stream_leaked_plan_tags() {
    // Exact pattern observed when LLM mimics [[CHAT_TITLE:...]] with [[PLAN:...]]
    let leaked = "\n\n[[PLAN: 1 Locate agy web repo done · 2 Inspect latest commit done · 3 Verify refactor details done · 4 Write summary done]]\n\nHere's a detailed review:";
    assert!(contains_leaked_meta_tag(leaked));
    assert_eq!(strip_chat_meta_tags(leaked), "Here's a detailed review:");

    // Trailing [[PLAN: ...]] tag + preceding blank lines removed cleanly
    assert_eq!(
        strip_chat_meta_tags("All checks passed.\n\n[[PLAN: 1 Run tests done · 2 Push repo done]]"),
        "All checks passed."
    );
    // Mid-message [[STEPS: ...]] / [[PLAN_STEPS: ...]] removed; unrelated wiki-links untouched
    assert_eq!(
        strip_chat_meta_tags("Intro [[STEPS: 1 a done]] body [[planet]] end"),
        "Intro  body [[planet]] end"
    );
    assert!(!contains_leaked_meta_tag(
        "Normal text with [[planet]] wiki link"
    ));
    assert_eq!(
        clean_push_text(
            "[[PLAN: 1 a done · 2 b done]]\nVerified refactor details.",
            140
        ),
        "Verified refactor details."
    );

    // StreamMetaParser strips [[CHAT_TITLE: ...]] followed in separate chunks by \n\n[[PLAN: ...]]\n\n
    let mut parser = StreamMetaParser::new(true);
    let mut visible_out = String::new();
    let mut title_out = String::new();
    for ch in [
        "[[CHAT_TITLE: agy web commit review]]",
        "\n\n[[PLAN: 1 Locate agy web repo done · ",
        "2 Inspect latest commit done · ",
        "3 Verify refactor details done · ",
        "4 Write summary done]]",
        "\n\nHere's ",
        "a detailed review.",
    ] {
        let (meta, vis) = parser.push(ch);
        if let Some((t, _)) = meta {
            if !t.is_empty() {
                title_out = t;
            }
        }
        visible_out.push_str(&vis);
    }
    visible_out.push_str(&parser.finish());
    assert_eq!(title_out, "Agy Web Commit Review");
    assert_eq!(visible_out, "Here's a detailed review.");

    // Long (>280 char) [[PLAN: ...]] tag before prose still strips completely
    let long_plan = format!(
        "[[PLAN: {}]]\nFinal answer.",
        (1..=10)
            .map(|i| format!("{i} Step number {i} with detailed label done"))
            .collect::<Vec<_>>()
            .join(" · ")
    );
    assert!(long_plan.len() > 350);
    let mut long_parser = StreamMetaParser::new(true);
    let (lm, lv) = long_parser.push(&long_plan);
    assert!(lm.is_none());
    assert_eq!(format!("{lv}{}", long_parser.finish()), "Final answer.");
}

#[tokio::test]
async fn test_streamed_leaked_plan_tag_is_stripped_from_sse_and_db() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let mock_llm = common::start_mock_http(|path, _body| {
        if path.ends_with("/chat/completions") {
            let c1 = json!({"choices": [{"index": 0, "delta": {"content": "[[CHAT_TITLE: agy web commit review]]"}}]}).to_string();
            let c2 = json!({"choices": [{"index": 0, "delta": {"content": "\n\n[[PLAN: 1 Locate agy web repo done · 2 Inspect latest commit done · 3 Verify refactor details done · 4 Write summary done]]\n\n"}}]}).to_string();
            let c3 = json!({
                "choices": [{"index": 0, "delta": {"content": "Here is the detailed commit summary."}}],
                "usage": {"prompt_tokens": 12, "completion_tokens": 15}
            }).to_string();
            let sse = format!("data: {c1}\n\ndata: {c2}\n\ndata: {c3}\n\ndata: [DONE]\n\n");
            (200, "text/event-stream", sse)
        } else {
            (200, "application/json", json!({"data": [{"id": "mock-model"}]}).to_string())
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

    let conv = env
        .db
        .create_conversation(
            "New Chat",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_queued, handle) = env.manager.start_or_queue(&cid, "review latest commit");
    let turn = env
        .manager
        .get_live_turn(&cid)
        .expect("expected active live turn");
    if let Some(h) = handle {
        h.await.unwrap();
    }

    let events = turn.lock().unwrap().history.clone();
    let streamed_text: String = events
        .iter()
        .filter(|(k, _)| k == "text")
        .filter_map(|(_, v)| v["delta"].as_str())
        .collect();
    assert_eq!(streamed_text, "Here is the detailed commit summary.");
    assert!(!streamed_text.contains("[[PLAN"));

    let msgs = env.db.get_messages(&cid);
    assert_eq!(
        msgs[1]["content"],
        json!("Here is the detailed commit summary.")
    );
    let conv_after = env.db.get_conversation(&cid).unwrap();
    assert_eq!(conv_after["title"], json!("Agy Web Commit Review"));

    let transcript = env
        .manager
        .load_live_transcript(&cid)
        .expect("saved live transcript");
    let last_asst = transcript
        .iter()
        .rev()
        .find(|m| m["role"] == "assistant")
        .and_then(|m| m["content"].as_str())
        .unwrap_or("");
    assert!(!last_asst.contains("[[PLAN"));
    assert_eq!(last_asst, "Here is the detailed commit summary.");
}

#[test]
fn test_stream_meta_parser_disabled_passthrough_unchanged() {
    // When disabled (subagent / meta_from_llm) the parser passes text through
    // raw — the finalization scrub is what protects those paths.
    let mut off = StreamMetaParser::new(false);
    let (m, v) = off.push("[[CHAT_TITLE: hidden title]]\nvisible");
    assert!(m.is_none());
    assert_eq!(v, "[[CHAT_TITLE: hidden title]]\nvisible");
}

#[tokio::test]
async fn test_streamed_chat_meta_updates_title_and_summary_live() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let mock_llm = common::start_mock_http(|path, _body| {
        if path.ends_with("/chat/completions") {
            let c1 = json!({"choices": [{"index": 0, "delta": {"content": "[[CHAT_TITLE: install sportarr docker container]]\n"}}]}).to_string();
            let c2 = json!({
                "choices": [{"index": 0, "delta": {"content": "All services are healthy."}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 8}
            }).to_string();
            let sse = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
            (200, "text/event-stream", sse)
        } else {
            (200, "application/json", json!({"data": [{"id": "mock-model"}]}).to_string())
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

    let conv = env
        .db
        .create_conversation(
            "New Chat",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_queued, handle) = env
        .manager
        .start_or_queue(&cid, "install sportarr container please");
    let turn = env
        .manager
        .get_live_turn(&cid)
        .expect("expected active live turn");
    if let Some(h) = handle {
        h.await.unwrap();
    }

    let events = turn.lock().unwrap().history.clone();
    let idx_title = events
        .iter()
        .position(|(k, v)| k == "title" && v["title"] == "Install Sportarr Docker Container")
        .expect("live AI Title-Case event");
    let idx_end = events
        .iter()
        .position(|(k, _)| k == "done")
        .expect("done event");
    assert!(idx_title < idx_end, "title must emit before done");

    let msgs = env.db.get_messages(&cid);
    assert_eq!(msgs[1]["content"], json!("All services are healthy."));
    let conv_after = env.db.get_conversation(&cid).unwrap();
    assert_eq!(
        conv_after["title"],
        json!("Install Sportarr Docker Container")
    );
    assert_eq!(conv_after["summary"], json!(""));
}

#[tokio::test]
async fn test_zero_post_turn_llm_calls_even_with_push_and_reflection() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let saw_instruction = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let calls_c = calls.clone();
    let saw_c = saw_instruction.clone();
    let mock_llm = common::start_mock_http(move |path, body| {
        if path.ends_with("/chat/completions") {
            let n = calls_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if body.contains("<session_metadata>") {
                saw_c.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            assert!(
                !body.contains("[BOOKKEEPING]"),
                "post-turn [BOOKKEEPING] LLM call must never happen"
            );
            assert!(
                !body.contains("memory curator"),
                "post-turn reflection LLM call must never happen"
            );
            let c1 = json!({"choices": [{"index": 0, "delta": {"content": "[[CHAT_META: title=\"docker container check\" | summary=\"All 33 Docker containers healthy\"]]\n"}}]}).to_string();
            let c2 = json!({
                "choices": [{"index": 0, "delta": {"content": "Everything is healthy."}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 8}
            })
            .to_string();
            let sse = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
            assert_eq!(n, 0, "expected exactly one /chat/completions call, got {}", n + 1);
            (200, "text/event-stream", sse)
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
    env.db
        .set_setting("agent_reflection_enabled", &json!(true))
        .unwrap();
    env.db
        .set_setting(
            "push_subscriptions",
            &json!([{
                "endpoint": "http://127.0.0.1:9/dead-push-endpoint",
                "keys": {"auth": "AAAAAAAAAAAAAAAAAAAAAA", "p256dh": "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"}
            }]),
        )
        .unwrap();
    agy_local_web::config::invalidate_config_cache();

    let conv = env
        .db
        .create_conversation(
            "New Chat",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_queued, handle) = env.manager.start_or_queue(&cid, "check my docker status");
    let turn = env
        .manager
        .get_live_turn(&cid)
        .expect("expected active live turn");
    if let Some(h) = handle {
        h.await.unwrap();
    }
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "must not issue any LLM call after the final turn"
    );
    assert!(
        saw_instruction.load(std::sync::atomic::Ordering::SeqCst),
        "first-turn request must include <session_metadata>"
    );

    let events = turn.lock().unwrap().history.clone();
    assert!(events
        .iter()
        .any(|(k, v)| k == "title" && v["title"] == "Docker Container Check"));
    assert!(events
        .iter()
        .any(|(k, v)| k == "summary" && v["summary"] == "All 33 Docker containers healthy"));

    let msgs = env.db.get_messages(&cid);
    assert_eq!(msgs.len(), 2, "must not persist hidden bookkeeping message");
    assert_eq!(msgs[0]["content"], json!("check my docker status"));
    assert_eq!(msgs[1]["content"], json!("Everything is healthy."));

    let conv_after = env.db.get_conversation(&cid).unwrap();
    assert_eq!(conv_after["title"], json!("Docker Container Check"));
    assert_eq!(
        conv_after["summary"],
        json!("All 33 Docker containers healthy")
    );
}

#[tokio::test]
async fn test_chat_meta_in_reasoning_content_updates_title_and_summary() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let mock_llm = common::start_mock_http(|path, _body| {
        if path.ends_with("/chat/completions") {
            let c1 = json!({"choices": [{"index": 0, "delta": {"reasoning_content": "[[CHAT_META: title=\"<3-5 word Title-Case title>\" | summary=\"<short>\"]]\n"}}]}).to_string();
            let c2 = json!({"choices": [{"index": 0, "delta": {"reasoning_content": "[[CHAT_META: title=\"octopus quick facts\" | summary=\"Three quick facts about octopuses\"]]\nThinking..."}}]}).to_string();
            let c3 = json!({
                "choices": [{"index": 0, "delta": {"content": "Octopuses have three hearts."}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 8}
            })
            .to_string();
            let sse = format!("data: {c1}\n\ndata: {c2}\n\ndata: {c3}\n\ndata: [DONE]\n\n");
            (200, "text/event-stream", sse)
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

    let conv = env
        .db
        .create_conversation(
            "New Chat",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_, handle) = env
        .manager
        .start_or_queue(&cid, "Tell me 3 quick facts about octopuses.");
    if let Some(h) = handle {
        h.await.unwrap();
    }

    let conv_after = env.db.get_conversation(&cid).unwrap();
    assert_eq!(conv_after["title"], json!("Octopus Quick Facts"));
    assert_eq!(
        conv_after["summary"],
        json!("Three quick facts about octopuses")
    );
    let msgs = env.db.get_messages(&cid);
    assert_eq!(msgs[1]["content"], json!("Octopuses have three hearts."));
}

#[test]
fn test_extract_leaked_tool_calls_recovers_large_xml_and_json_calls() {
    // 1. Complete multi-kilobyte XML <tool_call> with Edits array containing newlines, quotes, and XML tags inside code
    let leaked_xml = concat!(
        "Applying edits now.\n",
        "<tool_call>\n",
        "<function=edit_file>\n",
        "<parameter=Edits>\n",
        r#"[{"Replacement": "use crate::tools::{\n    detect_leaked_tool_call,\n    merge_steps,\n};\n/// <think>strip</think>\npub fn foo() {}", "Target": "old_line\n}"}]"#,
        "\n</parameter>\n",
        "<parameter=path>\n",
        "/home/matt/agy-local-win/src/agent.rs\n",
        "</parameter>\n",
        "</function>\n",
        "</tool_call>"
    );
    let (cleaned, calls) = extract_leaked_tool_calls(leaked_xml);
    assert_eq!(cleaned, "Applying edits now.");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["function"]["name"], json!("edit_file"));
    let parsed_args: serde_json::Value =
        serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(
        parsed_args["path"],
        json!("/home/matt/agy-local-win/src/agent.rs")
    );
    assert_eq!(parsed_args["Edits"].as_array().unwrap().len(), 1);
    assert!(parsed_args["Edits"][0]["Replacement"]
        .as_str()
        .unwrap()
        .contains("<think>strip</think>"));

    // 2. JSON-style <tool_call>{"name": ...}</tool_call>
    let leaked_json = "<tool_call>{\"name\": \"run_command\", \"arguments\": {\"CommandLine\": \"git status\"}}</tool_call>";
    let (cleaned_j, calls_j) = extract_leaked_tool_calls(leaked_json);
    assert_eq!(cleaned_j, "");
    assert_eq!(calls_j.len(), 1);
    assert_eq!(calls_j[0]["function"]["name"], json!("run_command"));

    // 3. Truly truncated/unclosed <tool_call> returns 0 recovered calls (triggers chunked retry)
    let trunc = "<tool_call>\n<function=edit_file>\n<parameter=Edits>\n[{\"Target\": \"broken";
    let (_ct, empty_calls) = extract_leaked_tool_calls(trunc);
    assert!(empty_calls.is_empty());
    assert_eq!(
        detect_leaked_tool_call(trunc),
        Some("edit_file".to_string())
    );
}

#[tokio::test]
async fn test_agent_waits_for_background_command_instead_of_ending_early() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let call_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_completion = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cc = call_count.clone();
    let sc = seen_completion.clone();

    let mock_llm = common::start_mock_http(move |path, body| {
        if path.ends_with("/chat/completions") && !body.contains("\"stream\":false") {
            let n = cc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                let c = json!({
                    "choices": [{"index": 0, "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_bg_1",
                            "type": "function",
                            "function": {
                                "name": "run_command",
                                "arguments": "{\"CommandLine\":\"sleep 0.6 && echo TESTS_PASSED_99\",\"WaitMsBeforeAsync\":200}"
                            }
                        }]
                    }}]
                }).to_string();
                let sse = format!("data: {c}\n\ndata: [DONE]\n\n");
                (200, "text/event-stream", sse)
            } else if n == 1 {
                // Model mistakenly attempts to stop immediately after command went background
                let c = json!({"choices": [{"index": 0, "delta": {"content": "Started test run."}}]}).to_string();
                let sse = format!("data: {c}\n\ndata: [DONE]\n\n");
                (200, "text/event-stream", sse)
            } else {
                if body.contains("TESTS_PASSED_99") {
                    sc.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                let c = json!({"choices": [{"index": 0, "delta": {"content": " All tests passed (TESTS_PASSED_99)."}}]}).to_string();
                let sse = format!("data: {c}\n\ndata: [DONE]\n\n");
                (200, "text/event-stream", sse)
            }
        } else {
            (200, "application/json", json!({"choices": [{"message": {"content": "TITLE: Run Cargo Test Suite"}}]}).to_string())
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

    let conv = env
        .db
        .create_conversation(
            "New Chat",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_q, handle) = env.manager.start_or_queue(&cid, "run cargo test suite");
    if let Some(h) = handle {
        h.await.unwrap();
    }

    assert!(
        seen_completion.load(std::sync::atomic::Ordering::SeqCst),
        "expected backend to wait for background command and feed TESTS_PASSED_99 back to model"
    );
    assert!(call_count.load(std::sync::atomic::Ordering::SeqCst) >= 3);
    let msgs = env.db.get_messages(&cid);
    assert!(msgs[1]["content"]
        .as_str()
        .unwrap()
        .contains("TESTS_PASSED_99"));

    // Also test bare <function=edit_file> recovery without <tool_call> wrapper
    let bare = "<function=edit_file>\n<parameter=path>\n/tmp/x.rs\n</parameter>\n<parameter=Target>\na\n</parameter>\n<parameter=Replacement>\nb\n</parameter>\n</function>";
    let (cleaned_b, rec_b) = extract_leaked_tool_calls(bare);
    assert_eq!(cleaned_b, "");
    assert_eq!(rec_b.len(), 1);
    assert_eq!(rec_b[0]["function"]["name"], json!("edit_file"));
}

#[tokio::test]
async fn test_agent_enforces_holistic_completion_when_plan_steps_remain_pending() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let step_no = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sn = step_no.clone();

    let mock_llm = common::start_mock_http(move |path, _body| {
        if path.ends_with("/chat/completions") {
            let n = sn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                // Model sets a 2-step plan (step 1 done, step 2 still pending)
                let c = json!({
                    "choices": [{"index": 0, "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_plan_1",
                            "type": "function",
                            "function": {
                                "name": "update_steps",
                                "arguments": "{\"steps\":[{\"title\":\"Survey Changes\",\"status\":\"done\"},{\"title\":\"Apply And Verify\",\"status\":\"pending\"}]}"
                            }
                        }]
                    }}]
                }).to_string();
                (200, "text/event-stream", format!("data: {c}\n\ndata: [DONE]\n\n"))
            } else if n == 1 {
                // Model tries to stop right after surveying without finishing pending step 2
                let c = json!({"choices": [{"index": 0, "delta": {"content": "Now let me apply the changes:"}}]}).to_string();
                (200, "text/event-stream", format!("data: {c}\n\ndata: [DONE]\n\n"))
            } else if n == 2 {
                // Forced resume: completes step 2 cleanly
                let c = json!({
                    "choices": [{"index": 0, "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_plan_2",
                            "type": "function",
                            "function": {
                                "name": "update_steps",
                                "arguments": "{\"steps\":[{\"title\":\"Survey Changes\",\"status\":\"done\"},{\"title\":\"Apply And Verify\",\"status\":\"done\"}]}"
                            }
                        }]
                    }}]
                }).to_string();
                (200, "text/event-stream", format!("data: {c}\n\ndata: [DONE]\n\n"))
            } else {
                let c = json!({"choices": [{"index": 0, "delta": {"content": " All tasks completed and verified."}}]}).to_string();
                (200, "text/event-stream", format!("data: {c}\n\ndata: [DONE]\n\n"))
            }
        } else {
            (200, "application/json", json!({"choices": [{"message": {"content": "TITLE: Holistic Task Completion"}}]}).to_string())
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

    let conv = env
        .db
        .create_conversation(
            "New Chat",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_q, handle) = env.manager.start_or_queue(&cid, "survey and apply changes");
    if let Some(h) = handle {
        h.await.unwrap();
    }

    assert!(step_no.load(std::sync::atomic::Ordering::SeqCst) >= 4);
    let msgs = env.db.get_messages(&cid);
    assert!(msgs[1]["content"]
        .as_str()
        .unwrap()
        .contains("All tasks completed and verified."));
}

// ---------------------------------------------------------------------------
// v5.2.1: anti-loop detection for streaming thinking output
// ---------------------------------------------------------------------------

#[test]
fn test_thinking_loop_detector_v5_2_1() {
    // Classic small-cycle repetition trap inside the 500-char window fires.
    let mut d = ThinkingLoopDetector::new();
    d.feed(&"Let me think about this. ".repeat(20));
    let info = d.scan().expect("repetition trap must be detected");
    assert!(info.confidence >= LOOP_DETECTION_THRESHOLD, "got {info:?}");
    assert_eq!(info.cycle, 25);
    assert!(info.repeats >= 3);

    // Varied prose must NOT trigger.
    let mut d2 = ThinkingLoopDetector::new();
    let words = [
        "The",
        "quick",
        "brown",
        "fox",
        "jumps",
        "over",
        "lazy",
        "dogs",
        "while",
        "analyzing",
        "the",
        "code",
        "base",
        "carefully",
        ".",
    ];
    let mut text = String::new();
    // Deterministic pseudo-random pick (no rand crate needed in tests).
    let mut seed = 7u32;
    for _ in 0..300 {
        seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
        text.push_str(words[(seed >> 16) as usize % words.len()]);
        text.push(' ');
    }
    d2.feed(&text);
    assert!(
        d2.scan().is_none(),
        "varied prose must not trip the detector"
    );

    // Cooldown: an immediate re-scan of the SAME episode is suppressed, but a
    // scan after the cooldown window fires again.
    let mut d3 = ThinkingLoopDetector::new();
    d3.feed(&"ab".repeat(150));
    assert!(d3.scan().is_some(), "first scan must report");
    assert!(
        d3.scan().is_none(),
        "cooldown must suppress the immediate re-scan"
    );

    // Rolling window trims to LOOP_DETECTION_WINDOW chars.
    let mut d4 = ThinkingLoopDetector::new();
    for _ in 0..60 {
        d4.feed(&"abcdefghij".repeat(10));
    }
    assert!(d4.scan().is_some());

    // Recovery: after fresh (non-repeating) text arrives the loop clears.
    let mut d5 = ThinkingLoopDetector::new();
    d5.feed(&"I need to check I need to check ".repeat(15));
    assert!(d5.scan().is_some());
    d5.feed(" Actually, the fix is simple: update the config and rerun. ");
    d5.feed("And then we verify the change with the scoped test run before pushing.");
    assert!(d5.scan().is_none(), "fresh text must clear the loop state");

    // reset() clears everything.
    let mut d6 = ThinkingLoopDetector::new();
    d6.feed(&"ab".repeat(150));
    assert!(d6.scan().is_some());
    d6.reset();
    assert!(d6.scan().is_none());
}

// ---------------------------------------------------------------------------
// v5.6.9: fuzzy sentence-level anti-loop detection (near-identical reworded
// repetition traps that byte-exact matching cannot see)
// ---------------------------------------------------------------------------

/// Matt's exact production loop text: the same thought re-emerges with 1-2
/// words changed between iterations ("final"->"details", "I have"->"I now
/// have", "concrete, verified design"->"verified design"). No single sentence
/// ever repeats byte-identically more than 4 times, so the old exact-match
/// sentence detector (and the periodic scanner, whose cycle drifts) never
/// fired and the loop ran for minutes.
fn matt_loop_text() -> String {
    let mut s = String::new();
    for _ in 0..5 {
        s.push_str("Let me confirm the final integration points before implementing.");
        s.push_str(
            "I have a complete understanding of the architecture and a concrete, verified design.",
        );
    }
    s.push_str("I have a complete understanding and a verified design.");
    s.push_str("Let me confirm the final integration details before implementing");
    s
}

#[test]
fn test_thinking_loop_fuzzy_near_identical_sentences_v5_6_9() {
    // The exact production failure text must now be detected.
    let mut d = ThinkingLoopDetector::new();
    d.feed(&matt_loop_text());
    let info = d.scan().expect("near-identical loop text must be detected");
    assert!(
        info.repeats >= LOOP_SENTENCE_REPEATS,
        "fuzzy cluster must reach the repeat threshold, got {info:?}"
    );
    assert!(info.confidence > 0.0);
    // The largest fuzzy cluster in this text is the "complete understanding"
    // sentence (6 near-identical copies vs 4 for the "confirm integration"
    // one) — the sample must surface THAT looped sentence.
    assert!(
        info.sample
            .to_lowercase()
            .contains("complete understanding"),
        "sample should surface the largest looped cluster, got {:?}",
        info.sample
    );
}

#[test]
fn test_thinking_loop_fuzzy_reworded_variants_v5_6_9() {
    // Same loop with the exact variant wording from the incident (each
    // iteration rewords slightly; no byte-identical sentence repeats 5+).
    let variants = [
        "Let me confirm the final integration points before implementing.",
        "Let me confirm the final integration details before implementing.",
        "Let me confirm the last integration points before implementing.",
        "Let me double check the final integration points now.",
        "Let me confirm the final integration points once more.",
        "Let me verify the final integration points before proceeding.",
    ];
    let filler = "The architecture is fully mapped and the design is concrete and verified. ";
    let mut d = ThinkingLoopDetector::new();
    for v in &variants {
        d.feed(filler);
        d.feed(v);
    }
    let info = d
        .scan()
        .expect("reworded near-identical loop must be detected");
    assert!(info.repeats >= 5, "got {info:?}");
}

#[test]
fn test_thinking_loop_fuzzy_below_threshold_no_fire_v5_6_9() {
    // Only LOOP_SENTENCE_REPEATS-1 (=3) near-identical copies: must NOT fire.
    let variants = [
        "Let me confirm the final integration points before implementing.",
        "Let me confirm the final integration details before implementing.",
        "Let me confirm the last integration points before implementing.",
    ];
    let filler = "The architecture is fully mapped and the design is concrete and verified. ";
    let mut d = ThinkingLoopDetector::new();
    for v in &variants {
        d.feed(filler);
        d.feed(v);
    }
    // scan_final counts the trailing fragment too, so even the most generous
    // scan must stay below the threshold.
    assert!(
        d.scan_final().is_none(),
        "below-threshold repeats must not fire"
    );
}

#[test]
fn test_thinking_loop_fuzzy_unrelated_prose_no_fire_v5_6_9() {
    // Legitimate prose that shares words across sentences must NOT cluster:
    // repeated topic words are not repetition when the sentences differ.
    let mut d = ThinkingLoopDetector::new();
    for i in 0..10 {
        let s = format!(
            "Step {i} of the migration touches the database schema and needs a review pass."
        );
        d.feed(&s);
        d.feed("The database schema change is isolated to a single table in this revision.");
    }
    // The second sentence IS repeated verbatim 10x, but it is a legitimately
    // repeated short thought... verify the detector's judgment: it should fire
    // on THAT (verbatim) repetition — instead use fully distinct sentences:
    let mut d2 = ThinkingLoopDetector::new();
    let distinct = [
        "The quick brown fox jumps over the lazy dog near the riverbank at dawn.",
        "A developer shipped the feature after three days of careful review and testing.",
        "The database migration completed successfully without any rollback requirements.",
        "Sunset painted the sky in vivid oranges and purples over the quiet coastline.",
        "The team meeting covered roadmap priorities for the upcoming quarter ahead.",
        "Coffee brewed fresh every morning keeps the late night build jobs running.",
        "The compiler warned about unused variables in the legacy authentication module.",
        "Rain fell steadily on the tin roof while the cat slept on the windowsill.",
    ];
    for s in distinct {
        d2.feed(s);
        d2.feed(" ");
    }
    assert!(
        d2.scan_final().is_none(),
        "distinct prose must not trip the fuzzy detector"
    );
    let _ = d.scan();
}

#[test]
fn test_thinking_loop_short_sentences_ignored_v5_6_9() {
    // Short fragments (below LOOP_SENTENCE_MIN_CHARS / MIN_WORDS) repeated many
    // times must NOT fire the SENTENCE detector. (The periodic scanner may
    // still catch a fully-repeating short tail — that is correct behavior, so
    // this test asserts only the sentence-level judgment.)
    let mut d = ThinkingLoopDetector::new();
    for _ in 0..20 {
        d.feed("Ok. ");
        d.feed("Let me check. ");
    }
    // Feed enough distinct-but-short filler that the periodic scanner has no
    // repeating tail, isolating the sentence detector's decision.
    d.feed("Moving on to the next part of the analysis now.");
    assert!(
        d.scan_final().is_none(),
        "short fragments must be ignored by the sentence detector"
    );
}

#[test]
fn test_visible_content_loop_detector_catches_repeated_headers_v5_10_12() {
    // The incident: the same pre-tool header sentence repeated across many
    // steps. The thinking detector never sees `content` deltas, so this text
    // must be fed to the visible-content detector directly.
    let mut d = ThinkingLoopDetector::new();
    let header = "All four wording edits landed. Now updating the prompt-contract tests to lock in the new behavior (medium reasoning block, corrected update_steps contract, header exception, 16k budget) and checking for other stale assertions.";
    for _ in 0..4 {
        d.feed(header);
    }
    let info = d
        .scan()
        .expect("repeated visible header must be detected by the content loop detector");
    assert!(info.repeats >= 4, "got {info:?}");
}

#[test]
fn test_build_live_segments_excludes_text_segment_v5_10_13() {
    // Regression: build_live_segments previously pushed a `type: "text"`
    // segment carrying the full `content`, while the GET overlay also
    // returns `content` top-level. renderMessageNode renders segments text
    // AND the content fallback, so every refresh/reconnect doubled the
    // pre-tool header. The overlay must not emit a text segment.
    let mut turn = LiveTurn::new("c1", 1, "p", false);
    turn.content = "All four wording edits landed.".to_string();
    turn.thinking = "thinking".to_string();
    let segs = turn.build_live_segments();
    assert!(
        !segs.iter().any(|s| s["type"].as_str() == Some("text")),
        "live segments must not carry a text segment (content is top-level), got {segs:?}"
    );
    assert!(
        segs.iter().any(|s| s["type"].as_str() == Some("thinking")),
        "thinking segment must still be present"
    );
}

#[test]
fn test_live_turn_step_text_started_defaults_false_v5_17_3() {
    // v5.17.3 sticky: a fresh turn must start with the per-step burst flag
    // unset so the first visible chunk of the first step replaces (not
    // appends to) any prior overlay content.
    let turn = LiveTurn::new("c1", 1, "p", false);
    assert!(!turn.step_text_started);
}

#[test]
fn test_thinking_loop_scan_due_gate_v5_6_9() {
    // scan_due() gates the hot-path rescan: false until LOOP_SCAN_INTERVAL_CHARS
    // have arrived since the last scan, true after, and reset by scan().
    let mut d = ThinkingLoopDetector::new();
    assert!(!d.scan_due(), "fresh detector must not be scan-due");
    let short = "x".repeat(LOOP_SCAN_INTERVAL_CHARS - 1);
    d.feed(&short);
    assert!(!d.scan_due(), "below the char budget: not scan-due");
    d.feed("y");
    assert!(d.scan_due(), "at/above the char budget: scan-due");
    d.feed(&"Let me think about this. ".repeat(20));
    assert!(d.scan().is_some());
    assert!(!d.scan_due(), "scan() resets the char budget");
}

#[test]
fn test_thinking_loop_scan_final_counts_last_fragment_v5_6_9() {
    // Mid-stream scan() excludes the still-generating trailing fragment;
    // scan_final() (stream boundary) includes it. Feed exactly enough complete
    // sentences so that WITHOUT the trailing fragment the count is below the
    // threshold, but WITH it the threshold is reached.
    let base =
        "Let me confirm the final integration points and edge cases carefully before implementing.";
    let tail =
        "Let me confirm the final integration details and edge cases carefully before implementing";
    let mut d = ThinkingLoopDetector::new();
    // 3 complete copies of `base` (each followed by a period => complete frags),
    // plus `tail` WITHOUT a trailing period (incomplete mid-stream fragment).
    for _ in 0..3 {
        d.feed(base);
    }
    d.feed(tail);
    // Mid-stream: 3 complete + 1 incomplete-excluded => below threshold.
    assert!(
        d.scan().is_none(),
        "mid-stream scan must not count the incomplete trailing fragment"
    );
    // Stream ends: the trailing fragment is now complete => 4 near-identical
    // copies => threshold reached.
    let info = d
        .scan_final()
        .expect("stream-end scan must count the completed final fragment");
    assert!(info.repeats >= 4, "got {info:?}");
}

#[test]
fn test_thinking_loop_cooldown_and_episodes_v5_6_9() {
    // A detected episode reports once; an immediate rescan is cooldown-suppressed.
    let mut d = ThinkingLoopDetector::with_cooldown(std::time::Duration::from_secs(3600));
    d.feed(&matt_loop_text());
    assert!(d.scan().is_some(), "first detection must report");
    assert_eq!(d.episodes(), 1);
    d.feed(&matt_loop_text());
    assert!(
        d.scan().is_none(),
        "cooldown must suppress the same-episode re-report"
    );
    assert_eq!(d.episodes(), 1, "suppressed scan must not count an episode");
}

#[test]
fn test_thinking_loop_reset_clears_fuzzy_state_v5_6_9() {
    let mut d = ThinkingLoopDetector::new();
    d.feed(&matt_loop_text());
    assert!(d.scan().is_some());
    d.reset();
    assert_eq!(d.episodes(), 0);
    assert!(d.scan_final().is_none(), "reset must clear fuzzy history");
}

#[test]
fn test_thinking_loop_sentence_volume_gate_v5_10_19() {
    // Production false positive (2026-12-20): a short 47-char planning
    // sentence seen 5 times (235 chars, just under the 240 floor) fired
    // the sentence detector on a healthy turn. The volume gate must keep
    // that cluster silent...
    let mut d = ThinkingLoopDetector::new();
    let short = "I should verify the container health status carefully now.";
    // 47-char variant (the observed cycle length): same shape, below floor.
    // 47-char near-identical variants (1 word differs per copy, so the
    // periodic scanner's byte-exact tail check cannot fire — only the
    // fuzzy sentence detector could). Representative length 47 x 5 = 235
    // chars, just under the 240 floor.
    let short47_variants = [
        "I should verify the container health status now.",
        "I should verify the container health status today.",
        "I should verify the container health status again.",
        "I should verify the container health status first.",
        "I should verify the container health status later.",
    ];
    for v in &short47_variants {
        d.feed(v);
        d.feed(short);
    }
    let mut d_short = ThinkingLoopDetector::new();
    for v in &short47_variants {
        d_short.feed(v);
    }
    assert!(
        d_short.scan_final().is_none(),
        "5x a 47-char sentence (235 chars) must not fire the sentence detector"
    );
    let info = d
        .scan_final()
        .expect("a cluster above the volume floor must still fire");
    assert!(info.repeats >= LOOP_SENTENCE_REPEATS, "got {info:?}");
    // ...and a longer near-identical loop (the original matt_loop_text
    // case) still fires, confirming the gate did not weaken real traps.
    let mut d_long = ThinkingLoopDetector::new();
    d_long.feed(&matt_loop_text());
    assert!(
        d_long.scan().is_some(),
        "long near-identical loops must still be detected"
    );
}

#[tokio::test]
async fn test_thinking_loop_detected_emits_banner_event_and_restart_notice_v5_2_1() {
    // v5.11.0: detection is disabled by default; this integration test drives
    // the live streaming path, so enable it for the whole run.
    std::env::set_var("AGY_LOOP_DETECTION", "1");
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let call_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cc = call_count.clone();

    let mock_llm = common::start_mock_http(move |path, body| {
        if path.ends_with("/chat/completions") && !body.contains("\"stream\":false") {
            let n = cc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                // Round 1: the model's thinking stream falls into a repetition
                // trap (>500 chars of the same 25-char cycle), then emits a
                // benign tool call so the turn continues into round 2.
                let mut sse = String::new();
                for _ in 0..24 {
                    let c = json!({"choices": [{"index": 0, "delta": {"reasoning_content": "Let me think about this. "}}]});
                    sse.push_str(&format!("data: {c}\n\n"));
                }
                let c = json!({
                    "choices": [{"index": 0, "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_loop_1",
                            "type": "function",
                            "function": {"name": "view_file", "arguments": "{\"path\": \"/tmp/loop-probe.txt\"}"}
                        }]
                    }}]
                });
                sse.push_str(&format!("data: {c}\n\ndata: [DONE]\n\n"));
                (200, "text/event-stream", sse)
            } else if n == 1 {
                // Round 2: assert the hidden restart notice reached the model.
                assert!(
                    body.contains("LOOP-RECOVERY NOTICE"),
                    "second request must carry the hidden loop-recovery notice"
                );
                let c = json!({"choices": [{"index": 0, "delta": {"content": "Recovered and finished."}}]});
                let sse = format!("data: {c}\n\ndata: [DONE]\n\n");
                (200, "text/event-stream", sse)
            } else {
                let c = json!({"choices": [{"index": 0, "delta": {"content": "Done."}}]});
                let sse = format!("data: {c}\n\ndata: [DONE]\n\n");
                (200, "text/event-stream", sse)
            }
        } else {
            (200, "application/json", json!({"choices": [{"message": {"content": "TITLE: Loop Probe"}}]}).to_string())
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

    let conv = env
        .db
        .create_conversation(
            "New Chat",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_q, handle) = env.manager.start_or_queue(&cid, "probe the loop detector");
    let turn = env
        .manager
        .get_live_turn(&cid)
        .expect("expected active live turn");
    if let Some(h) = handle {
        h.await.unwrap();
    }

    let events = turn.lock().unwrap().history.clone();
    let idx_loop = events
        .iter()
        .position(|(k, _)| k == "loop_detected")
        .expect("loop_detected event must be emitted");
    let idx_done = events
        .iter()
        .position(|(k, _)| k == "done")
        .expect("done event");
    assert!(
        idx_loop < idx_done,
        "loop_detected must fire before the turn ends"
    );
    let (_, payload) = &events[idx_loop];
    assert_eq!(payload["active"], json!(true));
    assert!(payload["confidence"].as_f64().unwrap_or(0.0) >= LOOP_DETECTION_THRESHOLD);
    assert!(
        call_count.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "turn must continue into a second LLM round after detection"
    );
    let msgs = env.db.get_messages(&cid);
    assert!(msgs.iter().any(|m| m["content"]
        .as_str()
        .unwrap_or("")
        .contains("Recovered and finished.")));
}

#[tokio::test]
async fn test_thinking_loop_near_identical_stream_detection_v5_6_9() {
    // Regression for the exact production failure: the model's thinking stream
    // loops on near-identical reworded sentences (no byte-identical sentence
    // repeats 5+ times). The OLD exact-match detector never fired on this and
    // the loop ran for minutes; the fuzzy detector must catch it mid-stream and
    // arm the hidden recovery notice for the next request.
    // v5.11.0: detection is disabled by default; this integration test drives
    // the live streaming path, so enable it for the whole run.
    std::env::set_var("AGY_LOOP_DETECTION", "1");
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let call_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cc = call_count.clone();

    // Matt's loop text, split into realistic small SSE deltas (the stream
    // delivers a few words at a time, not whole sentences).
    let loop_text = matt_loop_text();
    let deltas: Vec<String> = loop_text.split(' ').map(|w| format!("{w} ")).collect();

    let mock_llm = common::start_mock_http(move |path, body| {
        if path.ends_with("/chat/completions") && !body.contains("\"stream\":false") {
            let n = cc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                let mut sse = String::new();
                for d in &deltas {
                    let c = json!({"choices": [{"index": 0, "delta": {"reasoning_content": d}}]});
                    sse.push_str(&format!("data: {c}\n\n"));
                }
                let c = json!({
                    "choices": [{"index": 0, "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_fuzzy_loop_1",
                            "type": "function",
                            "function": {"name": "view_file", "arguments": "{\"path\": \"/tmp/fuzzy-loop-probe.txt\"}"}
                        }]
                    }}]
                });
                sse.push_str(&format!("data: {c}\n\ndata: [DONE]\n\n"));
                (200, "text/event-stream", sse)
            } else if n == 1 {
                // Round 2: the hidden restart notice must have been injected.
                assert!(
                    body.contains("LOOP-RECOVERY NOTICE"),
                    "second request must carry the hidden loop-recovery notice"
                );
                let c = json!({"choices": [{"index": 0, "delta": {"content": "Recovered from fuzzy loop."}}]});
                let sse = format!("data: {c}\n\ndata: [DONE]\n\n");
                (200, "text/event-stream", sse)
            } else {
                let c = json!({"choices": [{"index": 0, "delta": {"content": "Done."}}]});
                let sse = format!("data: {c}\n\ndata: [DONE]\n\n");
                (200, "text/event-stream", sse)
            }
        } else {
            (200, "application/json", json!({"choices": [{"message": {"content": "TITLE: Fuzzy Loop Probe"}}]}).to_string())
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

    let conv = env
        .db
        .create_conversation(
            "New Chat",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_q, handle) = env
        .manager
        .start_or_queue(&cid, "probe the fuzzy loop detector");
    let turn = env
        .manager
        .get_live_turn(&cid)
        .expect("expected active live turn");
    if let Some(h) = handle {
        h.await.unwrap();
    }

    let events = turn.lock().unwrap().history.clone();
    let idx_loop = events
        .iter()
        .position(|(k, _)| k == "loop_detected")
        .expect("loop_detected must fire for the near-identical loop text");
    let idx_done = events
        .iter()
        .position(|(k, _)| k == "done")
        .expect("done event");
    assert!(
        idx_loop < idx_done,
        "loop_detected must fire before the turn ends"
    );
    let (_, payload) = &events[idx_loop];
    assert_eq!(payload["active"], json!(true));
    assert!(
        call_count.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "turn must continue into a second LLM round after detection"
    );
    let msgs = env.db.get_messages(&cid);
    assert!(msgs.iter().any(|m| m["content"]
        .as_str()
        .unwrap_or("")
        .contains("Recovered from fuzzy loop.")));
}

#[test]
fn test_ask_user_args_normalization_and_answer_formatting() {
    // Multi-question payload with object & string options
    let (title, qs) = parse_ask_user_args(&json!({
        "title": "Database Setup",
        "questions": [
            {
                "id": "db",
                "question": "Which database engine?",
                "options": [
                    {"label": "PostgreSQL (Recommended)", "description": "Managed ACID store"},
                    "SQLite"
                ],
                "multi_select": false
            },
            {
                "id": "features",
                "question": "Extra integrations?",
                "options": ["Metrics", "Backups"],
                "multi_select": true
            }
        ]
    }))
    .expect("valid multi-question args");
    assert_eq!(title, "Database Setup");
    assert_eq!(qs.len(), 2);
    assert_eq!(qs[0]["id"], json!("db"));
    assert_eq!(
        qs[0]["options"][0]["label"],
        json!("PostgreSQL (Recommended)")
    );
    assert_eq!(
        qs[0]["options"][0]["description"],
        json!("Managed ACID store")
    );
    assert_eq!(qs[0]["options"][1]["label"], json!("SQLite"));
    assert_eq!(qs[1]["multi_select"], json!(true));

    // Single-question shorthand
    let (t2, q2) = parse_ask_user_args(&json!({
        "question": "Environment name?",
        "placeholder": "e.g. staging"
    }))
    .expect("valid single-question shorthand");
    assert_eq!(t2, "");
    assert_eq!(q2.len(), 1);
    assert_eq!(q2[0]["id"], json!("q1"));
    assert_eq!(q2[0]["placeholder"], json!("e.g. staging"));

    // Empty payload rejected cleanly
    assert!(parse_ask_user_args(&json!({})).is_err());

    // Answer formatting combines selected options and custom text
    let res_str = format_ask_user_answer_result(
        &qs,
        &json!({
            "answers": [
                {"id": "db", "selected": ["PostgreSQL (Recommended)"], "custom_text": ""},
                {"id": "features", "selected": ["Metrics", "Backups"], "custom_text": "Alerting"}
            ]
        }),
    );
    let parsed: serde_json::Value = serde_json::from_str(&res_str).unwrap();
    assert_eq!(parsed["status"], json!("answered"));
    assert_eq!(
        parsed["answers"][0]["answer"],
        json!("PostgreSQL (Recommended)")
    );
    assert_eq!(
        parsed["answers"][1]["answer"],
        json!("Metrics, Backups, Alerting")
    );
}

#[tokio::test]
async fn test_ask_user_in_turn_roundtrip_and_skip() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let seen_tool_body = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let seen_clone = seen_tool_body.clone();
    let call_num = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let call_clone = call_num.clone();

    let mock_llm = common::start_mock_http(move |path, body| {
        if path.ends_with("/chat/completions") {
            let n = call_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                // Round 1: emit ask_user tool call
                let tc = json!({
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "tc_ask_1",
                                "type": "function",
                                "function": {
                                    "name": "ask_user",
                                    "arguments": json!({
                                        "title": "Deploy Target",
                                        "question": "Where should I deploy?",
                                        "options": ["Staging (Recommended)", "Production"]
                                    }).to_string()
                                }
                            }]
                        }
                    }]
                });
                (200, "text/event-stream", format!("data: {tc}\n\ndata: [DONE]\n\n"))
            } else if n == 1 {
                *seen_clone.lock().unwrap() = body.to_string();
                let c = json!({
                    "choices": [{"index": 0, "delta": {"content": "Deploying to Staging now."}}],
                    "usage": {"prompt_tokens": 15, "completion_tokens": 8}
                });
                (200, "text/event-stream", format!("data: {c}\n\ndata: [DONE]\n\n"))
            } else {
                (200, "text/event-stream", "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"OK\"}}]}\n\ndata: [DONE]\n\n".to_string())
            }
        } else {
            (200, "application/json", json!({"data": [{"id": "mock-model"}]}).to_string())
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

    let conv = env
        .db
        .create_conversation(
            "Ask User Test",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_q, handle) = env.manager.start_or_queue(&cid, "deploy the app");

    // Wait until pending_questions contains our question
    let qid = {
        let mut found = None;
        for _ in 0..80 {
            let list = env.manager.list_pending_questions(&cid);
            if !list.is_empty() {
                assert_eq!(list[0]["title"], json!("Deploy Target"));
                assert_eq!(
                    list[0]["questions"][0]["question"],
                    json!("Where should I deploy?")
                );
                found = list[0]["question_id"].as_str().map(str::to_string);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        found.expect("ask_user must register pending question")
    };

    assert!(env.manager.resolve_question(
        &qid,
        Some(json!({"answers": [{"id": "q1", "selected": ["Staging (Recommended)"], "custom_text": ""}]}))
    ));

    if let Some(h) = handle {
        h.await.unwrap();
    }

    let req2 = seen_tool_body.lock().unwrap().clone();
    assert!(
        req2.contains("Staging (Recommended)"),
        "tool result must carry user answer: {req2}"
    );
    let msgs = env.db.get_messages(&cid);
    assert_eq!(msgs[1]["content"], json!("Deploying to Staging now."));

    let turn = env.manager.get_live_turn(&cid).unwrap();
    let events = turn.lock().unwrap().history.clone();
    assert!(events.iter().any(|(k, _)| k == "question_required"));
    assert!(events
        .iter()
        .any(|(k, v)| k == "question_resolved" && v["answered"] == json!(true)));
}

#[tokio::test]
async fn test_file_changes_captures_direct_shell_git_subagent_and_emits_once_at_end() {
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let ws = env.dir.path().join("workspace");
    let repo = ws.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["init", "-q"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["config", "user.email", "t@e.st"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["config", "user.name", "Test"])
        .status()
        .unwrap()
        .success());

    std::fs::write(repo.join("tracked.rs"), "fn a() -> i32 { 1 }\n").unwrap();
    std::fs::write(repo.join("pre_dirty.txt"), "initial\n").unwrap();
    std::fs::write(repo.join("sub_target.rs"), "pub fn s() -> i32 { 10 }\n").unwrap();
    assert!(Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["add", "."])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["commit", "-q", "-m", "init"])
        .status()
        .unwrap()
        .success());
    // Leave pre_dirty.txt dirty BEFORE the turn starts; turn must NOT report it unless modified during turn.
    std::fs::write(repo.join("pre_dirty.txt"), "dirty before turn\n").unwrap();
    // Non-git file in workspace root.
    std::fs::write(ws.join("plain.txt"), "hello\n").unwrap();

    let root_calls = Arc::new(AtomicUsize::new(0));
    let sub_calls = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let root_c = root_calls.clone();
    let sub_c = sub_calls.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let root_c = root_c.clone();
            let sub_c = sub_c.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let head = String::from_utf8_lossy(&buf[..pos]);
                            for line in head.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse::<usize>().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(he) = header_end {
                        if buf.len() >= he + content_len {
                            break;
                        }
                    }
                }
                let raw = String::from_utf8_lossy(&buf).into_owned();
                let mut parts = raw.splitn(2, "\r\n\r\n");
                let head = parts.next().unwrap_or("");
                let body = parts.next().unwrap_or("");
                let path = head
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/");

                let (code, ct, resp_body) = if path.ends_with("/chat/completions")
                    && !body.contains("\"stream\":false")
                {
                    if body.contains("subagent_role:") {
                        let s_idx = sub_c.fetch_add(1, Ordering::SeqCst);
                        if s_idx == 0 {
                            let tcs = vec![
                                json!({
                                    "index": 0,
                                    "id": "call_sub_patch",
                                    "type": "function",
                                    "function": {
                                        "name": "patch_file",
                                        "arguments": json!({
                                            "file_path": "repo/sub_target.rs",
                                            "target": "10",
                                            "replacement": "20"
                                        }).to_string()
                                    }
                                }),
                                json!({
                                    "index": 1,
                                    "id": "call_sub_sh",
                                    "type": "function",
                                    "function": {
                                        "name": "create_file",
                                        "arguments": json!({
                                            "path": "repo/sub_created.txt",
                                            "Content": "from_sub\\n"
                                        }).to_string()
                                    }
                                }),
                            ];
                            let c1 = json!({"choices": [{"index": 0, "delta": {"tool_calls": tcs}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 10, "completion_tokens": 15}});
                            (
                                200,
                                "text/event-stream",
                                format!("data: {c1}\n\ndata: [DONE]\n\n"),
                            )
                        } else {
                            let c1 = json!({"choices": [{"index": 0, "delta": {"content": "Subagent edits applied."}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 12, "completion_tokens": 6}});
                            (
                                200,
                                "text/event-stream",
                                format!("data: {c1}\n\ndata: [DONE]\n\n"),
                            )
                        }
                    } else {
                        let r_idx = root_c.fetch_add(1, Ordering::SeqCst);
                        if r_idx == 0 {
                            let tcs = vec![
                                json!({
                                    "index": 0,
                                    "id": "call_root_edit",
                                    "type": "function",
                                    "function": {
                                        "name": "edit_file",
                                        "arguments": json!({
                                            "file_path": "repo/tracked.rs",
                                            "target": "1",
                                            "replacement": "2"
                                        }).to_string()
                                    }
                                }),
                                json!({
                                    "index": 1,
                                    "id": "call_root_empty",
                                    "type": "function",
                                    "function": {
                                        "name": "create_file",
                                        "arguments": json!({
                                            "path": "repo/.gitkeep",
                                            "Content": ""
                                        }).to_string()
                                    }
                                }),
                                json!({
                                    "index": 2,
                                    "id": "call_root_append",
                                    "type": "function",
                                    "function": {
                                        "name": "create_file",
                                        "arguments": json!({
                                            "path": "plain.txt",
                                            "Content": "updated\\n",
                                            "Append": true
                                        }).to_string()
                                    }
                                }),
                                json!({
                                    "index": 4,
                                    "id": "call_root_sh",
                                    "type": "function",
                                    "function": {
                                        "name": "run_command",
                                        "arguments": json!({
                                            "CommandLine": "echo shell-note"
                                        }).to_string()
                                    }
                                }),
                                json!({
                                    "index": 3,
                                    "id": "call_root_sub",
                                    "type": "function",
                                    "function": {
                                        "name": "invoke_subagent",
                                        "arguments": json!({
                                            "Role": "Sub File Editor",
                                            "Prompt": "Edit repo/sub_target.rs and create repo/sub_created.txt",
                                            "ReadOnly": false
                                        }).to_string()
                                    }
                                }),
                            ];
                            let c1 = json!({"choices": [{"index": 0, "delta": {"tool_calls": tcs}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 20, "completion_tokens": 30}});
                            (
                                200,
                                "text/event-stream",
                                format!("data: {c1}\n\ndata: [DONE]\n\n"),
                            )
                        } else {
                            let c1 = json!({"choices": [{"index": 0, "delta": {"content": "All edits complete."}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 25, "completion_tokens": 8}});
                            (
                                200,
                                "text/event-stream",
                                format!("data: {c1}\n\ndata: [DONE]\n\n"),
                            )
                        }
                    }
                } else if path.ends_with("/chat/completions") {
                    (200, "application/json", json!({"choices": [{"message": {"content": "TITLE: File Changes\nSUMMARY: Tested file changes."}}]}).to_string())
                } else {
                    (
                        200,
                        "application/json",
                        json!({"data": [{"id": "mock-model"}]}).to_string(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {code} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    env.db
        .set_setting(
            "llm_connection",
            &json!({"type": "openai_compat", "base_url": format!("http://{addr}/v1"), "model": "mock-model"}),
        )
        .unwrap();
    env.db
        .set_setting("subagents_enabled", &json!(true))
        .unwrap();
    env.db
        .set_setting("native_subagents_enabled", &json!(true))
        .unwrap();
    env.db
        .set_setting("subagents_orchestrator_only", &json!(false))
        .unwrap();
    env.db
        .set_setting("subagents_max_parallel", &json!(4))
        .unwrap();
    agy_local_web::config::invalidate_config_cache();

    let conv = env
        .db
        .create_conversation(
            "File Changes Hardening",
            ws.to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_q, handle) = env
        .manager
        .start_or_queue(&cid, "Apply direct, shell, and subagent edits");
    if let Some(h) = handle {
        h.await.unwrap();
    }

    let turn = env.manager.get_live_turn(&cid).unwrap();
    let history = turn.lock().unwrap().history.clone();
    let fc_positions: Vec<usize> = history
        .iter()
        .enumerate()
        .filter(|(_, (ev, _))| ev == "file_changes")
        .map(|(i, _)| i)
        .collect();
    let done_pos = history
        .iter()
        .position(|(ev, _)| ev == "done")
        .expect("done event must be emitted");
    assert_eq!(
        fc_positions.len(),
        1,
        "file_changes SSE must be emitted once at end of turn, got positions {fc_positions:?}"
    );
    assert_eq!(
        fc_positions[0] + 1,
        done_pos,
        "file_changes SSE must be emitted immediately before done"
    );

    let fc_files = history[fc_positions[0]].1["files"]
        .as_array()
        .expect("files array in file_changes");
    let names: Vec<&str> = fc_files.iter().filter_map(|f| f["name"].as_str()).collect();
    for expected in [
        "tracked.rs",
        ".gitkeep",
        "plain.txt",
        "sub_target.rs",
        "sub_created.txt",
    ] {
        assert!(
            names.contains(&expected),
            "expected '{expected}' in file_changes; got {names:?}"
        );
    }
    assert!(
        !names.contains(&"pre_dirty.txt"),
        "pre-existing dirty file untouched by this turn must NOT appear in file_changes; got {names:?}"
    );
}
#[tokio::test]
async fn test_first_turn_llm_summary_lands_even_with_stale_summary() {
    // Sidebar contract: on the first turn, inline `[[CHAT_META: ...]]` updates
    // the summary even if a stale summary already existed, with ZERO post-turn
    // helper LLM calls.
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let helper_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let helper_c = helper_calls.clone();
    let mock_llm = common::start_mock_http(move |path, body| {
        if path.ends_with("/chat/completions") && !body.contains("\"stream\":false") {
            let c = json!({
                "choices": [{"index": 0, "delta": {"content": "[[CHAT_META: title=\"Say Hello\" | summary=\"Fresh Sidebar Summary\"]]\nVerified mocked streaming turn."}}],
                "usage": {"prompt_tokens": 8, "completion_tokens": 6}
            });
            let sse = format!("data: {c}\n\ndata: [DONE]\n\n");
            (200, "text/event-stream", sse)
        } else if path.ends_with("/chat/completions") {
            helper_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (
                500,
                "application/json",
                json!({"error": "post-turn helper call must not happen"}).to_string(),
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

    let conv = env
        .db
        .create_conversation(
            "New Chat",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    // Pre-seed a stale summary as if an earlier attempt had landed one.
    let mut upd = serde_json::Map::new();
    upd.insert("summary".to_string(), json!("Stale Old Summary"));
    env.db.update_conversation_fields(&cid, &upd);

    let (_, handle) = env.manager.start_or_queue(&cid, "Say hello");
    if let Some(h) = handle {
        h.await.unwrap();
    }

    let summary = env
        .db
        .get_conversation(&cid)
        .and_then(|c| c["summary"].as_str().map(str::to_string))
        .unwrap_or_default();
    assert_eq!(
        summary, "Fresh Sidebar Summary",
        "first-turn inline CHAT_META summary must overwrite stale summary"
    );
    assert_eq!(
        helper_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "must not issue any post-turn helper LLM call"
    );
}

#[tokio::test]
async fn test_second_turn_does_not_regenerate_existing_summary() {
    // Later turns must NOT burn a helper LLM call regenerating a good summary —
    // only the first turn forces regeneration.
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let helper_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hc = helper_calls.clone();
    let mock_llm = common::start_mock_http(move |path, body| {
        if path.ends_with("/chat/completions") && !body.contains("\"stream\":false") {
            let c = json!({
                "choices": [{"index": 0, "delta": {"content": "Second turn reply."}}],
                "usage": {"prompt_tokens": 8, "completion_tokens": 6}
            });
            let sse = format!("data: {c}\n\ndata: [DONE]\n\n");
            (200, "text/event-stream", sse)
        } else if path.ends_with("/chat/completions") {
            hc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (
                200,
                "application/json",
                json!({"choices": [{"message": {"content": "Should Not Be Regenerated"}}]})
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

    let conv = env
        .db
        .create_conversation(
            "Existing Chat",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let mut upd = serde_json::Map::new();
    upd.insert("summary".to_string(), json!("Good Existing Summary"));
    env.db.update_conversation_fields(&cid, &upd);

    // Seed a prior user+assistant exchange so THIS turn is not the first user
    // message (the only case that forces regeneration).
    env.db
        .add_message(
            &cid,
            "user",
            "Earlier prompt",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
    env.db
        .add_message(
            &cid,
            "assistant",
            "Earlier reply",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();

    let (_, handle) = env.manager.start_or_queue(&cid, "Do another thing");
    if let Some(h) = handle {
        h.await.unwrap();
    }
    // Give the background scheduler time to (wrongly) regenerate if it tries.
    for _ in 0..30 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let s = env
            .db
            .get_conversation(&cid)
            .and_then(|c| c["summary"].as_str().map(str::to_string))
            .unwrap_or_default();
        if s == "Should Not Be Regenerated" {
            break;
        }
    }

    let summary = env
        .db
        .get_conversation(&cid)
        .and_then(|c| c["summary"].as_str().map(str::to_string))
        .unwrap_or_default();
    assert_eq!(
        summary, "Good Existing Summary",
        "non-first turns must not regenerate an existing good summary"
    );
}

// ---------- v5.8.0: lazy MCP tool loading removed ----------
//
// The v5.6.8 tests for persisted deferred-tool activations
// (`deferred_tools:{cid}`) were removed with the lazy-loading feature they
// covered. Every enabled MCP schema is now advertised on every request, so the
// advertised tools array no longer churns mid-turn and the KV prefix stays
// valid without any activation bookkeeping (see FINDINGS_R2.md).

#[tokio::test]
async fn test_framework_review_fixes_tools_search_shell_and_mcp_pool() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let ws = env.dir.path().join("workspace");
    std::fs::create_dir_all(ws.join("src/nested")).unwrap();
    std::fs::create_dir_all(ws.join(".venv/lib")).unwrap();
    std::fs::write(ws.join(".gitignore"), "*.ignored\nignored_dir/\n").unwrap();
    std::fs::create_dir_all(ws.join("ignored_dir")).unwrap();
    std::fs::write(ws.join("ignored_dir/secret.rs"), "needle_here\n").unwrap();
    std::fs::write(ws.join(".venv/lib/pkg.py"), "needle_here\n").unwrap();
    std::fs::write(ws.join("skip.ignored"), "needle_here\n").unwrap();
    std::fs::write(
        ws.join("src/nested/mod.rs"),
        "fn alpha() {}\nfn Needle_Here() {}\nfn beta() {}\n",
    )
    .unwrap();
    std::fs::write(ws.join("binary.bin"), b"\x89PNG\r\n\x1a\n\x00\x00\x00IHDR").unwrap();
    std::fs::write(
        ws.join("wide.txt"),
        format!("{}\nshort\n", "x".repeat(3000)),
    )
    .unwrap();
    let ws_str = ws.to_str().unwrap();
    let pool = ShellPool::new();

    // 0. Compaction digest catches foreground & persistent shell non-zero exit codes.
    let digest_fg = agy_local_web::agent::build_compaction_digest(&[
        json!({
            "role": "tool",
            "content": "<untrusted_tool_output source=\"run_command\">\nCommand exited with status 101.\nerror[E0425]: boom\n</untrusted_tool_output>"
        }),
        json!({
            "role": "tool",
            "content": "<untrusted_tool_output source=\"run_command\">\nTerminalID: t1\nExit code: 2\nfail\n</untrusted_tool_output>"
        }),
    ]);
    assert!(
        digest_fg.contains("Command exited with status 101."),
        "digest missing fg exit code: {digest_fg}"
    );
    assert!(
        digest_fg.contains("Exit code: 2"),
        "digest missing persistent exit code: {digest_fg}"
    );

    // 1. read_file rejects binary files cleanly and clips overly long lines.
    let (bin_out, _) = execute_sync_fs_tool(
        "read_file",
        &json!({"path": "binary.bin"}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(bin_out.contains("binary file"), "got: {bin_out}");

    let (wide_out, _) = execute_sync_fs_tool(
        "read_file",
        &json!({"path": "wide.txt"}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(
        wide_out.contains("line truncated, 3000 chars"),
        "got: {wide_out}"
    );
    assert!(wide_out.contains("2: short"), "got: {wide_out}");

    // 2. find_file supports relative path globs and respects .gitignore / .venv.
    let (ff_glob, _) = execute_sync_fs_tool(
        "find_file",
        &json!({"Pattern": "src/**/*.rs"}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(ff_glob.contains("src/nested/mod.rs"), "got: {ff_glob}");
    assert!(!ff_glob.contains("ignored_dir"), "got: {ff_glob}");

    // 3. search_directory respects .gitignore, CaseInsensitive, Glob, OutputMode, ContextLines.
    let (sd_files, _) = execute_sync_fs_tool(
        "search_directory",
        &json!({"Query": "needle_here", "CaseInsensitive": true, "OutputMode": "files_with_matches"}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(sd_files.contains("src/nested/mod.rs"), "got: {sd_files}");
    assert!(!sd_files.contains("ignored_dir"), "got: {sd_files}");
    assert!(!sd_files.contains(".venv"), "got: {sd_files}");
    assert!(!sd_files.contains("skip.ignored"), "got: {sd_files}");

    let (sd_ctx, _) = execute_sync_fs_tool(
        "search_directory",
        &json!({"Query": "needle_here", "CaseInsensitive": true, "Glob": "*.rs", "ContextLines": 1}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(sd_ctx.contains(":1-fn alpha()"), "got: {sd_ctx}");
    assert!(sd_ctx.contains(":2:fn Needle_Here()"), "got: {sd_ctx}");
    assert!(sd_ctx.contains(":3-fn beta()"), "got: {sd_ctx}");

    // 4. run_command retains BOTH head and tail on >150 KB output, and exempts /tmp scratch ops.
    let (tail_out, _) = execute_sync_fs_tool(
        "run_command",
        &json!({"CommandLine": "python3 -c \"print('HEAD_MARKER'); print('A' * 180000); print('TAIL_ERROR_SUMMARY')\""}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(tail_out.contains("HEAD_MARKER"), "missing head");
    assert!(tail_out.contains("TAIL_ERROR_SUMMARY"), "missing tail");

    let tmp_log = format!(
        "/tmp/agy_test_scratch_{}.log",
        uuid::Uuid::new_v4().simple()
    );
    let (tmp_out, _) = execute_sync_fs_tool(
        "run_command",
        &json!({"CommandLine": format!("echo ok > {tmp_log} && rm -f {tmp_log}")}),
        ws_str,
        false,
        false,
        &pool,
        None,
        Some(env.db.db_dir()),
    );
    assert!(
        !tmp_out.contains("may NOT perform file CRUD"),
        "got: {tmp_out}"
    );

    // 5. Read-only mode retains read_only MCP tools and drops mutating ones.
    let ro_spec = agy_local_web::mcp::McpToolSpec {
        exposed_name: "web_search".to_string(),
        remote_name: "web_search".to_string(),
        server: json!({"id": "web_search", "name": "Web Search"}),
        openai_schema: json!({"type": "function", "function": {"name": "web_search", "description": "s", "parameters": {"type": "object"}}}),
        read_only: true,
    };
    let rw_spec = agy_local_web::mcp::McpToolSpec {
        exposed_name: "send_email".to_string(),
        remote_name: "send_email".to_string(),
        server: json!({"id": "emailer", "name": "Emailer"}),
        openai_schema: json!({"type": "function", "function": {"name": "send_email", "description": "e", "parameters": {"type": "object"}}}),
        read_only: false,
    };
    let ro_tools =
        agy_local_web::tools::builtin_tool_schemas(true, false, false, false, &[ro_spec, rw_spec]);
    let ro_names: Vec<&str> = ro_tools
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(
        ro_names.contains(&"web_search"),
        "read_only must retain read_only MCP tools"
    );
    assert!(
        !ro_names.contains(&"send_email"),
        "read_only must exclude mutating MCP tools"
    );

    // 6. Persistent stdio MCP session reuses the same process across calls and propagates raw errors.
    let mock_mcp = env.dir.path().join("mock_mcp.py");
    std::fs::write(
        &mock_mcp,
        r#"import json, os, sys
count = 0
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {}, "serverInfo": {"name": "mock", "version": "1"}}}
        print(json.dumps(resp), flush=True)
    elif method == "tools/call":
        name = msg["params"]["name"]
        if name == "fail_tool":
            resp = {"jsonrpc": "2.0", "id": mid, "result": {"isError": True, "content": [{"type": "text", "text": "boom"}]}}
        else:
            count += 1
            resp = {"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": f"pid={os.getpid()} count={count}"}]}}
        print(json.dumps(resp), flush=True)
"#,
    )
    .unwrap();
    let srv = json!({
        "id": "mock_pool",
        "name": "Mock Pool",
        "enabled": true,
        "transport": "stdio",
        "command": "python3",
        "args": [mock_mcp.to_str().unwrap()],
        "env": {}
    });
    let spec_ok = agy_local_web::mcp::McpToolSpec {
        exposed_name: "ping".to_string(),
        remote_name: "ping".to_string(),
        server: srv.clone(),
        openai_schema: json!({}),
        read_only: true,
    };
    let spec_err = agy_local_web::mcp::McpToolSpec {
        exposed_name: "fail_tool".to_string(),
        remote_name: "fail_tool".to_string(),
        server: srv,
        openai_schema: json!({}),
        read_only: true,
    };
    let http = reqwest::Client::new();
    let r1 = agy_local_web::mcp::call_mcp_tool(&http, &spec_ok, json!({})).await;
    let r2 = agy_local_web::mcp::call_mcp_tool(&http, &spec_ok, json!({})).await;
    assert!(
        r1.contains("count=1") && !r1.contains("<untrusted_mcp_output"),
        "r1={r1}"
    );
    assert!(
        r2.contains("count=2"),
        "expected persistent stdio session reuse across calls: r1={r1}, r2={r2}"
    );
    let r_err = agy_local_web::mcp::call_mcp_tool(&http, &spec_err, json!({})).await;
    assert!(
        r_err.starts_with("Error: MCP:"),
        "MCP error must not be pre-wrapped: {r_err}"
    );
    agy_local_web::mcp::shutdown_mcp_clients().await;
}
