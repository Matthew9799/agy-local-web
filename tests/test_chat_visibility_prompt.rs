//! v5.2.4: the `<chat_visibility>` prompt contract — mid-task turns stay
//! silent in chat and the model emits its ONE user-facing response only on
//! the final turn, while ordinary conversational questions stay exempt.

mod common;

use agy_local_web::agent::AgentManager;
use agy_local_web::db::Database;
use std::sync::Arc;

fn open_mgr() -> (tempfile::TempDir, Arc<AgentManager>) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    std::env::set_var("AGY_SHARED_SKILLS_DIR", dir.path().join("shared_skills"));
    let db = Arc::new(Database::open(&dir.path().join("prompt.db")).expect("open db"));
    let mgr = AgentManager::new(db.clone());
    (dir, Arc::new(mgr))
}

fn conv_json(db: &Database) -> serde_json::Value {
    db.create_conversation("Prompt contract", "/tmp", "auto", "auto", "m", "", false, true, false, false, &[], "medium")
        .expect("create conversation")
}

#[test]
fn test_chat_visibility_block_present_in_main_prompt() {
    let (_dir, mgr) = open_mgr();
    let conv = conv_json(&mgr.db);
    let cid = conv["id"].as_str().unwrap();
    let prompt = mgr.build_system_prompt(cid, &conv, "/tmp", false, "");

    assert!(
        prompt.contains("<chat_visibility>"),
        "main prompt must carry the <chat_visibility> block"
    );
    assert!(
        prompt.contains("stay SILENT in the chat"),
        "chat_visibility must mandate mid-task chat silence"
    );
    assert!(
        prompt.contains("Emit your ONE user-facing chat response only on the FINAL turn"),
        "chat_visibility must defer the user-facing response to the final turn"
    );
    assert!(
        prompt.contains("wasted compute"),
        "chat_visibility must frame mid-task chat as wasted compute"
    );
    // v5.3.4: the strengthened contract — explicit FINAL-turn gating.
    assert!(
        prompt.contains("after the LAST tool result"),
        "chat_visibility must pin the final response to after the last tool result"
    );
    assert!(
        prompt.contains("contract violation"),
        "chat_visibility must make text-only mid-task replies an explicit violation"
    );
    assert!(
        prompt.contains("redundant overhead"),
        "chat_visibility must explain the app streams progress live (mid-task chat is redundant)"
    );
    // v5.4.3: explicit zero-prose on tool-calling steps, no misleading UI-hiding claim,
    // and <conversation_title> deferred to final user-facing response only.
    assert!(
        prompt.contains("emit ZERO assistant text"),
        "chat_visibility must explicitly ban assistant text alongside tool calls"
    );
    assert!(
        !prompt.contains("Mid-task chat is NEVER shown to the user"),
        "chat_visibility must not claim UI hides mid-task messages"
    );
    assert!(
        prompt.contains("On the very first line of your FINAL user-facing response ONLY"),
        "conversation_title must defer [[CHAT_TITLE]] to the final user-facing response"
    );
    assert!(
        prompt.contains("Do NOT emit `[[CHAT_TITLE: ...]]` during intermediate tool-calling steps"),
        "conversation_title must forbid emitting CHAT_TITLE before/alongside tool calls"
    );
    // The block must be well-formed (opened AND closed).
    assert!(prompt.contains("</chat_visibility>"), "chat_visibility block must be closed");
    // Existing behavioural blocks must survive the insertion.
    assert!(prompt.contains("<epistemic_hygiene>"), "epistemic_hygiene must remain");
    assert!(prompt.contains("<parallel_execution>"), "main prompt must include <parallel_execution> guidance");
    assert!(prompt.contains("WaitMsBeforeAsync"), "parallel_execution must guide non-blocking background commands");
    assert!(prompt.contains("<plan_guidance>"), "plan_guidance must remain");
    assert!(prompt.contains("ask_user"), "chat_visibility must reference ask_user for in-turn clarification");
    assert!(prompt.contains("<file_sharing>"), "main prompt must include <file_sharing> guidance");
    assert!(prompt.contains("share_file"), "main prompt must teach the agent about share_file");
    assert!(prompt.contains("emailer"), "file_sharing must prefer share_file over emailer MCP");
    assert!(prompt.contains("[[PLAN:"), "plan_guidance must forbid inline [[PLAN: ...]] prose tags");
    assert!(prompt.contains("<section_formatting>"), "section_formatting must remain");
    assert!(prompt.contains("<conversation_title>"), "conversation_title must remain");
}

#[test]
fn test_chat_visibility_present_for_subagents_too() {
    let (_dir, mgr) = open_mgr();
    let conv = conv_json(&mgr.db);
    let cid = conv["id"].as_str().unwrap();
    // Subagent runs use the same builder with a role; the silence contract
    // must apply there as well (their transcript is parent-facing bookkeeping).
    let prompt = mgr.build_system_prompt(cid, &conv, "/tmp", false, "Backend Auditor");
    assert!(
        prompt.contains("<chat_visibility>"),
        "subagent prompt must also carry the <chat_visibility> block"
    );
    assert!(prompt.contains("Backend Auditor"), "subagent role must still be injected");
    assert!(
        prompt.contains("structured report"),
        "subagent prompt must instruct returning a concise structured report"
    );

    // When native subagents are enabled (even if background API toggle subagents_enabled is false!),
    // main prompt must carry <subagent_orchestration> guidance and orchestrator-only mode must strip direct tools.
    mgr.db.set_setting("subagents_enabled", &serde_json::json!(false)).unwrap();
    mgr.db.set_setting("native_subagents_enabled", &serde_json::json!(true)).unwrap();
    mgr.db.set_setting("subagents_orchestrator_only", &serde_json::json!(true)).unwrap();
    let orch_prompt = mgr.build_system_prompt(cid, &conv, "/tmp", false, "");
    assert!(
        orch_prompt.contains("<subagent_orchestration>"),
        "main prompt must carry <subagent_orchestration> when native_subagents_enabled is true"
    );
    assert!(orch_prompt.contains("invoke_subagent"));
    assert!(
        orch_prompt.contains("ORCHESTRATOR-ONLY MODE IS ACTIVE"),
        "orchestrator-only directive must appear when subagents_orchestrator_only is true"
    );

    let orch_tools = agy_local_web::tools::builtin_tool_schemas(false, true, true, true, &[]);
    let names: Vec<&str> = orch_tools
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"invoke_subagent"), "orchestrator-only must expose invoke_subagent: {names:?}");
    assert!(names.contains(&"update_steps"), "orchestrator-only must keep update_steps: {names:?}");
    assert!(names.contains(&"share_file"), "orchestrator-only must keep share_file: {names:?}");
    assert!(!names.contains(&"read_file"), "orchestrator-only must strip read_file: {names:?}");
    assert!(!names.contains(&"run_command"), "orchestrator-only must strip run_command: {names:?}");
}