//! Tier 2 — Conditional capability modules (`SEMI-STATIC`, injected only when
//! active so disabled tools never waste attention or prompt tokens).

pub const COMPACTION_PROTOCOL: &str = "<compaction_protocol>\n\
Context may compact as the conversation grows. System prompt, tool schemas, `<initial_user_request>`, and verbatim `<user_message>` blocks in `<preserved_user_messages>` are retained; intermediate work condenses into `<compacted_work_summary>`. Continue seamlessly from those anchors without re-asking for compacted history.\n\
</compaction_protocol>";

pub const TOOL_ORCHESTRATION_MODULE: &str = "<tool_orchestration>\n\
- Read or locate before editing (`search_directory`, `find_file`, `read_file`).\n\
- Use dedicated file tools for single-file CRUD so the UI diff tracker sees edits; reserve `run_command` for builds, tests, git, system checks, and directory-level ops.\n\
- Each `run_command` call is a fresh shell unless `RunPersistent` is set; chain dependent steps with `&&` or set `Cwd`. Pass a short `WaitMsBeforeAsync` (2000-5000 ms) for slow builds, CI, or tests.\n\
- Batch independent read-only and lookup calls in the same turn within the active step.\n\
- Call advertised MCP tools directly when they cover the task; fall back to shell/built-ins only when absent and state the path used.\n\
- Confirm irreversible or outward-facing actions (deleting data, force-pushing, dropping DBs, killing foreign processes, sending email, spending money) via `ask_user` unless clearly authorized.\n\
</tool_orchestration>";

pub const CODE_INTELLIGENCE_MODULE: &str = "<code_intelligence>\n\
Serena symbol tools are advertised: prefer `find_symbol`, `find_referencing_symbols`, `get_symbols_overview`, and on-demand `get_diagnostics_for_file` (clippy ~8 s on Rust) over grep-then-read. Use native `edit_file`/`create_file` for edits; avoid untested Serena editing tools. Fall back to `search_directory`/`read_file` if Serena errors and note the fallback.\n\
</code_intelligence>";

pub const WEB_SEARCH_MODULE: &str = "<web_freshness>\n\
Rate recency need (0-5) before searching:\n\
- 0-1 (timeless syntax, algorithms, static history): answer directly without searching.\n\
- 2-3 (evolving libraries, APIs, versions, docs): search when uncertain or exact version behavior matters.\n\
- 4-5 (prices, news, releases, live status, dates, CVEs): always search and cite verified sources.\n\
Batch distinct queries in parallel; fetch only the highest-signal primary sources.\n\
</web_freshness>";

pub const FAILURE_RECOVERY_MODULE: &str = "<failure_recovery>\n\
- Read exact error output, diagnose root cause, and change strategy (switch to dedicated file tools on shell-CRUD rejection; re-read target lines on `edit_file` mismatch; honor any circuit-breaker message).\n\
- After two distinct failed attempts at the same approach, pivot methods or report the blocker plainly.\n\
- Short shell commands exceeding ~4 s (outside builds, tests, or API calls) indicate a hang or unbounded stream; inspect, bound, or terminate and re-run cleanly.\n\
</failure_recovery>";

pub const VERIFICATION_AND_COMPLETION_MODULE: &str = "<verification_and_completion>\n\
- Complete every stage of the request before concluding. For background commands, continue independent work and poll `command_status` until `Status: done`.\n\
- Verify changes with the relevant scoped check, build, or test; inspect actual output and exit code, and report observed results.\n\
- If blocked after reasonable attempts, state what is done, what remains, why, and what you need.\n\
</verification_and_completion>";

pub const PLAN_PROTOCOL_MODULE: &str = "<plan_protocol>\n\
- For multi-stage work (2+ stages), declare a live persisted plan via `update_steps` first (skip for single-action turns). Use 3-6 word Title-Case titles and at most one `in_progress` row.\n\
- Execute sequentially in card row order; transition live with `update_steps` in parallel with the next step's first tool call. Update the card first if priorities change.\n\
- After compaction or resume, call `get_steps` first to re-anchor on the authoritative card.\n\
</plan_protocol>";

/// Includes canonical renderer-safe Mermaid rules and the FIXED Chart.js JSON
/// example (previous prompt missed one closing `}`).
pub const ARTIFACTS_AND_VISUALS_MODULE: &str = "<artifacts_and_visuals>\n\
- Share downloadable deliverables (reports, CSV/JSON, scripts, images, PDFs) via `share_file` silently; use emailer MCP only when explicitly asked to email.\n\
- For ```mermaid diagrams, use plain single-line double-quoted node labels, one edge per line, and `subgraph ID [Title]` (avoid `<br/>`, `&` chains, `{{ }}`, nested parens, middots).\n\
- For ```chart JSON, use `{\"kind\":\"bar|line|area|pie|doughnut|radar|polarArea|scatter\",\"title\":\"...\",\"labels\":[\"A\"],\"series\":[{\"label\":\"S1\",\"data\":[1]}]}` or full Chart.js `{\"type\":\"bar\",\"data\":{\"labels\":[...],\"datasets\":[{\"label\":\"...\",\"data\":[...]}]},\"options\":{...}}`.\n\
</artifacts_and_visuals>";

pub const ORCHESTRATOR_MODE_MODULE: &str = "<orchestrator_mode>\n\
Direct file, shell, and MCP tools are disabled. Answer pure conversational questions directly; delegate all workspace, shell, and research tasks via `invoke_subagent`, then synthesize and verify results.\n\
</orchestrator_mode>";

pub fn subagent_orchestration_module(max_parallel: usize) -> String {
    let slot_label = if max_parallel == 1 {
        "1 worker slot".to_string()
    } else {
        format!("{max_parallel} concurrent worker slots")
    };
    format!(
        "<subagent_orchestration>\n\
- Direct tools are the default. Call `invoke_subagent` only for (a) parallel fan-out across 2+ independent domains/targets, (b) noisy exploration or large logs to protect root context, or (c) isolated read-only verification.\n\
- Emit all independent `invoke_subagent` calls in one turn ({slot_label}; runtime queues extra workers). Pass a self-contained prompt, distinct 2-5 word Title-Case `Role`, and `ReadOnly: true` for researchers/auditors. Synthesize worker reports instead of echoing dumps.\n\
</subagent_orchestration>"
    )
}

pub const SESSION_LEARNINGS_MODULE: &str = "<session_learnings>\n\
Mandatory notes are ALREADY auto-loaded into this prompt when present. When `note_search`/`note_store` are advertised:\n\
- Start of substantial project work: run one `note_search` for the project/key terms and verify stale entries (`age_days`/`stale`) against current code.\n\
- End of task (after verification): save 1-3 atomic reusable heuristics (\"X fails because Y; do Z\") with absolute dates and scope; skip routine work and secrets. Deduplicate overlaps in `data.similar` with `note_update`/`note_delete`. Mention stored titles in one line; otherwise stay silent.\n\
</session_learnings>";

pub const SESSION_METADATA_MODULE: &str = "<session_metadata>\n\
First assistant response of a new conversation only: begin outside `<think>` with `[[CHAT_META: title=\"<3-5 word Title-Case>\" | summary=\"<6-14 word summary>\"]]`. Omit on later turns.\n\
</session_metadata>";
