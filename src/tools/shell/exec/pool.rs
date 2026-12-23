//! ShellPool lifecycle: sweep, construction, terminal kill, and run_command dispatch.
//! Split 1:1 from `exec.rs` (v5.22.0).

use crate::tools::shell::scope::{PersistentTerm, ShellPool, TurnShellScope};
use crate::util::lock_unpoison;
use serde_json::Value;

use super::super::guards::kill_pgid_or_pid;
use super::common::{BG_MAX_RUNTIME, BG_TASK_GRACE};

impl ShellPool {
    /// Prune finished bg tasks older than the grace window and exited/idle persistent terminals.
    pub fn sweep_bg_tasks(&self) {
        let expired_running: Vec<String> = {
            let mut pool = lock_unpoison(&self.bg_tasks);
            let mut kill_ids = Vec::new();
            pool.retain(|id, s| {
                let g = lock_unpoison(s);
                if g.done {
                    return g.finished_at.unwrap_or(g.created_at).elapsed() < BG_TASK_GRACE;
                }
                if g.created_at.elapsed() >= BG_MAX_RUNTIME {
                    kill_ids.push(id.clone());
                }
                true
            });
            kill_ids
        };
        for id in expired_running {
            self.terminate_bg(&id);
        }

        let mut terms_to_kill: Vec<PersistentTerm> = Vec::new();
        {
            let mut terms = lock_unpoison(&self.terms);
            let mut expired_tids = Vec::new();
            terms.retain(|tid, t| {
                if matches!(t.child.try_wait(), Ok(Some(_))) {
                    return false;
                }
                if t.last_used.elapsed() >= BG_TASK_GRACE {
                    expired_tids.push(tid.clone());
                }
                true
            });
            for tid in expired_tids {
                if let Some(t) = terms.remove(&tid) {
                    terms_to_kill.push(t);
                }
            }
        }
        for mut t in terms_to_kill {
            let pid = t.child.id();
            kill_pgid_or_pid(pid, libc::SIGKILL);
            let _ = t.child.kill();
            let _ = t.child.wait();
        }
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn kill_term(&self, tid: &str) {
        if let Some(mut t) = lock_unpoison(&self.terms).remove(tid) {
            let pid = t.child.id();
            kill_pgid_or_pid(pid, libc::SIGKILL);
            let _ = t.child.kill();
            let _ = t.child.wait();
        }
    }

    pub fn run_command(
        &self,
        args: &Value,
        workspace: &str,
        default_persistent_id: Option<&str>,
    ) -> (String, Option<String>) {
        self.run_command_inner(args, workspace, default_persistent_id, None)
    }

    pub fn run_command_with_turn_scope(
        &self,
        args: &Value,
        workspace: &str,
        default_persistent_id: Option<&str>,
        turn_scope: Option<&mut TurnShellScope>,
    ) -> (String, Option<String>) {
        self.run_command_inner(args, workspace, default_persistent_id, turn_scope)
    }
}
