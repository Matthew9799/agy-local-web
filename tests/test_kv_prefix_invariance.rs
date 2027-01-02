//! Dedicated KV-Prefix Invariance Regression Suite for `agy-local-web`.
//!
//! Sole mission: drive realistic multi-step, multi-turn, tool-using, compacted,
//! subagent, and multi-chat workloads end-to-end through `AgentManager` against
//! a stateful Jinja-faithful Mock `llama.cpp` KV simulator (parallel-safe under
//! `cargo nextest` in CI) — OR against a real dedicated testing `llama-server`
//! (`AGY_KV_TEST_LLAMA_URL=... cargo nextest run --test test_kv_prefix_invariance -- --ignored`)
//! — and fail immediately with pinpoint token-diff diagnostics if ANY change
//! breaks the built KV prefix.

mod common;
mod kv_harness;

use agy_local_web::agent::COMPACT_MARKER;
use agy_local_web::llama_slots;
use kv_harness::{
    start_mock_mcp_http, KvAssertions, LiveLlamaConfig, MockLlamaServer, MockReply, SlotEvent,
};
use serde_json::{json, Value};
use std::time::Duration;

fn create_conv(env: &common::TestEnv, title: &str, ws: &str, persona_id: &str) -> String {
    env.db
        .create_conversation(
            title,
            ws,
            "auto",
            "auto",
            "mock-llama-kv",
            persona_id,
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .expect("create conversation")["id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn run_turn(env: &common::TestEnv, cid: &str, prompt: &str) {
    let (_q, handle) = env.manager.start_or_queue(cid, prompt);
    if let Some(h) = handle {
        h.await.expect("turn join");
    }
}

/// 1. Golden slot 0 bake -> brand-new untitled chat Turn 1 reuses 100% of baked
///    system+tools tokens (`[KV-BUG-1]`, `[KV-BUG-2]`, `[KV-BUG-3]`, `[KV-BUG-6]`).
#[tokio::test]
async fn kv_01_golden_bake_and_turn1_new_chat_prefix_hit() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let ws = env.dir.path().join("workspace");
    let cid = create_conv(&env, "New Chat", ws.to_str().unwrap(), "");
    mock.push_reply(MockReply::text(
        "[[CHAT_META: title=\"Rust Vec Reverse\" | summary=\"Use Vec::reverse in place\"]]\nUse `v.reverse()`.",
    ));

    run_turn(&env, &cid, "How do I reverse a Vec in place in Rust?").await;

    let bakes = mock.golden_bakes();
    assert_eq!(bakes.len(), 1, "expected 1 golden bake before Turn 1");
    let steps = mock.slot0_steps();
    assert_eq!(steps.len(), 1, "expected 1 Turn-1 LLM step");
    KvAssertions::assert_golden_hit(&bakes[0], &steps[0], "kv_01 Turn1");
    assert!(
        steps[0].hit_pct >= 90.0,
        "Turn-1 golden hit_pct should exceed 90%, got {:.1}%",
        steps[0].hit_pct
    );
}

/// 2. Multi-step tool chain (`update_steps` -> parallel `read_file` x2 ->
///    `edit_file` -> `run_command` -> final reply): monotonic LCP growth with
///    zero prefix mutation across all 5 steps.
#[tokio::test]
async fn kv_02_multi_step_tool_chain_read_edit_shell_steps() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let ws = env.dir.path().join("workspace");
    std::fs::write(ws.join("alpha.txt"), "hello world\nline two\n").unwrap();
    std::fs::write(ws.join("beta.txt"), "beta content\n").unwrap();
    let cid = create_conv(&env, "New Chat", ws.to_str().unwrap(), "");

    mock.push_replies([
        // Step 1: initialize plan + parallel reads
        MockReply::tool_calls(vec![
            (
                "tc_plan",
                "update_steps",
                json!({
                    "title": "Update alpha",
                    "items": [
                        {"title": "Read files", "status": "in_progress"},
                        {"title": "Edit and check", "status": "pending"}
                    ]
                }),
            ),
            ("tc_r1", "read_file", json!({"path": "alpha.txt"})),
            ("tc_r2", "read_file", json!({"path": "beta.txt"})),
        ]),
        // Step 2: advance plan + edit_file
        MockReply::tool_calls(vec![
            (
                "tc_plan2",
                "update_steps",
                json!({
                    "title": "Update alpha",
                    "items": [
                        {"title": "Read files", "status": "done"},
                        {"title": "Edit and check", "status": "in_progress"}
                    ]
                }),
            ),
            (
                "tc_edit",
                "edit_file",
                json!({"path": "alpha.txt", "Target": "hello world", "Replacement": "hello kv"}),
            ),
        ]),
        // Step 3: run_command verification
        MockReply::tool_call(
            "tc_sh",
            "run_command",
            json!({"CommandLine": "grep -q 'hello kv' alpha.txt && echo VERIFIED"}),
        ),
        // Step 4: mark plan done
        MockReply::tool_call(
            "tc_plan3",
            "update_steps",
            json!({
                "title": "Update alpha",
                "items": [
                    {"title": "Read files", "status": "done"},
                    {"title": "Edit and check", "status": "done"}
                ]
            }),
        ),
        // Step 5: final answer
        MockReply::text("Updated `alpha.txt` to `hello kv` and verified."),
    ]);

    run_turn(
        &env,
        &cid,
        "Read alpha.txt and beta.txt, update hello world to hello kv, and verify.",
    )
    .await;

    let bakes = mock.golden_bakes();
    let steps = mock.slot0_steps();
    assert_eq!(bakes.len(), 1);
    assert_eq!(steps.len(), 5, "expected 5 steps in multi-tool chain");
    KvAssertions::assert_golden_hit(&bakes[0], &steps[0], "kv_02 Step1");
    for w in steps.windows(2) {
        KvAssertions::assert_strict_continuation(
            &w[0],
            &w[1],
            &format!("kv_02 Step{}->Step{}", w[0].seq, w[1].seq),
        );
    }
}

