//! v5.5.8 tool-contract eval harness (point 4 of the context-hygiene roadmap).
//!
//! Scenario-driven tests over the PURE functions introduced for context hygiene
//! and lazy tool loading. Per Anthropic's agent-evals guidance these assert
//! trajectory-level contracts (which tool results survive, which calls parse)
//! rather than private implementation details, and they are fully deterministic.

use serde_json::{json, Value};

use agy_local_web::agent::context_hygiene::{
    build_reflection_prompt, build_turn_trajectory_digest, clear_stale_tool_results_named,
    parse_reflection_reply, CLEAR_KEEP_RECENT, CLEAR_MIN_CHARS,
};
use agy_local_web::tools::{
    activate_deferred_tools, is_unknown_tool_result, parse_unknown_tool_name, partition_mcp_tools,
    search_deferred_tools, DeferredToolEntry, UNKNOWN_TOOL_ERROR_PREFIX,
};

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
        let content = if i < 3 {
            big_text("big")
        } else {
            "tiny".to_string()
        };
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
// Reflection trajectory digest (v5.5.8 follow-up: lessons come from what the
// agent DID, not what it said)
// ---------------------------------------------------------------------------

#[test]
fn should_digest_tool_trajectory_not_final_reply() {
    let msgs = vec![
        sys(),
        json!({"role": "user", "content": "do the thing"}),
        json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "tc1",
                "type": "function",
                "function": {"name": "read_file", "arguments": "{\"path\":\"src/agent/runner.rs\"}"}
            }]
        }),
        tool_msg(
            "tc1",
            "fn main() { println!(\"hi\") } some long source body...",
        ),
        json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "tc2",
                "type": "function",
                "function": {"name": "run_command", "arguments": "{\"cmd\":\"cargo test\"}"}
            }]
        }),
        json!({"role": "tool", "tool_call_id": "tc2", "content": "", "error": "cargo: not found"}),
    ];
    let digest = build_turn_trajectory_digest(&msgs, "All done, the fix is in.");
    assert!(digest.contains("[call] read_file"));
    assert!(digest.contains("src/agent/runner.rs"));
    assert!(digest.contains("[result] read_file ->"));
    assert!(digest.contains("[result] run_command ERROR"));
    assert!(digest.contains("cargo: not found"));
    // The final reply must NOT leak into a tool-bearing digest.
    assert!(!digest.contains("All done, the fix is in."));
}

#[test]
fn should_fall_back_to_final_reply_when_no_tools_ran() {
    let msgs = vec![sys(), json!({"role": "user", "content": "hi"})];
    let digest = build_turn_trajectory_digest(&msgs, "Just answered a question.");
    assert!(digest.contains("(no tool activity)"));
    assert!(digest.contains("Just answered a question."));
}

