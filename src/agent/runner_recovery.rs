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
}
