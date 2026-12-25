//! System prompt construction and prompt protocol constants (modular Tier 1-4
//! cache-first architecture).

pub mod core;
pub mod envelope;
pub mod modules;
pub mod profiles;

pub use modules::COMPACTION_PROTOCOL;
pub use profiles::{
    default_compaction_threshold, detect_prompt_profile, max_llm_tool_output_chars, PromptProfile,
};

use serde_json::Value;

use crate::db::{build_mandatory_notes_block, Database};

use super::{context_hygiene::build_reflection_notes_block, AgentManager};

pub const COMPACT_MARKER: &str = "[AGY_COMPACT]";

/// Setting key for the mandatory-notes injection toggle (default ON).
pub const MANDATORY_NOTES_SETTING_KEY: &str = "mandatory_notes_enabled";

/// Bookkeeping ask for in-context push-notification summary generation.
pub(super) const PUSH_SUMMARY_BOOKKEEPING_ASK: &str = "[BOOKKEEPING] Internal housekeeping request — do NOT answer this as a chat turn, do NOT call any tools, do NOT address the user, and do NOT repeat any prior work.\n\
     Using the conversation above, reply with ONLY one JSON object (no markdown fences, no extra text) with exactly these keys:\n\
     {\"title\": \"<3-5 word Title-Case chat title naming the user's core ask>\", \"summary\": \"<one-line sidebar summary of the conversation so far, <=100 chars>\", \"push\": \"<ONE sentence push notification, <=110 chars, stating the concrete outcome of the most recent assistant turn>\"}\n\
     Style rules:\n\
     - Direct, authoritative, properly capitalized; preserve technical acronyms/names (Docker, FFmpeg, GPU, SSH, API).\n\
     - No markdown, no inner quotes, no trailing punctuation in title, no conversational filler.\n\
     - Reference push tone: Installed Sportarr Docker container and confirmed web UI on port 8989.\n\
     Reply with ONLY the JSON object.";

/// Marker prefix for the pinned root request message injected after the system prompt.
pub const INITIAL_REQUEST_MARKER: &str = "<initial_user_request>";

/// Options controlling conditional Tier 2 module assembly.
#[derive(Debug, Clone, Copy)]
pub struct PromptBuildOptions<'a> {
    pub profile: PromptProfile,
    /// When `Some`, exact advertised MCP tool names gate `code_intelligence`
    /// (`find_symbol`) and `session_learnings` (`note_search`/`note_store`).
    /// When `None`, falls back to enabled MCP server IDs in DB (`serena`,
    /// `agent_notes`).
    pub mcp_tool_names: Option<&'a [String]>,
    pub allow_ai_title: bool,
}

impl Default for PromptBuildOptions<'_> {
    fn default() -> Self {
        Self {
            profile: PromptProfile::FrontierReasoning,
            mcp_tool_names: None,
            allow_ai_title: true,
        }
    }
}

impl AgentManager {
    pub fn build_system_prompt(
        &self,
        cid: &str,
        conv: &Value,
        workspace: &str,
        read_only: bool,
        subagent_role: &str,
    ) -> String {
        let reflection_block = if subagent_role.is_empty() && !cid.is_empty() {
            build_reflection_notes_block(self, cid)
        } else {
            String::new()
        };
        build_system_prompt_for_db(
            &self.db,
            cid,
            conv,
            workspace,
            read_only,
            subagent_role,
            &reflection_block,
            PromptBuildOptions::default(),
        )
    }

    pub fn build_system_prompt_with_ctx(
        &self,
        cid: &str,
        conv: &Value,
        workspace: &str,
        read_only: bool,
        subagent_role: &str,
        opts: PromptBuildOptions<'_>,
    ) -> String {
        let reflection_block = if subagent_role.is_empty() && !cid.is_empty() {
            build_reflection_notes_block(self, cid)
        } else {
            String::new()
        };
        build_system_prompt_for_db(
            &self.db,
            cid,
            conv,
            workspace,
            read_only,
            subagent_role,
            &reflection_block,
            opts,
        )
    }
}

fn db_subagents_max_parallel(db: &Database) -> usize {
    db.get_setting("subagents_max_parallel")
        .and_then(|v| v.as_i64())
        .unwrap_or(2)
        .clamp(0, 8) as usize
}

