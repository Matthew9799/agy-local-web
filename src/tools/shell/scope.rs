//! Persistent-terminal scope tracking for a single agent turn.
use crate::tools::shell::exec::BgCmdState;
use crate::util::lock_unpoison;
use std::collections::HashMap;
use std::process::{Child, ChildStdin};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

pub struct PersistentTerm {
    pub child: Child,
    pub stdin: Arc<Mutex<ChildStdin>>,
    pub output_buf: Arc<Mutex<String>>,
    pub output_notify: Arc<(Mutex<()>, Condvar)>,
    pub last_cwd: String,
    pub created_at: Instant,
    pub last_used: Instant,
    pub exec_lock: Arc<Mutex<()>>,
}

#[derive(Clone, Default)]
pub struct ShellPool {
    pub(super) terms: Arc<Mutex<HashMap<String, PersistentTerm>>>,
    pub(super) bg_tasks: Arc<Mutex<HashMap<String, Arc<Mutex<BgCmdState>>>>>,
    /// v5.8.1: turn_id -> active background command IDs. Used to terminate a
    /// conversation's long-running shell commands when the user stops or steers
    /// the turn, without waiting for the shell's own synchronous wait deadline.
    pub(super) turn_bg: Arc<Mutex<HashMap<String, std::collections::HashSet<String>>>>,
}

/// v5.8.1: per-turn background-command registration guard. `run_command` records
/// each generated `CommandId` synchronously before entering the wait loop, so
/// `ShellPool::terminate_turn_bg` can kill the child process immediately on
/// cancel/steer. The registry entry is removed when the tool call finishes.
/// Owns a `ShellPool` clone (all fields are `Arc`, so this is a cheap handle)
/// so the scope can be moved into a `spawn_blocking` closure.
#[derive(Clone)]
pub struct TurnShellScope {
    shell_pool: ShellPool,
    turn_id: String,
    owner_scope: String,
    bg_ids: Vec<String>,
}

impl TurnShellScope {
    pub fn new(shell_pool: &ShellPool, turn_id: &str) -> Self {
        Self {
            shell_pool: shell_pool.clone(),
            turn_id: turn_id.to_string(),
            owner_scope: String::new(),
            bg_ids: Vec::new(),
        }
    }

    pub fn with_owner_scope(mut self, owner_scope: &str) -> Self {
        self.owner_scope = owner_scope.to_string();
        self
    }

    pub fn owner_scope(&self) -> &str {
        &self.owner_scope
    }

    pub(super) fn register_bg(&mut self, id: &str) {
        if self.bg_ids.iter().any(|x| x == id) {
            return;
        }
        self.bg_ids.push(id.to_string());
        if let Ok(mut guard) = self.shell_pool.turn_bg.lock() {
            guard
                .entry(self.turn_id.clone())
                .or_default()
                .insert(id.to_string());
        }
    }
}

impl Drop for TurnShellScope {
    fn drop(&mut self) {
        // Keep still-running background commands registered in `turn_bg` so
        // `terminate_turn_bg` kills them on turn cancel. Only drop completed IDs.
        let bg_tasks = lock_unpoison(&self.shell_pool.bg_tasks);
        if let Ok(mut guard) = self.shell_pool.turn_bg.lock() {
            if let Some(set) = guard.get_mut(&self.turn_id) {
                for id in &self.bg_ids {
                    let still_running = bg_tasks
                        .get(id)
                        .map(|s| !lock_unpoison(s).done)
                        .unwrap_or(false);
                    if !still_running {
                        set.remove(id);
                    }
                }
                if set.is_empty() {
                    guard.remove(&self.turn_id);
                }
            }
        }
    }
}
