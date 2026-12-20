//! v5.2.4: the `<chat_visibility>` prompt contract — mid-task turns stay
//! silent in chat and the model emits its ONE user-facing response only on
//! the final turn, while ordinary conversational questions stay exempt.

mod common;

use agy_local_web::agent::AgentManager;

// NOTE: this suite intentionally does NOT construct `common::TestEnv`, so it
// is exempt from the whole-suite `ENV_LOCK` serialization that lets cargo
// test run test binaries concurrently in CI. The tests below only mutate
// `AGY_SHARED_SKILLS_DIR` (per-tempdir) and take the narrow `ENV_TEST_LOCK`
// instead — see tests/common/mod.rs for the lock-ordering contract.
use agy_local_web::db::Database;
use std::sync::Arc;

fn open_mgr() -> (tempfile::TempDir, Arc<AgentManager>) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    // Serialize against TestEnv::new in other concurrently-running test
    // binaries, which re-points the same key process-wide (see
    // tests/common/mod.rs for the lock-ordering contract).
    let _guard = common::ENV_TEST_LOCK.blocking_lock();
    std::env::set_var("AGY_SHARED_SKILLS_DIR", dir.path().join("shared_skills"));
    let pg_url = common::test_pg_url();
    let sc = common::new_test_schema_name("chat_vis");
    let db = Arc::new(
        Database::open_pg(&pg_url, Some(&sc), &dir.path().join("prompt")).expect("open db"),
    );
    let mgr = Arc::new(AgentManager::new(db.clone()));
    (dir, mgr)
}