#[test]
fn should_leave_trailing_dangling_tool_results_untouched() {
    // A trailing run of tool results without a preceding assistant tool_calls
    // is sanitized away by save_live_transcript; clearing must not touch it.
    let mut msgs = vec![sys()];
    for i in 0..(CLEAR_KEEP_RECENT + 3) {
        msgs.push(tool_msg(&format!("t{i}"), &big_text(&format!("result{i}"))));
    }
    let cleared = clear_without_db(&msgs);
    // Only the first 3 of the 5 clearable ranks (13 total - 8 keep = 5, minus
    // the ones protected as trailing) may change; simplest invariant: nothing
    // at or beyond the keep-window boundary changes.
    for i in (msgs.len() - CLEAR_KEEP_RECENT)..msgs.len() {
        assert_eq!(
            cleared[i], msgs[i],
            "trailing tool results must stay byte-identical"
        );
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

#[test]
fn should_match_deferred_tools_by_any_query_token() {
    // Regression: the v5.5.8 whole-query substring rule made multi-word
    // queries like "web search internet" miss web_search entirely.
    let catalog = vec![
        DeferredToolEntry {
            exposed_name: "web_search".into(),
            description: "Web search / internet search over the live web".into(),
        },
        DeferredToolEntry {
            exposed_name: "send_email".into(),
            description: "Send / email an email through Gmail".into(),
        },
    ];
    // Old behavior: this exact query returned nothing.
    let hits = search_deferred_tools(&catalog, "web search internet");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["name"], "web_search");
    // Phrase match ranks before token-only matches.
    let hits = search_deferred_tools(&catalog, "search internet");
    assert_eq!(hits[0]["name"], "web_search");
    // Unmatched tokens still yield no results.
    assert!(search_deferred_tools(&catalog, "internet fax scanning").len() == 1);
    // A lone 1-char query is a whole-query phrase match ("e" matches "web_search"),
    // so only multi-word queries with 1-char tokens are noise-filtered.
    assert!(search_deferred_tools(&catalog, "e z q fax").is_empty());
}

// ---------------------------------------------------------------------------
// Test-only shim: clearing without a live DB — now the SAME library code path
// (clear_stale_tool_results_named) with a fallback name resolver, so the shim
// can never drift from production semantics again.
// ---------------------------------------------------------------------------

fn clear_without_db(msgs: &[Value]) -> Vec<Value> {
    clear_stale_tool_results_named(msgs, |m| {
        m["tool_name"].as_str().unwrap_or("tool").to_string()
    })
}

// ---------------------------------------------------------------------------
// v5.6.0: on-demand deferred-tool schema activation
// ---------------------------------------------------------------------------

#[test]
fn should_activate_deferred_tool_schema_on_demand() {
    // Regression: pre-v5.6.0, `mcp_search` returned name+description but the
    // matched tool's schema was NEVER added to the request payload, so the
    // model/strict clients could not actually call the discovered tool.
    let tools = vec![
        mcp_spec("web_search", "Web search over the live web"),
        mcp_spec("note_store", "Store a durable note"),
    ];
    let (_eager, mut catalog) = partition_mcp_tools(
        &tools,
        &["web_search".to_string(), "note_store".to_string()],
    );
    assert_eq!(catalog.len(), 2);

    let mut activated_names: Vec<String> = Vec::new();
    let schemas = activate_deferred_tools(
        &mut catalog,
        &mut activated_names,
        &tools,
        &["web_search".to_string()],
    );
    // Full schema for the activated tool is returned for the next request...
    assert_eq!(schemas.len(), 1);
    assert_eq!(schemas[0]["function"]["name"], "web_search");
    assert!(schemas[0]["function"]["parameters"]["type"] == "object");
    // ...removed from the deferred catalog so mcp_search never re-lists it...
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].exposed_name, "note_store");
    // ...and recorded as activated (idempotence bookkeeping).
    assert_eq!(activated_names, vec!["web_search".to_string()]);

    // Re-activating an already-loaded tool is a no-op (no duplicate schema).
    let again = activate_deferred_tools(
        &mut catalog,
        &mut vec!["web_search".to_string()],
        &tools,
        &["web_search".to_string()],
    );
    assert!(again.is_empty());

    // Case-insensitive activation still resolves the schema and catalog entry.
    let mut cat2 = vec![DeferredToolEntry {
        exposed_name: "note_store".into(),
        description: "Store a durable note".into(),
    }];
    let schemas = activate_deferred_tools(
        &mut cat2,
        &mut Vec::new(),
        &tools,
        &["NOTE_STORE".to_string()],
    );
    assert_eq!(schemas.len(), 1);
    assert_eq!(schemas[0]["function"]["name"], "note_store");
    assert!(cat2.is_empty());
}

// ---------------------------------------------------------------------------
// v5.6.1: deferred dead-end repair (unknown-tool detection)
// ---------------------------------------------------------------------------

#[test]
fn should_detect_unknown_tool_results_and_recover_the_name() {
    // The exact runtime shape produced by `execute_sync_fs_tool`'s fall-through
    // (`format!("Unknown tool '{name}'")`).
    let out = format!("{UNKNOWN_TOOL_ERROR_PREFIX}web_search'");
    assert!(is_unknown_tool_result(&out));
    assert_eq!(parse_unknown_tool_name(&out).as_deref(), Some("web_search"));

    // Names with spaces / mixed case survive the round trip.
    let spaced = format!("{UNKNOWN_TOOL_ERROR_PREFIX}my mcp tool x'");
    assert_eq!(
        parse_unknown_tool_name(&spaced).as_deref(),
        Some("my mcp tool x")
    );

    // Negative controls: ordinary results must NOT be mistaken for a dispatch
    // failure, or the repair path would fire on healthy turns.
    assert!(!is_unknown_tool_result("Done."));
    assert!(!is_unknown_tool_result(
        "Error: no deferred MCP tools matched that query."
    ));
    assert!(
        !is_unknown_tool_result(
            "Docs mention Unknown tool 'web_search' in passing but this is a normal result."
        ),
        "only an exact-prefix unknown-tool result counts"
    );
    // Unterminated shape is not the runtime's output; fail closed.
    assert!(!is_unknown_tool_result(&format!(
        "{UNKNOWN_TOOL_ERROR_PREFIX}web_search"
    )));
    // Empty name yields no recoverable tool name.
    assert!(parse_unknown_tool_name(&format!("{UNKNOWN_TOOL_ERROR_PREFIX}'")).is_none());
}