/// 3. Multi-turn warm continuation across 3 turns (including Turn 1 `[[CHAT_META]]`
///    flipping `allow_ai_title: true -> false` and Turn 2 tool call).
#[tokio::test]
async fn kv_03_multi_turn_warm_continuation_across_3_turns() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let ws = env.dir.path().join("workspace");
    std::fs::write(ws.join("notes.md"), "version=42\n").unwrap();
    let cid = create_conv(&env, "New Chat", ws.to_str().unwrap(), "");

    mock.push_replies([
        // Turn 1: emits CHAT_META (flips conversation title away from "New Chat")
        MockReply::text(
            "[[CHAT_META: title=\"Notes Inspection\" | summary=\"Checked initial request\"]]\nReady to check notes.",
        ),
        // Turn 2 Step 1: read_file
        MockReply::tool_call("tc_n1", "read_file", json!({"path": "notes.md"})),
        // Turn 2 Step 2: answer
        MockReply::text("The version in `notes.md` is 42."),
        // Turn 3: follow-up question
        MockReply::text("Yes, 42."),
    ]);

    run_turn(&env, &cid, "Let's inspect notes.md soon.").await;
    run_turn(&env, &cid, "Read notes.md and report the version.").await;
    run_turn(&env, &cid, "Confirm the number you saw.").await;

    let bakes = mock.golden_bakes();
    let steps = mock.slot0_steps();
    assert_eq!(steps.len(), 4);
    KvAssertions::assert_golden_hit(&bakes[0], &steps[0], "kv_03 Turn1");
    for w in steps.windows(2) {
        KvAssertions::assert_strict_continuation(
            &w[0],
            &w[1],
            &format!("kv_03 seq {} -> {}", w[0].seq, w[1].seq),
        );
    }
}

/// 4. Mid-session DB drift resilience: mutating mandatory_notes, resume_note,
///    and shared skills between Turn 1 and Turn 2 MUST NOT mutate the frozen
///    warm-continuation prefix.
#[tokio::test]
async fn kv_04_mid_session_drift_resilience_notes_lessons_resume() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let ws = env.dir.path().join("workspace");
    let cid = create_conv(&env, "Drift Test", ws.to_str().unwrap(), "");

    mock.push_replies([
        MockReply::text("Turn 1 complete."),
        MockReply::text("Turn 2 complete with frozen KV prefix."),
    ]);

    run_turn(&env, &cid, "First message.").await;

    // Mutate every DB-backed prompt input between turns!
    env.db
        .agent_note_memory_upsert(
            "drift1",
            "New Mandatory Rule",
            "Added mid-session; must not break active chat KV prefix.",
            "ops",
            "[\"mandatory\"]",
        )
        .unwrap();
    env.db
        .agent_note_set(&cid, "Updated resume note mid-session")
        .unwrap();
    let skills_dir = env.dir.path().join("shared_skills");
    std::fs::write(skills_dir.join("mid_skill.md"), "# Mid-session skill\nNew.").unwrap();

    run_turn(&env, &cid, "Second message after DB drift.").await;

    let steps = mock.slot0_steps();
    assert_eq!(steps.len(), 2);
    KvAssertions::assert_strict_continuation(&steps[0], &steps[1], "kv_04 Turn1->Turn2 drift");
}

