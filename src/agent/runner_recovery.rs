//! Per-turn loop-recovery bookkeeping and pure heuristics for the tool loop.
//!
//! Extracted from runner.rs (v5.6.2 module split): the turn loop used to carry
//! seven independent retry counters (`ctx_recoveries`, `leaked_retries`,
//! `length_retries`, `bg_wait_retries`, `holistic_retries`, `dangling_retries`,
//! `auto_compactions`) as loose locals. They now live in one [`TurnLoopState`]
//! with named `MAX_*` caps and the decision heuristics as pure, unit-tested
//! functions. All thresholds and message texts are byte-identical to the
//! pre-split behavior.

/// A stream error looks like an upstream context-window overflow that a
/// compaction retry might fix (keyword match, intentionally loose).
pub(super) fn is_context_overflow_error(err: &str) -> bool {
    let low_e = err.to_ascii_lowercase();
    low_e.contains("context length")
        || low_e.contains("context window")
        || low_e.contains("context size")
        || low_e.contains("context overflow")
        || low_e.contains("contextoverflow")
        || low_e.contains("context_overflow")
        || low_e.contains("maximum context")
        || low_e.contains("maximum tokens")
        || low_e.contains("prompt is too long")
        || low_e.contains("too many tokens")
        || low_e.contains("token limit")
        || low_e.contains("n_ctx")
        || low_e.contains("exceeds the available context")
        || low_e.contains("exceed_context_size_error")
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
pub(super) const TOOL_LOOP_WARN_AT: u8 = 2;
pub(super) const TOOL_LOOP_BLOCK_AT: u8 = 3;

/// Deterministic repeated-failure circuit breaker for tool calls within a turn.
/// Stops models (especially quantized local models) from retrying identical
/// failing calls indefinitely without relying on prompt prose alone.
#[derive(Debug, Default)]
pub(super) struct ToolLoopBreaker {
    fail_counts: std::collections::HashMap<String, u8>,
}

impl ToolLoopBreaker {
    pub fn new() -> Self {
        Self::default()
    }

    fn call_signature(fn_name: &str, args: &serde_json::Value) -> String {
        let low = fn_name.to_ascii_lowercase();
        let canonical = serde_json::to_string(args).unwrap_or_default();
        format!("{low}:{canonical}")
    }

    /// Check before executing a tool call. Returns `Some(breaker_msg)` if this
    /// exact `(tool, args)` signature has already failed `TOOL_LOOP_BLOCK_AT` times.
    pub fn check_blocked(&self, fn_name: &str, args: &serde_json::Value) -> Option<String> {
        let sig = Self::call_signature(fn_name, args);
        let count = self.fail_counts.get(&sig).copied().unwrap_or(0);
        if count >= TOOL_LOOP_BLOCK_AT {
            Some(format!(
                "Circuit breaker: `{fn_name}` with identical arguments already failed {count} times in this turn. Execution blocked — switch tools, modify the arguments, inspect missing state, or report the blocker to the user."
            ))
        } else {
            None
        }
    }

    /// Record a tool result. On success, clears the failure counter for this
    /// signature. On failure at or above `TOOL_LOOP_WARN_AT`, returns a concise
    /// actionable notice to append to the tool result.
    pub fn record_outcome(
        &mut self,
        fn_name: &str,
        args: &serde_json::Value,
        is_error: bool,
        err_preview: &str,
    ) -> Option<String> {
        let sig = Self::call_signature(fn_name, args);
        if !is_error {
            self.fail_counts.remove(&sig);
            return None;
        }
        let count = self.fail_counts.entry(sig).or_insert(0);
        *count = count.saturating_add(1);
        if *count >= TOOL_LOOP_WARN_AT {
            let head: String = err_preview
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(120)
                .collect();
            Some(format!(
                "Circuit breaker warning: `{fn_name}` failed identically {count} times ({head}). Do not repeat this call unchanged — change strategy, inspect missing state, or report the blocker."
            ))
        } else {
            None
        }
    }
}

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
        assert!(!is_context_overflow_error(
            "429 rate limit exceeded: quota exhausted"
        ));
        assert!(!is_context_overflow_error(
            "SSE response body exceeded 4 MiB limit"
        ));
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
    fn tool_loop_breaker_warns_at_two_and_blocks_at_three() {
        let mut b = ToolLoopBreaker::new();
        let args = serde_json::json!({"path": "foo.rs", "Target": "a", "Replacement": "b"});
        assert!(b.check_blocked("edit_file", &args).is_none());
        assert!(b
            .record_outcome("edit_file", &args, true, "Error: target not found")
            .is_none());
        let w = b.record_outcome("edit_file", &args, true, "Error: target not found");
        assert!(w
            .as_deref()
            .unwrap_or("")
            .contains("Circuit breaker warning"));
        assert!(b.check_blocked("edit_file", &args).is_none());
        let w3 = b.record_outcome("edit_file", &args, true, "Error: target not found");
        assert!(w3.is_some());
        let blk = b.check_blocked("edit_file", &args);
        assert!(blk.as_deref().unwrap_or("").starts_with("Circuit breaker:"));
        // Success resets counter.
        assert!(b.record_outcome("edit_file", &args, false, "").is_none());
        assert!(b.check_blocked("edit_file", &args).is_none());
    }
}
