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
pub(super) const TOOL_TARGET_THRASH_WARN_AT: u8 = 3;
pub(super) const TOOL_TARGET_THRASH_BLOCK_AT: u8 = 4;

/// Deterministic repeated-failure circuit breaker for tool calls within a turn.
/// Tracks BOTH exact `(tool, args)` loops (warn 2 / block 3) AND semantic
/// thrashing on the same `(tool, primary_target)` with slightly tweaked args
/// (warn 3 / block 4, `M17`/`P1-1`).
#[derive(Debug, Default)]
pub(super) struct ToolLoopBreaker {
    fail_counts: std::collections::HashMap<String, u8>,
    target_fail_counts: std::collections::HashMap<String, u8>,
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

    fn target_signature(fn_name: &str, args: &serde_json::Value) -> Option<String> {
        let low = fn_name.to_ascii_lowercase();
        let target = crate::tools::extract_raw_path(args)
            .or_else(|| {
                args.get("CommandLine")
                    .or_else(|| args.get("command"))
                    .or_else(|| args.get("cmd"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.split_whitespace().next().unwrap_or(""))
            })
            .or_else(|| {
                args.get("url")
                    .or_else(|| args.get("URL"))
                    .or_else(|| args.get("Query"))
                    .or_else(|| args.get("query"))
                    .and_then(|v| v.as_str())
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let clipped: String = target.chars().take(96).collect();
        Some(format!("{low}@{clipped}"))
    }

    /// Check before executing a tool call. Returns `Some(breaker_msg)` if this
    /// exact `(tool, args)` already failed `TOOL_LOOP_BLOCK_AT` times OR the
    /// same `(tool, target)` thrashed `TOOL_TARGET_THRASH_BLOCK_AT` times.
    pub fn check_blocked(&self, fn_name: &str, args: &serde_json::Value) -> Option<String> {
        let sig = Self::call_signature(fn_name, args);
        let count = self.fail_counts.get(&sig).copied().unwrap_or(0);
        if count >= TOOL_LOOP_BLOCK_AT {
            return Some(format!(
                "Circuit breaker: `{fn_name}` with identical arguments already failed {count} times in this turn. Execution blocked — switch tools, modify the arguments, inspect missing state, or report the blocker to the user."
            ));
        }
        if let Some(tsig) = Self::target_signature(fn_name, args) {
            let tcount = self.target_fail_counts.get(&tsig).copied().unwrap_or(0);
            if tcount >= TOOL_TARGET_THRASH_BLOCK_AT {
                return Some(format!(
                    "Circuit breaker: `{fn_name}` failed {tcount} consecutive times against the same target in this turn. Execution blocked — inspect current file/state with a read tool, switch strategy, or report the blocker."
                ));
            }
        }
        None
    }

    /// Record a tool result. On success, clears failure counters for this
    /// signature and target. On failure at or above warn thresholds, returns a
    /// concise actionable notice (appended OUTSIDE `<untrusted_tool_output>`
    /// inside `<agy_harness_notice>`).
    pub fn record_outcome(
        &mut self,
        fn_name: &str,
        args: &serde_json::Value,
        is_error: bool,
        err_preview: &str,
    ) -> Option<String> {
        let sig = Self::call_signature(fn_name, args);
        let tsig = Self::target_signature(fn_name, args);
        if !is_error {
            self.fail_counts.remove(&sig);
            if let Some(ts) = tsig {
                self.target_fail_counts.remove(&ts);
            }
            return None;
        }
        let count = self.fail_counts.entry(sig).or_insert(0);
        *count = count.saturating_add(1);
        let tcount = if let Some(ts) = tsig {
            let tc = self.target_fail_counts.entry(ts).or_insert(0);
            *tc = tc.saturating_add(1);
            *tc
        } else {
            0
        };
        let head: String = err_preview
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(120)
            .collect();
        if *count >= TOOL_LOOP_WARN_AT {
            Some(format!(
                "Circuit breaker warning: `{fn_name}` failed identically {count} times ({head}). Change strategy, inspect missing state, or report the blocker before retrying."
            ))
        } else if tcount >= TOOL_TARGET_THRASH_WARN_AT {
            Some(format!(
                "Circuit breaker warning: `{fn_name}` failed {tcount} consecutive times on the same target ({head}). Re-read the target or pivot strategy before retrying."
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

    #[test]
    fn tool_loop_breaker_catches_semantic_target_thrashing() {
        let mut b = ToolLoopBreaker::new();
        let a1 = serde_json::json!({"path": "src/main.rs", "Target": "v1", "Replacement": "x"});
        let a2 = serde_json::json!({"path": "src/main.rs", "Target": "v2", "Replacement": "x"});
        let a3 = serde_json::json!({"path": "src/main.rs", "Target": "v3", "Replacement": "x"});
        let a4 = serde_json::json!({"path": "src/main.rs", "Target": "v4", "Replacement": "x"});
        assert!(b
            .record_outcome("edit_file", &a1, true, "Error: target not found")
            .is_none());
        assert!(b
            .record_outcome("edit_file", &a2, true, "Error: target not found")
            .is_none());
        // 3rd failure on same (tool, target) with tweaked args triggers semantic warning.
        let warn = b.record_outcome("edit_file", &a3, true, "Error: target not found");
        assert!(
            warn.as_deref()
                .unwrap_or("")
                .contains("Circuit breaker warning"),
            "expected semantic thrash warning on 3rd failure: {warn:?}"
        );
        assert!(b.check_blocked("edit_file", &a4).is_none());
        // 4th failure on same (tool, target) blocks subsequent attempts on that target.
        let w4 = b.record_outcome("edit_file", &a4, true, "Error: target not found");
        assert!(w4.is_some());
        let a5 = serde_json::json!({"path": "src/main.rs", "Target": "v5", "Replacement": "x"});
        let blk = b.check_blocked("edit_file", &a5);
        assert!(
            blk.as_deref().unwrap_or("").starts_with("Circuit breaker:"),
            "expected semantic target block after 4 failures: {blk:?}"
        );
        // Different target path is NOT blocked.
        let other = serde_json::json!({"path": "src/lib.rs", "Target": "v1", "Replacement": "x"});
        assert!(b.check_blocked("edit_file", &other).is_none());
        // Success on src/main.rs clears target thrash counter.
        assert!(b.record_outcome("edit_file", &a5, false, "").is_none());
        assert!(b.check_blocked("edit_file", &a5).is_none());
    }
}