/// 5. Cross-chat golden slot 0 reuse: three fresh chats with different
///    workspaces, custom persona, and resume note ALL hit 100% of golden slot 0.
#[tokio::test]
async fn kv_05_cross_chat_golden_reuse_different_workspaces_and_personas() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let ws_a = env.dir.path().join("ws_alpha");
    let ws_b = env.dir.path().join("ws_beta");
    let ws_c = env.dir.path().join("ws_gamma");
    for d in [&ws_a, &ws_b, &ws_c] {
        std::fs::create_dir_all(d).unwrap();
    }
    let persona = env
        .db
        .create_persona("TerseReviewer", "Keep every reply under 10 words.")
        .unwrap();
    let pid = persona["id"].as_str().unwrap();

    let cid_a = create_conv(&env, "New Chat", ws_a.to_str().unwrap(), "");
    let cid_b = create_conv(&env, "New Chat", ws_b.to_str().unwrap(), pid);
    env.db
        .agent_note_set(&cid_b, "Resume context: focus on latency.")
        .unwrap();
    let cid_c = create_conv(&env, "Pre-Titled Chat", ws_c.to_str().unwrap(), "");

    mock.push_replies([
        MockReply::text("Alpha OK."),
        MockReply::text("Beta OK."),
        MockReply::text("Gamma OK."),
    ]);

    run_turn(&env, &cid_a, "Check alpha.").await;
    run_turn(&env, &cid_b, "Check beta.").await;
    run_turn(&env, &cid_c, "Check gamma.").await;

    let bakes = mock.golden_bakes();
    assert_eq!(bakes.len(), 1, "golden slot should be baked only once");
    let steps = mock.slot0_steps();
    assert_eq!(steps.len(), 3);
    for (idx, s) in steps.iter().enumerate() {
        KvAssertions::assert_golden_hit(&bakes[0], s, &format!("kv_05 Chat{}", idx + 1));
    }
}

/// 6. Chat switching + Tier-2 conversation slot save & restore:
///    Chat A (2 turns) -> Chat B (evicts slot 0) -> Return to Chat A Turn 3
///    restores Chat A's snapshot and preserves 100% of Chat A Turn 2's KV!
#[tokio::test]
async fn kv_06_chat_switching_tier2_conv_slot_save_and_restore() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let ws = env.dir.path().join("workspace");
    std::fs::write(ws.join("info.txt"), "secret-code=ZEBRA-99\n").unwrap();
    let cid_a = create_conv(&env, "Chat A", ws.to_str().unwrap(), "");
    let cid_b = create_conv(&env, "Chat B", ws.to_str().unwrap(), "");

    mock.push_replies([
        // Chat A Turn 1: read_file + reply
        MockReply::tool_call("tc_a1", "read_file", json!({"path": "info.txt"})),
        MockReply::text("Found ZEBRA-99."),
        // Chat A Turn 2
        MockReply::text("Still remember ZEBRA-99."),
        // Chat B Turn 1 (evicts Chat A from slot 0)
        MockReply::text("Chat B reply."),
        // Chat A Turn 3 (restores Chat A snapshot into slot 0!)
        MockReply::text("ZEBRA-99 from turn 1."),
    ]);

    run_turn(&env, &cid_a, "Read info.txt.").await;
    run_turn(&env, &cid_a, "Keep that in mind.").await;
    run_turn(&env, &cid_b, "Unrelated Chat B prompt.").await;
    run_turn(&env, &cid_a, "Repeat the code from turn 1.").await;

    let steps = mock.slot0_steps();
    assert_eq!(steps.len(), 5);
    let events = mock.slot_events();
    let restored_a = events.iter().any(|e| {
        matches!(
            e,
            SlotEvent::Restore { filename, ok: true, .. } if filename.contains(&cid_a)
        )
    });
    assert!(
        restored_a,
        "returning to Chat A must restore its saved Tier-2 conversation slot snapshot: {events:?}"
    );
    // Chat A Turn 3 (steps[4]) must preserve 100% of Chat A Turn 2 (steps[2]) KV!
    KvAssertions::assert_strict_continuation(
        &steps[2],
        &steps[4],
        "kv_06 ChatA Turn2 -> ChatA Turn3 after ChatB eviction",
    );
}

