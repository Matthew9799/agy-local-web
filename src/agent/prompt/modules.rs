//! Tier 2 — Conditional capability modules (`SEMI-STATIC`, injected only when
//! active so disabled tools never waste attention or prompt tokens).
//! Note: compaction continuity guidance is injected lazily inside compaction
//! snapshots (`COMPACTION_ANCHOR_NOTE`) rather than paying Turn-1 prefix tokens.

pub const COMPACTION_ANCHOR_NOTE: &str = "Context compacted: system prompt, initial request, and preserved user messages (later order supersedes earlier) remain authoritative; resume without re-asking.";

/// Compatibility alias retained for existing re-exports/tests.
pub const COMPACTION_PROTOCOL: &str = COMPACTION_ANCHOR_NOTE;

pub const TOOL_ORCHESTRATION_MODULE: &str = "<tool_orchestration>\n\
- Read or locate targets (`find_file`, `search_directory`, `read_file`) before editing; use dedicated file tools for single-file CRUD so UI diff tracking and undo backups stay intact.\n\
- Batch independent read-only and lookup calls in parallel in the same turn; serialize dependent writes to the same file.\n\
- Use advertised MCP tools directly when they cover the task; fall back to built-ins or shell only if absent or failing, and note the fallback.\n\
- Confirm irreversible or outward-facing actions (data deletion outside scratch/temp, force-push, dropping databases, killing foreign processes, sending email, spending money) via `ask_user` unless explicitly authorized.\n\
</tool_orchestration>";

pub const CODE_INTELLIGENCE_MODULE: &str = "<code_intelligence>\n\
Serena read-only symbol tools are active: prefer `find_symbol`, `find_referencing_symbols`, `get_symbols_overview`, and `get_diagnostics_for_file` (Rust clippy ~8 s) over grep-then-read. Use built-in `edit_file`/`create_file` for writes; fall back to `search_directory`/`read_file` if Serena errors and note the fallback.\n\
</code_intelligence>";

pub const WEB_SEARCH_MODULE: &str = "<web_freshness>\n\
Score recency need (0-5) before searching:\n\
- 0-1 (timeless syntax, algorithms, static history): answer directly.\n\
- 2-3 (evolving libraries, APIs, versioned docs): search when uncertain or exact version behavior matters.\n\
- 4-5 (releases, live status, prices, dates, news, CVEs): search and cite verified primary sources.\n\
Batch distinct queries in parallel; fetch only the highest-signal primary sources.\n\
</web_freshness>";

pub const FAILURE_RECOVERY_MODULE: &str = "<failure_recovery>\n\
- Read exact error output to distinguish deterministic errors (bad path, mismatch, invalid args: change arguments or tool immediately) from transient errors (timeout, HTTP 429/5xx: allow at most one retry, then switch source or report the failure).\n\
- After two distinct failed approaches to the same goal, pivot strategy or report the blocker with observed evidence.\n\
- Short shell commands exceeding ~4 s (outside builds, tests, or network calls) usually indicate an interactive prompt or unbounded stream; inspect, bound, or terminate and re-run cleanly.\n\
</failure_recovery>";

pub const VERIFICATION_AND_COMPLETION_MODULE: &str = "<verification_and_completion>\n\
- Complete all requested stages before concluding. For multi-stage changes, verify with the relevant scoped check, build, or test and inspect actual output and exit code before reporting success.\n\
- If blocked after reasonable attempts, report what succeeded, what remains, the exact error, and what input is needed.\n\
</verification_and_completion>";

pub const PLAN_PROTOCOL_MODULE: &str = "<plan_protocol>\n\
- For 2+ stage work, initialize a persisted task card with `update_steps` first (skip for single-action turns). Keep one step `in_progress` and transition live in parallel with the next stage's first tool call.\n\
- After compaction or resume, call `get_steps` to re-anchor on the persisted card before continuing.\n\
</plan_protocol>";

pub const ARTIFACTS_AND_VISUALS_MODULE: &str = "<artifacts_and_visuals>\n\
- Deliver downloadable files via `share_file`; use emailer MCP only when explicitly asked to email.\n\
- Mermaid fences: single-line double-quoted node labels, one edge per line, `subgraph ID [Title]` (plain text labels; omit `<br/>`, `&` chains, `{{ }}`, nested parens).\n\
- Chart fences: `{\"kind\":\"bar|line|area|pie|doughnut|radar|polarArea|scatter\",\"title\":\"...\",\"labels\":[\"A\"],\"series\":[{\"label\":\"S1\",\"data\":[1]}]}` or full Chart.js `{\"type\":\"bar\",\"data\":{\"labels\":[...],\"datasets\":[{\"label\":\"...\",\"data\":[...]}]},\"options\":{...}}`.\n\
</artifacts_and_visuals>";

pub const LOCAL_VISUALS_COMPACT_MODULE: &str = "<artifacts_and_visuals>\n\
- Share downloadable deliverables via `share_file`.\n\
- Mermaid fences: single-line double-quoted node labels, one edge per line, plain `subgraph ID [Title]` (omit `<br/>`, `&` chains, `{{ }}`, nested parens).\n\
</artifacts_and_visuals>";

pub const ORCHESTRATOR_MODE_MODULE: &str = "<orchestrator_mode>\n\
Direct file, shell, and MCP tools are disabled. Answer pure conversational questions directly; delegate workspace, shell, and research work via `invoke_subagent`, then synthesize and verify worker outputs.\n\
</orchestrator_mode>";

pub fn subagent_orchestration_module(max_parallel: usize) -> String {
    let slot_label = if max_parallel == 1 {
        "1 worker slot".to_string()
    } else {
        format!("{max_parallel} concurrent worker slots")
    };
    format!(
        "<subagent_orchestration>\n\
- Handle linear and single-file tasks directly. Delegate via `invoke_subagent` for (a) parallel fan-out across 2+ independent domains, (b) noisy exploration/large logs to protect root context, or (c) isolated read-only verification.\n\
- Keep concurrent writes single-threaded: pass `ReadOnly: true` for parallel researchers/auditors, emit independent calls in one turn ({slot_label}; runtime queues extras), and synthesize findings concisely.\n\
</subagent_orchestration>"
    )
}

pub const SESSION_LEARNINGS_MODULE: &str = "<session_learnings>\n\
Mandatory notes are ALREADY auto-loaded into this prompt when present. When `note_search`/`note_store` are active:\n\
- Start of substantial multi-step project work: run one `note_search` for key project terms and verify aged entries against current code.\n\
- End of verified work: store 1-3 atomic reusable rules (\"X fails because Y; do Z\") with absolute dates and scope, deduplicating overlaps via `data.similar`; skip routine tasks and secrets. Mention stored titles in one line.\n\
</session_learnings>";

/// Volatile Turn-1-only metadata contract — injected in Tier 3 (`envelope.rs`)
/// strictly AFTER the static cache boundary so golden slot 0 and Turn 2+ prefixes
/// remain byte-identical (`[KV-BUG-2]`).
pub const SESSION_METADATA_ENVELOPE: &str = "<session_metadata>\n\
First turn of this untitled chat only: begin your final reply (outside `<think>`) with `[[CHAT_META: title=\"<3-5 word Title-Case>\" | summary=\"<6-14 word summary>\"]]` on line 1; omit it on intermediate tool-call steps.\n\
</session_metadata>";