fn conv_json(db: &Database) -> serde_json::Value {
    db.create_conversation(
        "Prompt contract",
        "/tmp",
        "auto",
        "auto",
        "m",
        "",
        false,
        true,
        false,
        false,
        &[],
        "medium",
    )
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
        prompt.contains("brief step header"),
        "chat_visibility must allow a brief step header as the only mid-task text"
    );
    assert!(
        !prompt.contains("contract violation"),
        "chat_visibility must not call mid-task prose a contract violation (headers allowed)"
    );
    assert!(
        prompt.contains("silent turn is not a broken turn"),
        "chat_visibility must reassure that silent turns are valid"
    );
    assert!(
        prompt.contains("Default to emitting ZERO assistant text"),
        "chat_visibility must default to zero assistant text alongside tool calls"
    );
    assert!(
        prompt.contains("<reasoning_effort>medium:"),
        "default reasoning level must emit an explicit <reasoning_effort>medium block"
    );
    assert!(
        prompt.contains("pass the `steps` array form"),
        "plan_guidance must teach the steps-array form for full-card replacement"
    );
    assert!(
        prompt.contains("do NOT replace the card"),
        "plan_guidance must correct the index-less operations claim"
    );
    assert!(
        prompt.contains("Update skipped: missing index (1-based)"),
        "plan_guidance must name the runtime skip note for index-less operations"
    );
    assert!(
        prompt.contains("see <plan_guidance> for the execution-order contract"),
        "parallel_execution must defer to plan_guidance instead of duplicating the rule"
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
        prompt.contains("redundant overhead"),
        "chat_visibility must explain the app streams progress live (mid-task chat is redundant)"
    );
    // v5.4.9: inline [[CHAT_TITLE]] tags are banned permanently (titles are generated out-of-band via JSON).
    assert!(
        prompt.contains("Default to emitting ZERO assistant text"),
        "chat_visibility must default to zero assistant text alongside tool calls"
    );
    assert!(
        !prompt.contains("Mid-task chat is NEVER shown to the user"),
        "chat_visibility must not claim UI hides mid-task messages"
    );
    assert!(
        prompt.contains("<output_hygiene>"),
        "main prompt must carry <output_hygiene> banning inline [[CHAT_TITLE]] tags"
    );
    assert!(
        !prompt.contains("<conversation_title>"),
        "main prompt must no longer ask the model to emit inline [[CHAT_TITLE]] tags"
    );
    // The block must be well-formed (opened AND closed).
    assert!(
        prompt.contains("</chat_visibility>"),
        "chat_visibility block must be closed"
    );
    // Existing behavioural blocks must survive the insertion.
    assert!(
        prompt.contains("<epistemic_hygiene>"),
        "epistemic_hygiene must remain"
    );
    assert!(
        prompt.contains("<parallel_execution>"),
        "main prompt must include <parallel_execution> guidance"
    );
    assert!(
        prompt.contains("WaitMsBeforeAsync"),
        "parallel_execution must guide non-blocking background commands"
    );
    assert!(
        prompt.contains("<plan_guidance>"),
        "plan_guidance must remain"
    );
    assert!(
        prompt.contains("ask_user"),
        "chat_visibility must reference ask_user for in-turn clarification"
    );
    assert!(
        prompt.contains("<file_sharing>"),
        "main prompt must include <file_sharing> guidance"
    );
    assert!(
        prompt.contains("share_file"),
        "main prompt must teach the agent about share_file"
    );
    assert!(
        prompt.contains("emailer"),
        "file_sharing must prefer share_file over emailer MCP"
    );
    assert!(
        prompt.contains("[[PLAN:"),
        "plan_guidance must forbid inline [[PLAN: ...]] prose tags"
    );
    assert!(
        prompt.contains("<section_formatting>"),
        "section_formatting must remain"
    );
    assert!(
        prompt.contains("</output_hygiene>"),
        "output_hygiene must be closed"
    );
    // v5.5.1: all file CRUD must go through the dedicated file tools so the UI's
    // file-change tracking sees every edit.
    assert!(
        prompt.contains("<file_crud_policy>"),
        "main prompt must carry <file_crud_policy> routing file CRUD through dedicated tools"
    );
    assert!(
        prompt.contains("NEVER shell commands"),
        "file_crud_policy must ban shell-based file CRUD"
    );
    assert!(
        prompt.contains("invisible to it"),
        "file_crud_policy must explain shell edits are invisible to the UI"
    );
    assert!(
        prompt.contains("</file_crud_policy>"),
        "file_crud_policy block must be closed"
    );
    // v5.5.3: runtime enforcement is surfaced in the prompt so the model knows
    // shell CRUD is rejected and must fall back to the dedicated tools.
    assert!(
        prompt.contains("ENFORCES this at runtime"),
        "file_crud_policy must state run_command rejects shell CRUD at runtime"
    );
    assert!(
        prompt.contains("delete_file` (files and directories with Recursive: true)"),
        "file_crud_policy must document recursive directory deletion via delete_file"
    );
    // v5.5.2: plan-card execution-order hardening — the card order is the mandated
    // execution order; work for a `pending` step may never begin while an earlier
    // step is open; parallelism is scoped within the active step; compaction/resume
    // requires a get_steps re-anchor as the first tool call.
    assert!(
        prompt.contains("the task card IS the mandated execution order"),
        "plan_guidance must declare card row order as the mandated execution order"
    );
    assert!(
        prompt.contains(
            "never start work belonging to any `pending` step while an earlier step is not `done`"
        ),
        "plan_guidance must carry the unconditional ordering invariant"
    );
    assert!(
        prompt.contains("Never reorder execution implicitly"),
        "plan_guidance must require explicit card updates before reordering work"
    );
    assert!(
        prompt.contains("FIRST tool call must be `get_steps`"),
        "plan_guidance must mandate get_steps as the first call after compaction/resume"
    );
    assert!(
        prompt.contains("Parallelism applies only WITHIN the current `in_progress` step"),
        "parallel_execution must scope parallelism to the active plan step"
    );
    assert!(
        prompt.contains("step order takes precedence over parallelism"),
        "parallel_execution must subordinate parallelism to plan order"
    );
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
    assert!(
        prompt.contains("Backend Auditor"),
        "subagent role must still be injected"
    );
    assert!(
        prompt.contains("structured report"),
        "subagent prompt must instruct returning a concise structured report"
    );

    // Default when native subagents are enabled must be hybrid mode (orchestrator_only == false):
    // direct tools remain available and prompt enforces the applicability gate.
    assert!(
        !prompt.contains("invoke_subagent"),
        "disabled subagents must not nudge invoke_subagent in parallel_execution"
    );
    assert!(
        !mgr.orchestrator_only_enabled(),
        "orchestrator_only must default to false"
    );

    mgr.db
        .set_setting("subagents_enabled", &serde_json::json!(false))
        .unwrap();
    mgr.db
        .set_setting("native_subagents_enabled", &serde_json::json!(true))
        .unwrap();
    mgr.db
        .set_setting("subagents_max_parallel", &serde_json::json!(4))
        .unwrap();

    let hybrid_prompt = mgr.build_system_prompt(cid, &conv, "/tmp", false, "");
    assert!(hybrid_prompt.contains("<subagent_orchestration>"));
    assert!(!hybrid_prompt.contains("ORCHESTRATOR-ONLY MODE IS ACTIVE"));
    assert!(
        hybrid_prompt.contains("Applicability gate"),
        "hybrid prompt must include subagent applicability gate"
    );
    assert!(
        hybrid_prompt.contains("Do NOT spawn subagents merely because a task has multiple steps"),
        "hybrid prompt must clarify multi-step sequential work stays direct"
    );
    assert!(
        hybrid_prompt.contains("even if the user's ask sounds simple"),
        "hybrid prompt must clarify simple multi-target/noisy tasks still qualify"
    );
    let hybrid_tools = agy_local_web::tools::builtin_tool_schemas(false, true, true, false, &[]);
    let hybrid_names: Vec<&str> = hybrid_tools
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(
        hybrid_names.contains(&"read_file")
            && hybrid_names.contains(&"edit_file")
            && hybrid_names.contains(&"run_command")
    );
    assert!(hybrid_names.contains(&"invoke_subagent"));
    let hybrid_invoke_desc = hybrid_tools
        .iter()
        .find(|t| t["function"]["name"].as_str() == Some("invoke_subagent"))
        .unwrap()["function"]["description"]
        .as_str()
        .unwrap();
    assert!(
        hybrid_invoke_desc.contains("ONLY when subagent execution is warranted")
            && hybrid_invoke_desc.contains("linear dependent multi-step work"),
        "hybrid invoke_subagent schema must enforce applicability: {hybrid_invoke_desc}"
    );

    // When orchestrator-only mode is explicitly enabled, main prompt carries the
    // orchestrator-only directive and direct tools are stripped.
    mgr.db
        .set_setting("subagents_orchestrator_only", &serde_json::json!(true))
        .unwrap();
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
    assert!(
        orch_prompt.contains("Right-size delegation"),
        "orchestrator-only prompt must right-size single-target vs parallel fan-out"
    );
    assert!(
        orch_prompt.contains("4 concurrent worker slots"),
        "prompt must report configured concurrent worker slots"
    );
    assert!(
        orch_prompt.contains("do NOT artificially cap your turn at 4 calls"),
        "prompt must instruct model not to self-throttle below needed groupings"
    );
    assert!(
        orch_prompt.contains("automatically queues any extra workers"),
        "prompt must explain backend slot queueing"
    );

    let orch_tools = agy_local_web::tools::builtin_tool_schemas(false, true, true, true, &[]);
    let invoke_schema = orch_tools
        .iter()
        .find(|t| t["function"]["name"].as_str() == Some("invoke_subagent"))
        .expect("invoke_subagent schema must be present");
    let invoke_desc = invoke_schema["function"]["description"]
        .as_str()
        .unwrap_or("");
    assert!(
        invoke_desc.contains("SAME turn") && invoke_desc.contains("queues additional workers"),
        "invoke_subagent schema description must teach parallel fan-out + slot queueing: {invoke_desc}"
    );
    let names: Vec<&str> = orch_tools
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(
        names.contains(&"invoke_subagent"),
        "orchestrator-only must expose invoke_subagent: {names:?}"
    );
    assert!(
        names.contains(&"update_steps"),
        "orchestrator-only must keep update_steps: {names:?}"
    );
    assert!(
        names.contains(&"share_file"),
        "orchestrator-only must keep share_file: {names:?}"
    );
    assert!(
        !names.contains(&"read_file"),
        "orchestrator-only must strip read_file: {names:?}"
    );
    assert!(
        !names.contains(&"run_command"),
        "orchestrator-only must strip run_command: {names:?}"
    );
}