/// 7. Final forced-answer step (`P0-3`): keeps `tools` intact and sends
///    `tool_choice: "none"` so Step 2 hits 100% of Step 1's KV prefix.
#[tokio::test]
async fn kv_07_final_forced_step_preserves_tools_with_tool_choice_none() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let prev_max = std::env::var("AGY_MAX_TURN_STEPS").ok();
    std::env::set_var("AGY_MAX_TURN_STEPS", "2");

    let ws = env.dir.path().join("workspace");
    let cid = create_conv(&env, "MaxStep KV", ws.to_str().unwrap(), "");
    mock.push_replies([
        MockReply::tool_call("tc_ls", "list_directory", json!({"path": "."})),
        MockReply::text("Final summary with tools disabled via tool_choice=none."),
    ]);

    run_turn(&env, &cid, "Inspect directory.").await;

    match prev_max {
        Some(v) => std::env::set_var("AGY_MAX_TURN_STEPS", v),
        None => std::env::remove_var("AGY_MAX_TURN_STEPS"),
    }

    let steps = mock.slot0_steps();
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].tool_choice.as_deref(), Some("auto"));
    assert_eq!(steps[1].tool_choice.as_deref(), Some("none"));
    assert_eq!(steps[0].tools_sha, steps[1].tools_sha);
    KvAssertions::assert_strict_continuation(&steps[0], &steps[1], "kv_07 P0-3 final step");
}

/// 8. Repeated tool errors & `ToolLoopBreaker` warning/block preserve 100% of KV.
#[tokio::test]
async fn kv_08_error_recovery_and_tool_loop_breaker_preserve_kv() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let ws = env.dir.path().join("workspace");
    std::fs::write(ws.join("target.rs"), "fn main() {}\n").unwrap();
    let cid = create_conv(&env, "LoopBreaker KV", ws.to_str().unwrap(), "");

    let bad_edit = json!({
        "path": "target.rs",
        "Target": "NONEXISTENT_TOKEN_XYZ",
        "Replacement": "fn patched() {}"
    });
    mock.push_replies([
        MockReply::tool_call("e1", "edit_file", bad_edit.clone()),
        MockReply::tool_call("e2", "edit_file", bad_edit.clone()),
        MockReply::tool_call("e3", "edit_file", bad_edit.clone()),
        MockReply::tool_call("e4", "edit_file", bad_edit), // blocked by circuit breaker!
        MockReply::text("Edit target did not match; stopping cleanly."),
    ]);

    run_turn(&env, &cid, "Patch target.rs.").await;

    let steps = mock.slot0_steps();
    assert_eq!(steps.len(), 5);
    for w in steps.windows(2) {
        KvAssertions::assert_strict_continuation(
            &w[0],
            &w[1],
            &format!("kv_08 error-retry seq {} -> {}", w[0].seq, w[1].seq),
        );
    }
}

/// 9. Thinking-loop detection is permanently disabled (v5.26.0): a repeated
///    reasoning stream no longer appends a LOOP_RESTART_NOTICE, and the
///    following step still strictly continues the KV prefix.
#[tokio::test]
async fn kv_09_thinking_loop_recovery_preserves_kv() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let ws = env.dir.path().join("workspace");
    let cid = create_conv(&env, "LoopDetect KV", ws.to_str().unwrap(), "");

    // Repeat the same reasoning sentence enough times that it WOULD have tripped
    // the thinking loop detector; detection is disabled (v5.26.0), so Step 2
    // must NOT receive a LOOP_RESTART_NOTICE and must still continue the KV
    // prefix cleanly.
    let loop_thought = "Let me think carefully about the exact next step here. ".repeat(24);
    mock.push_replies([
        MockReply::ToolCalls {
            calls: vec![(
                "tc_loop".to_string(),
                "list_directory".to_string(),
                json!({"path": "."}),
            )],
            content: None,
            reasoning: Some(loop_thought),
        },
        MockReply::text("Recovered cleanly and answered directly."),
    ]);

    run_turn(&env, &cid, "Inspect workspace and summarize.").await;

    let steps = mock.slot0_steps();
    assert_eq!(steps.len(), 2, "expected 2 steps");
    let saw_notice = steps[1].messages.iter().any(|m| {
        m["content"]
            .as_str()
            .is_some_and(|c| c.contains("<agy_harness_notice>") && c.contains("LOOP"))
    });
    assert!(
        !saw_notice,
        "Loop detection is disabled (v5.26.0): Step 2 must NOT receive a loop-recovery notice"
    );
    KvAssertions::assert_strict_continuation(&steps[0], &steps[1], "kv_09 loop recovery");
}

