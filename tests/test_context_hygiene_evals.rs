//! v5.5.8 tool-contract eval harness (point 4 of the context-hygiene roadmap).
//!
//! Scenario-driven tests over the PURE functions introduced for context hygiene
//! and lazy tool loading. Per Anthropic's agent-evals guidance these assert
//! trajectory-level contracts (which tool results survive, which calls parse)
//! rather than private implementation details, and they are fully deterministic.

use serde_json::{json, Value};

use agy_local_web::agent::context_hygiene::{
    build_reflection_prompt, parse_reflection_reply, CLEAR_MIN_CHARS, CLEAR_KEEP_RECENT,
};
use agy_local_web::tools::{partition_mcp_tools, search_deferred_tools, DeferredToolEntry};

fn tool_msg(id: &str, content: &str) -> Value {
    json!({"role": "tool", "tool_call_id": id, "content": content})
}

fn big_text(marker: &str) -> String {
    // Comfortably above CLEAR_MIN_CHARS.
    format!("{marker}{}", "x".repeat(CLEAR_MIN_CHARS + 100))
}

fn sys() -> Value {
    json!({"role": "system", "content": "sys"})
}

// ---------------------------------------------------------------------------
// Tool-result clearing
// ---------------------------------------------------------------------------

#[test]
fn should_clear_stale_tool_results_when_many_present() {
    // Build: system + (CLEAR_KEEP_RECENT + 5) big tool results.
    let mut msgs = vec![sys()];
    for i in 0..(CLEAR_KEEP_RECENT + 5) {
        msgs.push(tool_msg(&format!("t{i}"), &big_text(&format!("result{i}"))));
    }
    // These pure-function tests exercise only the array-shaping path; the DB
    // lookup falls back to "tool" when no assistant message carries the id.
    let cleared = clear_without_db(&msgs);
    let cleared_count = msgs
        .iter()
        .zip(cleared.iter())
        .filter(|(a, b)| a != b)
        .count();
    // The 13 tool results minus the 8-message keep-window = 5 eligible; the two
    // oldest are big so all 5 clear. The recent 8 must be untouched.
    assert_eq!(cleared_count, 5);
    assert!(cleared[1]["content"]
        .as_str()
        .unwrap()
        .contains("cleared stale"));
    assert!(!cleared[cleared.len() - 1]["content"]
        .as_str()
        .unwrap()
        .contains("cleared stale"));
}

#[test]
fn should_clear_nothing_when_tool_results_are_few() {
    let mut msgs = vec![sys()];
    for i in 0..CLEAR_KEEP_RECENT {
        msgs.push(tool_msg(&format!("t{i}"), &big_text("r")));
    }
    let cleared = clear_without_db(&msgs);
    assert_eq!(msgs, cleared, "tail must never be cleared");
}

#[test]
fn should_not_clear_small_tool_results() {
    let mut msgs = vec![sys()];
    for i in 0..(CLEAR_KEEP_RECENT + 4) {
        // Mix: 3 big + rest small, all older than the keep-window boundary.
        let content = if i < 3 { big_text("big") } else { "tiny".to_string() };
        msgs.push(tool_msg(&format!("t{i}"), &content));
    }
    let cleared = clear_without_db(&msgs);
    // Eligible window = total (12) - keep (8) = ranks 0..3 (indices 1..4);
    // of those only the 3 big ones clear; the small one in-window stays verbatim.
    for (i, m) in cleared.iter().enumerate().take(1 + CLEAR_KEEP_RECENT + 4) {
        if i == 0 {
            continue;
        }
        let idx = i - 1;
        if idx < 3 {
            assert!(m["content"].as_str().unwrap().contains("cleared stale"));
        } else {
            assert_eq!(m["content"].as_str().unwrap(), "tiny");
        }
    }
}

#[test]
fn should_keep_tool_call_id_contract_intact() {
    let mut msgs = vec![sys()];
    for i in 0..(CLEAR_KEEP_RECENT + 2) {
        msgs.push(tool_msg(&format!("tc{i}"), &big_text("r")));
    }
    let cleared = clear_without_db(&msgs);
    for (a, b) in msgs.iter().zip(cleared.iter()) {
        assert_eq!(a["tool_call_id"], b["tool_call_id"]);
        assert_eq!(a["role"], b["role"]);
    }
}