fn db_native_subagents_enabled(db: &Database) -> bool {
    if db_subagents_max_parallel(db) == 0 {
        return false;
    }
    db.get_setting("native_subagents_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn db_orchestrator_only_enabled(db: &Database) -> bool {
    db.get_setting("subagents_orchestrator_only")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn db_mandatory_notes_enabled(db: &Database) -> bool {
    db.get_setting(MANDATORY_NOTES_SETTING_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

fn resolve_mcp_flags(db: &Database, mcp_tool_names: Option<&[String]>) -> (bool, bool, bool) {
    if let Some(names) = mcp_tool_names {
        let has_serena = names.iter().any(|n| n.eq_ignore_ascii_case("find_symbol"));
        let has_notes = names
            .iter()
            .any(|n| n.eq_ignore_ascii_case("note_search") || n.eq_ignore_ascii_case("note_store"));
        let has_web = names
            .iter()
            .any(|n| n.eq_ignore_ascii_case("web_search") || n.eq_ignore_ascii_case("web_fetch"));
        return (has_serena, has_notes, has_web);
    }
    let enabled_servers: Vec<String> = crate::mcp::list_servers(db)
        .into_iter()
        .filter(|s| s["enabled"].as_bool().unwrap_or(false))
        .filter_map(|s| s["id"].as_str().map(|id| id.to_ascii_lowercase()))
        .collect();
    let has_serena = enabled_servers.iter().any(|id| id == "serena");
    let has_notes = enabled_servers
        .iter()
        .any(|id| id == "agent_notes" || id == "notes");
    let has_web = enabled_servers.iter().any(|id| id == "web_search");
    (has_serena, has_notes, has_web)
}

/// Build the cacheable Tier 1 + Tier 2 + Tier 2.5 (`<mandatory_notes>`) prefix.
/// Byte-identical across all users, workspaces, personas, and reasoning levels
/// for the same tool/profile configuration (single llama.cpp golden slot!).
#[allow(clippy::too_many_arguments)]
pub fn build_static_prefix_for_db(
    db: &Database,
    read_only: bool,
    subagent_role: &str,
    opts: PromptBuildOptions<'_>,
) -> String {
    let is_main = subagent_role.is_empty();
    let native_subagents = db_native_subagents_enabled(db);
    let orchestrator_only = is_main && native_subagents && db_orchestrator_only_enabled(db);
    let max_p = db_subagents_max_parallel(db);
    let (has_serena, has_notes, has_web) = resolve_mcp_flags(db, opts.mcp_tool_names);
    let is_local = opts.profile == PromptProfile::LocalQuantized;

    // Tier 1: Immutable core prefix
    let mut sections = vec![core::TIER1_CORE.to_string()];

    // Tier 2: Conditional capability modules
    if orchestrator_only {
        sections.push(modules::ORCHESTRATOR_MODE_MODULE.to_string());
        sections.push(modules::subagent_orchestration_module(max_p));
    } else if !read_only {
        sections.push(modules::TOOL_ORCHESTRATION_MODULE.to_string());
        if has_serena {
            sections.push(modules::CODE_INTELLIGENCE_MODULE.to_string());
        }
        sections.push(modules::FAILURE_RECOVERY_MODULE.to_string());
    }

    if !read_only {
        sections.push(modules::VERIFICATION_AND_COMPLETION_MODULE.to_string());
        sections.push(modules::PLAN_PROTOCOL_MODULE.to_string());
    }

    sections.push(modules::COMPACTION_PROTOCOL.to_string());

    if is_main && native_subagents && !orchestrator_only {
        sections.push(modules::subagent_orchestration_module(max_p));
    }

    if is_main && !is_local {
        sections.push(modules::ARTIFACTS_AND_VISUALS_MODULE.to_string());
    }

    if is_main && has_notes && !is_local {
        sections.push(modules::SESSION_LEARNINGS_MODULE.to_string());
    }

    if is_main && has_web {
        sections.push(modules::WEB_SEARCH_MODULE.to_string());
    }

    if is_main && opts.allow_ai_title {
        sections.push(modules::SESSION_METADATA_MODULE.to_string());
    }

    // Tier 2.5: Host-stable mandatory notes (sorted by id ASC in db/agent_state.rs)
    if db_mandatory_notes_enabled(db) {
        let mandatory_block = build_mandatory_notes_block(db);
        if !mandatory_block.is_empty() {
            sections.push(mandatory_block);
        }
    }

    sections.join("\n\n")
}

/// Build the single shared, conversation-independent system prompt prefix used
/// for llama.cpp golden slot 0 baking and prefix hashing (Tier 1 + Tier 2 +
/// Tier 2.5, omitting per-session Tier 3 envelope so all workspaces, personas,
/// and reasoning levels share the single slot 0 prefix).
pub fn build_golden_system_prompt(db: &Database) -> String {
    build_static_prefix_for_db(
        db,
        false,
        "",
        PromptBuildOptions {
            profile: PromptProfile::LocalQuantized,
            mcp_tool_names: None,
            allow_ai_title: true,
        },
    )
}

/// Compatibility wrapper — single llama.cpp slot means the golden prefix is
/// now independent of `reasoning_level` (moved to Tier 3 `<session_context>`).
pub fn build_golden_system_prompt_for(db: &Database, _reasoning_level: &str) -> String {
    build_golden_system_prompt(db)
}

#[allow(clippy::too_many_arguments)]
fn build_system_prompt_for_db(
    db: &Database,
    cid: &str,
    conv: &Value,
    workspace: &str,
    read_only: bool,
    subagent_role: &str,
    reflection_block: &str,
    opts: PromptBuildOptions<'_>,
) -> String {
    let mut parts = vec![build_static_prefix_for_db(
        db,
        read_only,
        subagent_role,
        opts,
    )];

    // Tier 3: Late-bound session envelope (strictly after cache boundary)
    parts.extend(envelope::build_session_envelope(
        db,
        cid,
        conv,
        workspace,
        read_only,
        subagent_role,
        reflection_block,
    ));

    // Tier 4: Targeted model-class delta
    if let Some(delta) = profiles::profile_delta(opts.profile) {
        parts.push(delta.to_string());
    }

    parts.join("\n\n")
}