/// 10. Compaction (`COMPACT_MARKER`) keeps `messages[0] + tools` 100% aligned
///     with golden slot 0 AND subsequent post-compaction steps grow monotonically.
#[tokio::test]
async fn kv_10_compaction_preserves_golden_prefix_and_grows_cleanly() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let ws = env.dir.path().join("workspace");
    let cid = create_conv(&env, "Compact KV", ws.to_str().unwrap(), "");

    mock.push_replies([
        MockReply::text("Turn 1: recorded requirement use Postgres."),
        MockReply::text("Turn 2: recorded requirement keep TTL 3600s."),
        // Manual compaction turn (`COMPACT_MARKER` triggers compaction + reply):
        MockReply::tool_call("tc_c1", "list_directory", json!({"path": "."})),
        MockReply::text("Post-compaction step 2 complete."),
        // Next turn after compaction -> warm continuation
        MockReply::text("Post-compaction Turn 4 warm continuation."),
    ]);

    run_turn(&env, &cid, "Use Postgres for persistence.").await;
    run_turn(&env, &cid, "Keep session TTL at 3600s.").await;
    run_turn(
        &env,
        &cid,
        &format!("{COMPACT_MARKER} List files and continue."),
    )
    .await;
    run_turn(&env, &cid, "Confirm active constraints.").await;

    let bakes = mock.golden_bakes();
    let steps = mock.slot0_steps();
    assert!(
        steps.len() >= 5,
        "expected >=5 steps across pre/post compaction, got {}",
        steps.len()
    );
    // Every single step before AND after compaction must preserve golden sys_sha + tools_sha!
    for s in &steps {
        assert_eq!(
            s.sys_sha, bakes[0].sys_sha,
            "compaction mutated messages[0]!"
        );
        assert_eq!(s.tools_sha, bakes[0].tools_sha, "compaction mutated tools!");
    }
    // The last two post-compaction steps must strictly continue each other's KV prefix!
    let n = steps.len();
    KvAssertions::assert_strict_continuation(
        &steps[n - 2],
        &steps[n - 1],
        "kv_10 post-compaction warm continuation",
    );
}

/// 11. Queued steer follow-up mid-turn: user queues a second prompt while Step 1's
///     tool runs -> appended cleanly without duplication and 100% KV reuse.
#[tokio::test]
async fn kv_11_queued_steer_followup_no_duplicate_and_kv_preserved() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let ws = env.dir.path().join("workspace");
    let cid = create_conv(&env, "Steer KV", ws.to_str().unwrap(), "");

    mock.push_replies([
        // Step 1 sleeps 0.4s inside run_command so we can queue a steer prompt while it runs!
        MockReply::tool_call(
            "tc_wait",
            "run_command",
            json!({"CommandLine": "sleep 0.4 && echo STEP1_DONE"}),
        ),
        MockReply::text("Handled both step 1 and your queued steer instruction."),
    ]);

    let (_q, handle) = env.manager.start_or_queue(&cid, "Run the initial check.");
    tokio::time::sleep(Duration::from_millis(120)).await;
    let (queued, _) = env
        .manager
        .start_or_queue(&cid, "Also mention whether tests passed.");
    assert!(
        queued,
        "second prompt while tool running must queue as steer"
    );

    if let Some(h) = handle {
        h.await.expect("turn join");
    }

    let steps = mock.slot0_steps();
    assert!(
        steps.len() >= 2,
        "expected >=2 steps with steer, got {}",
        steps.len()
    );
    for w in steps.windows(2) {
        KvAssertions::assert_strict_continuation(
            &w[0],
            &w[1],
            &format!("kv_11 steer seq {} -> {}", w[0].seq, w[1].seq),
        );
    }
    // Ensure the queued steer text is NOT duplicated in the final step's messages.
    let steer_occurrences = steps
        .last()
        .unwrap()
        .messages
        .iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("Also mention whether tests passed."))
        })
        .count();
    assert_eq!(
        steer_occurrences, 1,
        "queued steer prompt must appear exactly once without duplication"
    );
}

