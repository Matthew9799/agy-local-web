//! Autonomous subagent lifecycle, batch orchestration, steering, and cancellation.
//! Split 1:1 into `launch`, `task`, and `manage` (v5.22.0).

pub mod launch;
pub mod manage;
pub mod task;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::AgentManager;

/// RAII concurrency slot guard for `AgentManager::subagent_running_count`.
/// Guarantees the counter is decremented and waiting subagents are notified
/// even if a task is cancelled or panics.
pub(in crate::agent) struct SubagentSlotGuard {
    mgr: Arc<AgentManager>,
}

impl Drop for SubagentSlotGuard {
    fn drop(&mut self) {
        self.mgr
            .subagent_running_count
            .fetch_sub(1, Ordering::SeqCst);
        self.mgr.subagent_slot_notify.notify_waiters();
    }
}
