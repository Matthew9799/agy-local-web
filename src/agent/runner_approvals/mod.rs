//! Interactive human-in-the-loop prompts for the turn loop: approval gating
//! for file-mutating / non-allowlisted tools, `ask_user` question cards, and
//! the live-turn diff/file-change bookkeeping that feeds the UI.
//! Split 1:1 into `execute`, `approvals`, `questions`, and `file_changes` (v5.22.0).

pub mod approvals;
pub mod execute;
pub mod file_changes;
pub mod questions;

use std::sync::Mutex;

use crate::util::lock_unpoison;

/// Approval prompts time out to DENY after this long (deny-by-default; see
/// docs/THREAT_MODEL.md). Questions get a longer grace window.
pub(super) const APPROVAL_TIMEOUT_SECS: u64 = 300;
pub(super) const QUESTION_TIMEOUT_SECS: u64 = 600;

/// RAII guard keeping the `active_turns` counter honest even on panic/unwind.
pub(super) struct ActiveTurnGuard<'a>(pub &'a Mutex<usize>);

impl Drop for ActiveTurnGuard<'_> {
    fn drop(&mut self) {
        let mut cnt = lock_unpoison(self.0);
        *cnt = cnt.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_and_question_timeouts_match_threat_model() {
        // Deny-by-default approval window; questions get the longer grace.
        assert_eq!(APPROVAL_TIMEOUT_SECS, 300);
        assert_eq!(QUESTION_TIMEOUT_SECS, 600);
        const _: () = assert!(QUESTION_TIMEOUT_SECS > APPROVAL_TIMEOUT_SECS);
    }

    #[test]
    fn active_turn_guard_decrements_on_drop() {
        let counter = Mutex::new(3usize);
        {
            let _g = ActiveTurnGuard(&counter);
            assert_eq!(*lock_unpoison(&counter), 3);
        }
        assert_eq!(*lock_unpoison(&counter), 2);
    }

    #[test]
    fn active_turn_guard_never_underflows() {
        let counter = Mutex::new(0usize);
        {
            let _g = ActiveTurnGuard(&counter);
        }
        assert_eq!(*lock_unpoison(&counter), 0);
    }
}