/// 12. Subagent isolation: spawning `invoke_subagent` runs unpinned (`id_slot: None`),
///     never touches slot 0, and parent Step 2 keeps 100% of slot 0 KV intact!
#[tokio::test]
async fn kv_12_subagent_does_not_stomp_parent_slot_zero_kv() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);
    env.db
        .set_setting("native_subagents_enabled", &json!(true))
        .unwrap();
    env.db
        .set_setting("subagents_max_parallel", &json!(2))
        .unwrap();
    agy_local_web::config::invalidate_config_cache();

    let ws = env.dir.path().join("workspace");
    let cid = create_conv(&env, "Subagent KV", ws.to_str().unwrap(), "");

    mock.push_replies([
        MockReply::tool_call(
            "tc_sub",
            "invoke_subagent",
            json!({
                "Role": "Quick Auditor",
                "Prompt": "Summarize status in one line.",
                "ReadOnly": true
            }),
        ),
        MockReply::text("Synthesized subagent result cleanly."),
    ]);
    mock.push_subagent_replies([MockReply::text("Subagent audit report: all clear.")]);

    run_turn(&env, &cid, "Delegate a quick read-only audit.").await;

    let sub_steps = mock.unpinned_steps();
    assert!(
        !sub_steps.is_empty(),
        "subagent must run unpinned (id_slot omitted) so it never stomps parent slot 0"
    );
    let parent_steps = mock.slot0_steps();
    assert_eq!(parent_steps.len(), 2);
    KvAssertions::assert_strict_continuation(
        &parent_steps[0],
        &parent_steps[1],
        "kv_12 parent Step1 -> Step2 across subagent execution",
    );
}

/// 13. `ask_user` pause & user response resume preserves 100% of Step 1's KV prefix.
#[tokio::test]
async fn kv_13_ask_user_pause_and_resume_preserves_kv() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let ws = env.dir.path().join("workspace");
    let cid = create_conv(&env, "AskUser KV", ws.to_str().unwrap(), "");

    mock.push_replies([
        MockReply::tool_call(
            "tc_ask",
            "ask_user",
            json!({
                "title": "Environment",
                "questions": [{
                    "question": "Target environment?",
                    "options": ["staging", "prod"]
                }]
            }),
        ),
        MockReply::text("Proceeding with staging as selected."),
    ]);

    let (_q, handle) = env.manager.start_or_queue(&cid, "Deploy the service.");

    let mut qid = None;
    for _ in 0..80 {
        let pending = env.manager.list_pending_questions(&cid);
        if let Some(first) = pending.first() {
            qid = first["question_id"].as_str().map(str::to_string);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let qid = qid.expect("ask_user must register pending question");
    assert!(env
        .manager
        .resolve_question(&qid, Some(json!({"answers": ["staging"]}))));

    if let Some(h) = handle {
        h.await.expect("turn join");
    }

    let steps = mock.slot0_steps();
    assert_eq!(steps.len(), 2);
    KvAssertions::assert_strict_continuation(&steps[0], &steps[1], "kv_13 ask_user resume");
}

/// 14. Background command wait (`wait_active_bg_commands`): spawning an async shell
///     command and letting the harness wait/resume preserves 100% of KV prefix.
#[tokio::test]
async fn kv_14_background_command_wait_preserves_kv() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let ws = env.dir.path().join("workspace");
    let cid = create_conv(&env, "BgCmd KV", ws.to_str().unwrap(), "");

    mock.push_replies([
        MockReply::tool_call(
            "tc_bg",
            "run_command",
            json!({"CommandLine": "sleep 0.5 && echo BG_OK_77", "WaitMsBeforeAsync": 150}),
        ),
        // Premature conclude -> harness waits for bg cmd and resumes Step 3!
        MockReply::text("Started command."),
        MockReply::text("Confirmed BG_OK_77 completed cleanly."),
    ]);

    run_turn(
        &env,
        &cid,
        "Run a quick background check and confirm output.",
    )
    .await;

    let steps = mock.slot0_steps();
    assert!(
        steps.len() >= 3,
        "expected >=3 steps (launch, premature stop, post-bg resume), got {}",
        steps.len()
    );
    for w in steps.windows(2) {
        KvAssertions::assert_strict_continuation(
            &w[0],
            &w[1],
            &format!("kv_14 bg-wait seq {} -> {}", w[0].seq, w[1].seq),
        );
    }
}