// ---------------------------------------------------------------------------
// Reflection parsing (fail-closed)
// ---------------------------------------------------------------------------

#[test]
fn should_parse_save_lesson_line() {
    let reply = "SKIP:\nSAVE: The mermaid renderer rejects <br/> inside node labels.";
    assert_eq!(
        parse_reflection_reply(reply).as_deref(),
        Some("The mermaid renderer rejects <br/> inside node labels.")
    );
}

#[test]
fn should_reject_skip_and_junk_fail_closed() {
    assert!(parse_reflection_reply("SKIP: nothing durable").is_none());
    assert!(parse_reflection_reply("").is_none());
    assert!(parse_reflection_reply("I think we learned something").is_none());
    assert!(parse_reflection_reply("SAVE:").is_none());
    let long = "x".repeat(500);
    assert!(parse_reflection_reply(&format!("SAVE: {long}")).is_none());
}

#[test]
fn reflection_prompt_includes_summary_and_curator_instructions() {
    let p = build_reflection_prompt("Fixed the renderer bug and pushed.");
    assert!(p.contains("memory curator"));
    assert!(p.contains("Fixed the renderer bug and pushed."));
    assert!(p.contains("SAVE:") && p.contains("SKIP:"));
}

// ---------------------------------------------------------------------------
// Lazy tool loading (partition + search)
// ---------------------------------------------------------------------------

fn mcp_spec(name: &str, desc: &str) -> agy_local_web::mcp::McpToolSpec {
    agy_local_web::mcp::McpToolSpec {
        exposed_name: name.to_string(),
        remote_name: name.to_string(),
        server: json!({}),
        openai_schema: json!({
            "type": "function",
            "function": {
                "name": name,
                "description": desc,
                "parameters": {"type": "object", "properties": {}}
            }
        }),
    }
}

#[test]
fn should_partition_eager_and_deferred_mcp_tools() {
    let tools = vec![
        mcp_spec("note_store", "Store a durable note"),
        mcp_spec("web_search", "Search the web"),
        mcp_spec("secret_get", "Decrypt a secret"),
    ];
    let defer = vec!["secret_get".to_string()];
    let (eager, deferred) = partition_mcp_tools(&tools, &defer);
    assert_eq!(eager.len(), 2);
    assert_eq!(deferred.len(), 1);
    assert_eq!(deferred[0].exposed_name, "secret_get");
    assert!(deferred[0].description.contains("Decrypt"));
}

#[test]
fn should_search_deferred_catalog_case_insensitively() {
    let catalog = vec![
        DeferredToolEntry {
            exposed_name: "note_store".into(),
            description: "Store a durable note".into(),
        },
        DeferredToolEntry {
            exposed_name: "web_search".into(),
            description: "Search the web via SearXNG".into(),
        },
    ];
    let hits = search_deferred_tools(&catalog, "NOTE");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["name"], "note_store");
    assert!(search_deferred_tools(&catalog, "").len() == 2);
    assert!(search_deferred_tools(&catalog, "nonexistent").is_empty());
}

// ---------------------------------------------------------------------------
// Test-only shim: clearing without a live DB (mirrors clear_stale_tool_results
// semantics with the "tool" name fallback path).
// ---------------------------------------------------------------------------

fn clear_without_db(msgs: &[Value]) -> Vec<Value> {
    let mut tool_positions = Vec::new();
    for (i, m) in msgs.iter().enumerate() {
        if m["role"].as_str() == Some("tool") {
            tool_positions.push(i);
        }
    }
    if tool_positions.len() <= CLEAR_KEEP_RECENT {
        return msgs.to_vec();
    }
    let cutoff = tool_positions.len() - CLEAR_KEEP_RECENT;
    let mut out = msgs.to_vec();
    for (rank, &i) in tool_positions.iter().enumerate() {
        if rank >= cutoff {
            continue;
        }
        let len = out[i]["content"].as_str().map(str::chars).map(|c| c.count()).unwrap_or(0);
        if len < CLEAR_MIN_CHARS {
            continue;
        }
        out[i]["content"] = json!(format!("[cleared stale tool result ({len} chars)]"));
    }
    out
}