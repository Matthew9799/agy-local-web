//! Per-turn loop-recovery bookkeeping and pure heuristics for the tool loop.
//!
//! Extracted from runner.rs (v5.6.2 module split): the turn loop used to carry
//! seven independent retry counters (`ctx_recoveries`, `leaked_retries`,
//! `length_retries`, `bg_wait_retries`, `holistic_retries`, `dangling_retries`,
//! `auto_compactions`) as loose locals. They now live in one [`TurnLoopState`]
//! with named `MAX_*` caps and the decision heuristics as pure, unit-tested
//! functions. All thresholds and message texts are byte-identical to the
//! pre-split behavior.

use serde_json::Value;

/// v5.6.1: result text returned to the model when a call targeted a deferred
/// MCP tool that was never advertised, so the runtime could not dispatch it.
///
/// The dead-end is NOT silent in the runtime anymore (v5.6.0 activates schemas
/// on demand), but a call can still arrive for a name the runtime has never
/// seen: the model invented/renamed it, or an upstream stack dropped the
/// unadvertised function and the name leaked through text recovery. Returning
/// the catalog state makes the failure self-describing instead of the bare
/// `Unknown tool 'x'`, and tells the model exactly how to recover.
///
/// Pure rendering half: takes the deferred catalog / activated names and the
/// call arguments directly so it is unit-testable without a `TurnRunCtx`.
pub(super) fn deferred_dead_end_result(
    fn_name: &str,
    args_val: &Value,
    catalog: &[crate::tools::DeferredToolEntry],
    activated: &[String],
) -> String {
    let requested = args_val
        .get("query")
        .or_else(|| args_val.get("Query"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let hits = match &requested {
        Some(q) => crate::tools::search_deferred_tools(catalog, q),
        None => crate::tools::search_deferred_tools(catalog, ""),
    };
    let catalog_names: Vec<String> = catalog.iter().map(|d| d.exposed_name.clone()).collect();
    let activated = activated.to_vec();
    let mut out = format!(
        "Error: `{fn_name}` is not a callable tool — the runtime has no schema for it \
         (lazy MCP tools are only callable once their schema has been advertised)."
    );
    if let Some(q) = &requested {
        out.push_str(&format!(
            "\nCatalog search for `{q}` returned {} match(es): {}",
            hits.len(),
            if hits.is_empty() {
                "none".to_string()
            } else {
                hits.iter()
                    .map(|h| h["name"].as_str().unwrap_or("").to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ));
    }
    out.push_str(&format!(
        "\nDeferred catalog: {} | Already activated this turn: {}",
        if catalog_names.is_empty() {
            "(empty — nothing is deferred)".to_string()
        } else {
            catalog_names.join(", ")
        },
        if activated.is_empty() {
            "(none)".to_string()
        } else {
            activated.join(", ")
        }
    ));
    out.push_str(
        "\nRecovery: call the tool by its EXACT exposed name from the catalog, or \
         call `mcp_search` first to list the deferred catalog. Do not emulate an MCP \"\
         tool with run_command.",
    );
    out
}

/// A stream error looks like an upstream context-window overflow that a
/// compaction retry might fix (keyword match, intentionally loose).
pub(super) fn is_context_overflow_error(err: &str) -> bool {
    let low_e = err.to_ascii_lowercase();
    low_e.contains("context")
        || low_e.contains("too long")
        || low_e.contains("exceed")
        || low_e.contains("n_ctx")
        || low_e.contains("maximum")
}

/// A final text ending in a bare colon (and not a fenced block) is a dangling
/// "next step:" announcement with no tool call — worth one retry.
pub(super) fn is_dangling_colon_text(text: &str) -> bool {
    let trimmed = text.trim_end();
    trimmed.ends_with(':') && !trimmed.ends_with("```")
}

/// Per-turn recovery state: every bounded retry/compaction counter the tool
/// loop can consume, with the pre-split caps as named constants.
#[derive(Debug, Default)]
pub(super) struct TurnLoopState {
    /// Upstream context-overflow errors accepted for compaction retry.
    pub ctx_recoveries: u8,
    /// Truncated/unclosed leaked tool-call recovery attempts.
    pub leaked_retries: u8,
    /// `finish_reason=length`/truncation continuation attempts.
    pub length_retries: u8,
    /// Background-command wait rounds before giving up and proceeding.
    pub bg_wait_retries: u8,
    /// "plan steps incomplete" holistic re-prompt attempts.
    pub holistic_retries: u8,
    /// Dangling-colon re-prompt attempts.
    pub dangling_retries: u8,
    /// Threshold-triggered auto-compactions performed for this turn.
    pub auto_compactions: u8,
}

pub(super) const MAX_CTX_RECOVERIES: u8 = 4;
pub(super) const MAX_LEAKED_RETRIES: u8 = 3;
pub(super) const MAX_LENGTH_RETRIES: u8 = 2;
pub(super) const MAX_BG_WAIT_RETRIES: u8 = 16;
pub(super) const MAX_HOLISTIC_RETRIES: u8 = 4;
pub(super) const MAX_DANGLING_RETRIES: u8 = 2;
pub(super) const MAX_AUTO_COMPACTIONS: u8 = 6;

impl TurnLoopState {
    pub fn new() -> Self {
        Self::default()
    }

    /// An upstream context error may be retried after compaction while the
    /// budget remains (consumes one unit).
    pub fn try_ctx_recovery(&mut self) -> bool {
        if self.ctx_recoveries < MAX_CTX_RECOVERIES {
            self.ctx_recoveries += 1;
            true
        } else {
            false
        }
    }

    pub fn try_leaked_retry(&mut self) -> bool {
        if self.leaked_retries < MAX_LEAKED_RETRIES {
            self.leaked_retries += 1;
            true
        } else {
            false
        }
    }

    pub fn try_length_retry(&mut self) -> bool {
        if self.length_retries < MAX_LENGTH_RETRIES {
            self.length_retries += 1;
            true
        } else {
            false
        }
    }

    pub fn try_bg_wait(&mut self) -> bool {
        if self.bg_wait_retries < MAX_BG_WAIT_RETRIES {
            self.bg_wait_retries += 1;
            true
        } else {
            false
        }
    }

    pub fn try_holistic_retry(&mut self) -> bool {
        if self.holistic_retries < MAX_HOLISTIC_RETRIES {
            self.holistic_retries += 1;
            true
        } else {
            false
        }
    }

    pub fn try_dangling_retry(&mut self) -> bool {
        if self.dangling_retries < MAX_DANGLING_RETRIES {
            self.dangling_retries += 1;
            true
        } else {
            false
        }
    }

    pub fn try_auto_compaction(&mut self) -> bool {
        if self.auto_compactions < MAX_AUTO_COMPACTIONS {
            self.auto_compactions += 1;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::DeferredToolEntry;
    use serde_json::json;

    fn entry(name: &str, desc: &str) -> DeferredToolEntry {
        DeferredToolEntry {
            exposed_name: name.to_string(),
            description: desc.to_string(),
        }
    }

    #[test]
    fn context_overflow_detection_matches_upstream_wording() {
        assert!(is_context_overflow_error(
            "Error: prompt too long for n_ctx=8192"
        ));
        assert!(is_context_overflow_error("Context window exceeded"));
        assert!(is_context_overflow_error("Maximum tokens reached"));
        assert!(is_context_overflow_error("CONTEXTOVERFLOW"));
        assert!(!is_context_overflow_error("connection reset by peer"));
        assert!(!is_context_overflow_error("401 Unauthorized"));
    }

    #[test]
    fn dangling_colon_detection_ignores_fenced_and_clean_text() {
        assert!(is_dangling_colon_text("I will run the tests:"));
        assert!(is_dangling_colon_text("Next step:  "));
        assert!(!is_dangling_colon_text("```"));
        assert!(!is_dangling_colon_text(
            "Here you go:\n```rust\nlet x = 1;\n```"
        ));
        assert!(!is_dangling_colon_text("Done."));
        assert!(!is_dangling_colon_text(""));
    }

    #[test]
    fn loop_state_each_counter_is_bounded_and_independent() {
        let mut s = TurnLoopState::new();
        for i in 0..MAX_CTX_RECOVERIES {
            assert!(s.try_ctx_recovery(), "recovery {i} should fit");
        }
        assert!(!s.try_ctx_recovery());
        // Other budgets untouched by exhausting ctx recovery.
        assert!(s.try_leaked_retry());
        assert!(s.try_length_retry());
        assert!(s.try_bg_wait());
        assert!(s.try_holistic_retry());
        assert!(s.try_dangling_retry());
        assert!(s.try_auto_compaction());
    }

    #[test]
    fn loop_state_caps_match_pre_split_constants() {
        let mut s = TurnLoopState::new();
        let mut leaked = 0;
        while s.try_leaked_retry() {
            leaked += 1;
        }
        assert_eq!(leaked, 3);
        let mut len = 0;
        while s.try_length_retry() {
            len += 1;
        }
        assert_eq!(len, 2);
        let mut bg = 0;
        while s.try_bg_wait() {
            bg += 1;
        }
        assert_eq!(bg, 16);
        let mut hol = 0;
        while s.try_holistic_retry() {
            hol += 1;
        }
        assert_eq!(hol, 4);
        let mut dang = 0;
        while s.try_dangling_retry() {
            dang += 1;
        }
        assert_eq!(dang, 2);
        let mut comp = 0;
        while s.try_auto_compaction() {
            comp += 1;
        }
        assert_eq!(comp, 6);
    }

    #[test]
    fn dead_end_result_lists_catalog_and_activated_names() {
        let catalog = vec![
            entry("web_search", "Search the web"),
            entry("mailer_send", "Send mail"),
        ];
        let activated = vec!["mailer_send".to_string()];
        let out = deferred_dead_end_result("send_mail", &json!({}), &catalog, &activated);
        assert!(out.contains("`send_mail` is not a callable tool"));
        assert!(out.contains("web_search, mailer_send"));
        assert!(out.contains("Already activated this turn: mailer_send"));
        assert!(out.contains("mcp_search"));
        assert!(out.contains("Do not emulate"));
    }

    #[test]
    fn dead_end_result_with_query_shows_catalog_hits() {
        let catalog = vec![entry("web_search", "Search the web")];
        let out =
            deferred_dead_end_result("search_web", &json!({"query": "web search"}), &catalog, &[]);
        assert!(out.contains("Catalog search for `web search` returned"));
        assert!(out.contains("web_search"));
        assert!(out.contains("Already activated this turn: (none)"));
    }

    #[test]
    fn dead_end_result_empty_catalog_is_self_describing() {
        let out = deferred_dead_end_result("ghost_tool", &json!({}), &[], &[]);
        assert!(out.contains("(empty — nothing is deferred)"));
        assert!(out.contains("`ghost_tool`"));
    }
}
