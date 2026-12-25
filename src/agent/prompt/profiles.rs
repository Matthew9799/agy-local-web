//! Tier 2.4 — Model-class prompt profiles sharing one immutable Tier 1 core.
//! Placed inside the static prefix BEFORE Tier 2.5 (`<mandatory_notes>`) and
//! Tier 3 (`<session_context>`) so profile deltas are baked into llama.cpp
//! golden slot 0 and included in Anthropic/OpenRouter static cache blocks.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptProfile {
    /// High-CoT remote API models (minimize over-prescription; trust native reasoning).
    FrontierReasoning,
    /// Fast / non-reasoning remote models (concise explicit planning & check scaffold).
    FrontierFast,
    /// Local / quantized runtimes (tighter budget, flat syntax, small edit chunks).
    LocalQuantized,
}

pub const FRONTIER_FAST_DELTA: &str = "<profile_fast>\n\
Before multi-step edits, list the target files and scoped verification check internally, batch independent reads, then apply edits and run the check.\n\
</profile_fast>";

pub const LOCAL_QUANTIZED_DELTA: &str = "<profile_local_q4>\n\
- Emit empty assistant text whenever calling tools (no narration preambles); batch independent read-only lookups in one turn and keep mutating calls small (`edit_file`: 1-2 chunks per call).\n\
- When a request is ambiguous or requests an irreversible production change without details, call `ask_user` first instead of guessing or running commands.\n\
- Copy exact observed lines when citing or editing; on any error, change arguments or tool before retrying.\n\
- Run the narrowest check that proves the edit, then deliver a plain, concise answer.\n\
</profile_local_q4>";

/// Default auto-compaction threshold for a prompt profile (tokens).
pub fn default_compaction_threshold(profile: PromptProfile) -> usize {
    match profile {
        PromptProfile::LocalQuantized => 32_000,
        PromptProfile::FrontierReasoning | PromptProfile::FrontierFast => 96_000,
    }
}

/// Default per-tool-output character cap for LLM-facing history (preserving
/// full preview in UI).
pub fn max_llm_tool_output_chars(profile: PromptProfile) -> usize {
    match profile {
        PromptProfile::LocalQuantized => 24_000,
        PromptProfile::FrontierReasoning | PromptProfile::FrontierFast => 48_000,
    }
}

/// Profile-aware character cap on `<resume_note>` injected into Tier 3 so a
/// giant persisted note cannot blow Local Q4's compaction window on Turn 1.
pub fn max_resume_note_chars(profile: PromptProfile) -> usize {
    match profile {
        PromptProfile::LocalQuantized => 4_000,
        PromptProfile::FrontierReasoning | PromptProfile::FrontierFast => 12_000,
    }
}

/// Detect the appropriate prompt profile from backend type, model identifier,
/// and conversation reasoning level.
pub fn detect_prompt_profile(
    conn_type: &str,
    model_id: &str,
    reasoning_level: &str,
) -> PromptProfile {
    let ct = conn_type.trim().to_ascii_lowercase();
    let mid = model_id.trim().to_ascii_lowercase();
    let lvl = reasoning_level.trim().to_ascii_lowercase();

    let is_local_engine = matches!(
        ct.as_str(),
        "llama_cpp" | "strata" | "ollama" | "lm_studio" | "vllm"
    );
    let looks_quantized = mid.contains("gguf")
        || mid.contains("ud-q")
        || mid.contains("q4_")
        || mid.contains("q3_")
        || mid.contains("q5_")
        || mid.contains("q6_")
        || mid.contains("iq4")
        || mid.contains("awq")
        || mid.contains("gptq");

    if is_local_engine || looks_quantized {
        return PromptProfile::LocalQuantized;
    }

    let explicit_low_reasoning = matches!(lvl.as_str(), "off" | "none" | "low" | "minimal");
    let looks_non_reasoning_fast = (mid.contains("haiku")
        || mid.contains("flash-lite")
        || mid.contains("gpt-4o-mini")
        || mid.contains("gpt-4.1-mini")
        || mid.contains("gpt-4.1-nano"))
        && !matches!(lvl.as_str(), "high" | "xhigh" | "max");

    if explicit_low_reasoning || looks_non_reasoning_fast {
        return PromptProfile::FrontierFast;
    }

    PromptProfile::FrontierReasoning
}

pub(super) fn profile_delta(profile: PromptProfile) -> Option<&'static str> {
    match profile {
        PromptProfile::FrontierReasoning => None,
        PromptProfile::FrontierFast => Some(FRONTIER_FAST_DELTA),
        PromptProfile::LocalQuantized => Some(LOCAL_QUANTIZED_DELTA),
    }
}
