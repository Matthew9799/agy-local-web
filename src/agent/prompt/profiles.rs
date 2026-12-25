//! Tier 4 — Model-class prompt profiles sharing one immutable Tier 1 core.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptProfile {
    /// High-CoT remote API models (minimize over-prescription; trust native reasoning).
    FrontierReasoning,
    /// Fast / non-reasoning remote models (concise explicit planning & check scaffold).
    FrontierFast,
    /// Local / quantized runtimes (tighter budget, omit optional modules, anti-loop delta).
    LocalQuantized,
}

pub const FRONTIER_FAST_DELTA: &str = "<fast_profile>\n\
Before multi-step edits, briefly identify the exact files to inspect and the scoped check you will run afterward; batch independent reads.\n\
</fast_profile>";

pub const LOCAL_QUANTIZED_DELTA: &str = "<local_q4_profile>\n\
- Issue one focused action per step; keep tool arguments minimal, valid JSON, and small (`edit_file`: 1-2 chunks per call).\n\
- Before editing or retrying, name the exact root cause and line from observed output in one phrase; after editing, run the narrowest check that proves the fix.\n\
- Copy exact lines from tool output when citing or editing.\n\
- After any tool error, change the arguments or tool instead of retrying identically.\n\
- Deliver plain, concise output without unrequested extras.\n\
</local_q4_profile>";

/// Default auto-compaction threshold for a prompt profile (tokens).
pub fn default_compaction_threshold(profile: PromptProfile) -> usize {
    match profile {
        PromptProfile::LocalQuantized => 32_000,
        PromptProfile::FrontierReasoning | PromptProfile::FrontierFast => 96_000,
    }
}

/// Default per-tool-output character cap for LLM-facing history (preserving
/// full preview in UI). Caps oversized logs/MCP dumps before forcing costly
/// history compaction that invalidates prompt caching and erodes rule adherence.
pub fn max_llm_tool_output_chars(profile: PromptProfile) -> usize {
    match profile {
        PromptProfile::LocalQuantized => 24_000,
        PromptProfile::FrontierReasoning | PromptProfile::FrontierFast => 48_000,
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

    if matches!(lvl.as_str(), "off" | "none" | "low" | "minimal") {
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