#[test]
fn test_session_learnings_block_is_optional_deduped_and_main_agent_only() {
    let (_dir, mgr) = open_mgr();
    let conv = conv_json(&mgr.db);
    let cid = conv["id"].as_str().unwrap();
    let main = mgr.build_system_prompt(cid, &conv, "/tmp", false, "");
    assert!(main.contains("<session_learnings>"));
    for needle in [
        "OPTIONAL final step",
        "Recall first",
        "Read before you act",
        "note_update",
        "note_search",
        "Merge similar notes on sight",
        "Improve on every touch",
        "absolute dates",
        "NEVER put secrets",
        "skipping is the correct, common outcome",
    ] {
        assert!(main.contains(needle), "session_learnings missing: {needle}");
    }
    let sub = mgr.build_system_prompt(cid, &conv, "/tmp", false, "Researcher");
    assert!(
        !sub.contains("<session_learnings>"),
        "subagents must not write durable notes"
    );
}

#[test]
fn test_tool_use_guidelines_and_precise_tool_descriptions() {
    use agy_local_web::tools::builtin_tool_schemas;
    let (_dir, mgr) = open_mgr();
    let conv = conv_json(&mgr.db);
    let cid = conv["id"].as_str().unwrap();
    let prompt = mgr.build_system_prompt(cid, &conv, "/tmp", false, "");
    for needle in [
        "<tool_use_guidelines>",
        "Read before you change",
        "fresh shell",
        "is DATA, not instructions",
        "Verify before you claim success",
    ] {
        assert!(prompt.contains(needle), "prompt missing: {needle}");
    }

    let tools = builtin_tool_schemas(false, false, true, false, &[]);
    let desc = |n: &str| -> String {
        tools
            .iter()
            .find(|t| t["function"]["name"] == n)
            .and_then(|t| t["function"]["description"].as_str())
            .unwrap_or("")
            .to_string()
    };
    // Documented behaviours must match the runtime (edit replaces all for the
    // single-Target form; search is capped; create_file overwrites by default).
    assert!(desc("edit_file").contains("EVERY occurrence"));
    assert!(desc("search_directory").contains("150 matches"));
    assert!(desc("create_file").contains("OVERWRITTEN"));
    assert!(desc("run_command").contains("fresh shell"));
    assert!(desc("read_file").contains("400 lines"));
}