#[test]
fn deferred_dead_end_repair_activates_schema_and_clears_catalog() {
    // Mock of the exact production sequence that produced the reported failure:
    // 1. turn defers `web_search` (catalog holds it, no schema advertised)
    // 2. `mcp_search` discovers it by name
    // 3. the call arrives anyway -> runtime falls through to `Unknown tool 'x'`
    // 4. the repair path must activate the schema so the NEXT request carries it
    let tools = vec![
        mcp_spec("web_search", "Web search over the live web"),
        mcp_spec("note_store", "Store a durable note"),
    ];
    let (_eager, mut catalog) = partition_mcp_tools(
        &tools,
        &["web_search".to_string(), "note_store".to_string()],
    );
    assert_eq!(catalog.len(), 2);

    // Step 2: discovery works (this is what the model saw in the failing turn).
    let hits = search_deferred_tools(&catalog, "web search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["name"], "web_search");

    // Step 3: the unadvertised call lands on the unknown-tool branch.
    let raw = format!("{UNKNOWN_TOOL_ERROR_PREFIX}web_search'");
    assert!(is_unknown_tool_result(&raw));
    let unknown_name = parse_unknown_tool_name(&raw).expect("name is recoverable");
    assert_eq!(unknown_name, "web_search");

    // Step 4: repair — schema is returned for the next request and the catalog
    // entry is consumed so `mcp_search` stops re-listing an already-live tool.
    let mut activated: Vec<String> = Vec::new();
    let want = vec![unknown_name.clone()];
    let loaded = activate_deferred_tools(&mut catalog, &mut activated, &tools, &want);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0]["function"]["name"], "web_search");
    assert!(loaded[0]["function"]["parameters"]["type"] == "object");
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].exposed_name, "note_store");
    assert_eq!(activated, vec!["web_search".to_string()]);

    // A second identical call in the same turn is a no-op (no duplicate schema).
    let again = activate_deferred_tools(
        &mut catalog,
        &mut activated,
        &tools,
        &["web_search".to_string()],
    );
    assert!(again.is_empty());
}

#[test]
fn should_not_duplicate_schemas_across_repeated_activation_requests() {
    // The runner may pass the same requested name twice within one step
    // (e.g. parallel tool calls); activation must return the schema once.
    let tools = vec![mcp_spec("web_search", "Web search over the live web")];
    let (_eager, mut catalog) = partition_mcp_tools(&tools, &["web_search".to_string()]);
    let mut activated: Vec<String> = Vec::new();
    let s1 = activate_deferred_tools(
        &mut catalog,
        &mut activated,
        &tools,
        &["web_search".to_string(), "web_search".to_string()],
    );
    assert_eq!(s1.len(), 1);
    let s2 = activate_deferred_tools(
        &mut catalog,
        &mut activated,
        &tools,
        &["web_search".to_string()],
    );
    assert!(s2.is_empty());
}

#[test]
fn reflection_rejects_secret_shaped_lessons() {
    assert!(
        parse_reflection_reply("SAVE: Use rustfmt before pushing to avoid CI fmt failures")
            .is_some()
    );
    assert!(parse_reflection_reply("SAVE: deploy with api_key=abcd1234efgh5678ijkl").is_none());
    assert!(parse_reflection_reply("SAVE: key sk-abcdefghijklmnopqrstuvwxyz1234 works").is_none());
    assert!(parse_reflection_reply("SAVE: password: hunter2hunter2hunter2").is_none());
    assert!(parse_reflection_reply("SAVE: the token refresh endpoint is slow").is_some());
}