/// 15. Enabled HTTP MCP server with unsorted custom tool names (including
///     `find_symbol`): golden bake discovers MCP tools and Turn 1 matches golden
///     slot 0 100% byte-for-byte with canonically sorted built-in + MCP tools
///     (`[KV-BUG-1]` + `[KV-BUG-4]`).
#[tokio::test]
async fn kv_15_mcp_tools_enabled_golden_bake_matches_runtime() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let mcp_url = start_mock_mcp_http(vec!["zebra_lookup", "find_symbol", "alpha_lookup"]).await;
    let servers = json!([{
        "id": "custom_intel",
        "name": "Custom Code Intel",
        "transport": "http",
        "url": mcp_url,
        "enabled": true
    }]);
    env.db.set_setting("mcp_servers", &servers).unwrap();
    agy_local_web::config::invalidate_config_cache();

    let ws = env.dir.path().join("workspace");
    let cid = create_conv(&env, "MCP KV", ws.to_str().unwrap(), "");
    mock.push_replies([
        MockReply::tool_call("tc_mcp", "alpha_lookup", json!({"query": "status"})),
        MockReply::text("MCP lookup complete."),
    ]);

    run_turn(&env, &cid, "Use alpha_lookup to check status.").await;

    let bakes = mock.golden_bakes();
    assert_eq!(bakes.len(), 1);
    let steps = mock.slot0_steps();
    assert_eq!(steps.len(), 2);
    // Both bake and runtime must include the 3 MCP tools in identical sorted order.
    assert_eq!(bakes[0].tools_count, steps[0].tools_count);
    KvAssertions::assert_golden_hit(&bakes[0], &steps[0], "kv_15 MCP Turn1");
    KvAssertions::assert_strict_continuation(&steps[0], &steps[1], "kv_15 MCP Step1->Step2");
}

/// 16. Repeated golden bake idempotency & explicit `bake_golden_slot` followed by
///     multi-turn conversation: zero redundant re-bakes and 100% prefix match.
#[tokio::test]
async fn kv_16_explicit_golden_bake_idempotent_across_turns() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    let mock = MockLlamaServer::start().await;
    mock.configure_db(&env.db);

    let bake_res = llama_slots::bake_golden_slot(&env.db, &env.manager.http).await;
    assert_eq!(
        bake_res["ok"].as_bool(),
        Some(true),
        "bake failed: {bake_res}"
    );
    assert_eq!(mock.golden_bakes().len(), 1);

    let ws = env.dir.path().join("workspace");
    let cid = create_conv(&env, "New Chat", ws.to_str().unwrap(), "");
    mock.push_replies([MockReply::text("Turn 1."), MockReply::text("Turn 2.")]);

    run_turn(&env, &cid, "Hello.").await;
    run_turn(&env, &cid, "Follow-up.").await;

    assert_eq!(
        mock.golden_bakes().len(),
        1,
        "Turn 1 must reuse existing golden slot without re-baking"
    );
    let bakes = mock.golden_bakes();
    let steps = mock.slot0_steps();
    assert_eq!(steps.len(), 2);
    KvAssertions::assert_golden_hit(&bakes[0], &steps[0], "kv_16 pre-baked Turn1");
    KvAssertions::assert_strict_continuation(&steps[0], &steps[1], "kv_16 Turn1->Turn2");
}

// ===========================================================================
// REAL `llama.cpp` TEST-SERVER MODE (opt-in via `AGY_KV_TEST_LLAMA_URL`)
//
// Run against a dedicated testing llama-server with:
//   AGY_KV_TEST_LLAMA_URL=http://host:port/v1 \
//   AGY_KV_TEST_LLAMA_MODEL=<model> \
//   AGY_KV_TEST_LLAMA_API_KEY=<optional> \
//   cargo nextest run --locked --test test_kv_prefix_invariance -- --ignored
// ===========================================================================

#[tokio::test]
#[ignore = "requires dedicated live llama.cpp server via AGY_KV_TEST_LLAMA_URL"]
async fn kv_live_real_llama_server_full_matrix() {
    let cfg = LiveLlamaConfig::from_env()
        .expect("set AGY_KV_TEST_LLAMA_URL (e.g. http://127.0.0.1:1234/v1) to run live KV suite");

    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();
    env.db
        .set_setting(
            "llm_connection",
            &json!({
                "type": "llama_cpp",
                "base_url": cfg.base_url,
                "api_key": cfg.api_key,
                "model": cfg.model,
            }),
        )
        .unwrap();
    env.db
        .set_setting("llama_slot_caching", &json!(true))
        .unwrap();
    env.db
        .set_setting("llama_golden_prefill", &json!(true))
        .unwrap();
    env.db
        .set_setting("llama_golden_blocking", &json!(true))
        .unwrap();
    agy_local_web::config::invalidate_config_cache();

    let ws_a = env.dir.path().join("ws_a");
    let ws_b = env.dir.path().join("ws_b");
    std::fs::create_dir_all(&ws_a).unwrap();
    std::fs::create_dir_all(&ws_b).unwrap();
    std::fs::write(ws_a.join("sample.txt"), "kv-probe-token=FALCON-42\n").unwrap();

    // Helper: create conversation & run one turn, returning last (prompt_tokens, cache_n)
    let make_live_conv = |title: &str, ws: &str, persona_id: &str| -> String {
        env.db
            .create_conversation(
                title,
                ws,
                "auto",
                "auto",
                &cfg.model,
                persona_id,
                false,
                true,
                false,
                false,
                &[],
                "low",
            )
            .expect("create live conv")["id"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let run_and_measure = |cid: String, prompt: &'static str| {
        let mgr = env.manager.clone();
        let db = env.db.clone();
        async move {
            let (_q, handle) = mgr.start_or_queue(&cid, prompt);
            if let Some(h) = handle {
                h.await.expect("live turn join");
            }
            let msgs = db.get_messages(&cid);
            let last = msgs.last().expect("assistant reply persisted");
            let usage: Value = last["usage"].clone();
            let pt = usage["prompt_tokens"].as_i64().unwrap_or(0);
            let cn = usage["cache_n"].as_i64().unwrap_or(0);
            (pt, cn)
        }
    };

    // 1. Chat A Turn 1 (real tool call) -> golden slot 0 hit >= 90%
    let cid_a = make_live_conv("New Chat", ws_a.to_str().unwrap(), "");
    let (a1_pt, a1_cn) = run_and_measure(
        cid_a.clone(),
        "Read sample.txt and state the token value in one short sentence.",
    )
    .await;
    assert!(a1_pt > 500, "unexpectedly small prompt_tokens={a1_pt}");
    let a1_hit = 100.0 * (a1_cn as f64) / (a1_pt as f64);
    eprintln!("[live-kv] ChatA-Turn1: cache_n={a1_cn}/{a1_pt} ({a1_hit:.1}%)");
    assert!(
        a1_hit >= 90.0,
        "Live Chat A Turn 1 missed golden slot 0: cache_n={a1_cn}/{a1_pt} ({a1_hit:.1}%)"
    );

    // 2. Chat A Turn 2 (warm continuation) -> >= 95% hit
    let (a2_pt, a2_cn) =
        run_and_measure(cid_a.clone(), "Repeat only the numeric part of that token.").await;
    let a2_hit = 100.0 * (a2_cn as f64) / (a2_pt.max(1) as f64);
    eprintln!("[live-kv] ChatA-Turn2: cache_n={a2_cn}/{a2_pt} ({a2_hit:.1}%)");
    assert!(
        a2_hit >= 95.0,
        "Live Chat A Turn 2 broke warm continuation KV: cache_n={a2_cn}/{a2_pt} ({a2_hit:.1}%)"
    );
    let has_conv_snap_a = env
        .db
        .kv_snapshot_get(&format!("llama_conv_slot:{cid_a}"))
        .is_some();

    // 3. Fresh Chat B (different workspace + custom persona + resume_note) -> >= 90% golden hit
    let persona = env
        .db
        .create_persona("BriefLive", "Reply in one short sentence.")
        .unwrap();
    let cid_b = make_live_conv(
        "New Chat",
        ws_b.to_str().unwrap(),
        persona["id"].as_str().unwrap(),
    );
    env.db
        .agent_note_set(&cid_b, "Session note: prefer HTTP/2 terminology.")
        .unwrap();
    let (b1_pt, b1_cn) = run_and_measure(
        cid_b.clone(),
        "What is the HTTP status code for Too Many Requests?",
    )
    .await;
    let b1_hit = 100.0 * (b1_cn as f64) / (b1_pt.max(1) as f64);
    eprintln!("[live-kv] ChatB-Turn1: cache_n={b1_cn}/{b1_pt} ({b1_hit:.1}%)");
    assert!(
        b1_hit >= 90.0,
        "Live Chat B Turn 1 missed golden slot 0: cache_n={b1_cn}/{b1_pt} ({b1_hit:.1}%)"
    );

    // 4. Return to Chat A Turn 3 (Tier-2 conversation slot restore when server
    //    persisted a snapshot; otherwise golden slot 0 fallback >= 90%).
    let (a3_pt, a3_cn) = run_and_measure(cid_a, "What filename did you read in turn 1?").await;
    let a3_hit = 100.0 * (a3_cn as f64) / (a3_pt.max(1) as f64);
    eprintln!(
        "[live-kv] ChatA-Turn3 (has_conv_snap={has_conv_snap_a}): cache_n={a3_cn}/{a3_pt} ({a3_hit:.1}%)"
    );
    let min_a3 = if has_conv_snap_a { 95.0 } else { 90.0 };
    assert!(
        a3_hit >= min_a3,
        "Live Chat A Turn 3 missed expected KV threshold ({min_a3:.0}%): cache_n={a3_cn}/{a3_pt} ({a3_hit:.1}%)"
    );
}
