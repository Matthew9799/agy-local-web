//! Turn lifecycle state: queue, approvals, questions, cancellation, and
//! retention sweeps. Split from `runner.rs` (v5.19.0) so the state
//! bookkeeping is testable without the step loop.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::util::{lock_unpoison, now_ts};

use super::live_turn::{LiveTurn, LiveTurnOverlay};
use super::prompt::COMPACT_MARKER;
use super::runner::{
    MAX_CONV_LOCKS, MAX_LIVE_TRANSCRIPTS, MAX_RETAINED_FINISHED_TURNS, MAX_TURN_GENS,
    MAX_WF_CANCELLED,
};
use super::runner_common::MAX_TERM_LRU;
use super::AgentManager;
use crate::providers::get_internal_proxy_base_url;

pub(super) struct TurnDoneGuard {
    turn: Arc<Mutex<LiveTurn>>,
    armed: bool,
}

impl TurnDoneGuard {
    pub(super) fn new(turn: Arc<Mutex<LiveTurn>>) -> Self {
        Self { turn, armed: true }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TurnDoneGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut g = lock_unpoison(&self.turn);
        if !g.done {
            g.done = true;
            g.file_snapshots.clear();
            g.emit(
                "error",
                json!({
                    "status": "error",
                    "message": "Turn aborted unexpectedly",
                }),
            );
        }
    }
}

impl AgentManager {
    pub fn conv_lock(&self, cid: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = lock_unpoison(&self.conv_locks);
        if locks.len() >= MAX_CONV_LOCKS && !locks.contains_key(cid) {
            locks.retain(|_, v| Arc::strong_count(v) > 1 || v.try_lock().is_err());
        }
        locks
            .entry(cid.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(super) fn has_queued_prompt(&self, cid: &str) -> bool {
        lock_unpoison(&self.queues)
            .get(cid)
            .map(|q| !q.is_empty())
            .unwrap_or(false)
    }

    pub fn touch_activity(&self) {
        *lock_unpoison(&self.last_activity_ts) = now_ts();
    }

    pub fn last_activity_ts(&self) -> f64 {
        *lock_unpoison(&self.last_activity_ts)
    }

    pub fn active_turns_count(&self) -> usize {
        *lock_unpoison(&self.active_turns)
    }

    pub fn held_subagent_locks_count(&self) -> usize {
        lock_unpoison(&self.held_subagent_locks).len()
    }

    pub fn is_running(&self, cid: &str) -> bool {
        if let Some(t) = lock_unpoison(&self.turns).get(cid).cloned() {
            return !lock_unpoison(&t).done;
        }
        false
    }

    pub fn get_turn_gen(&self, cid: &str) -> u64 {
        lock_unpoison(&self.turn_gens)
            .get(cid)
            .copied()
            .unwrap_or(0)
    }

    pub fn get_live_turn(&self, cid: &str) -> Option<Arc<Mutex<LiveTurn>>> {
        lock_unpoison(&self.turns).get(cid).cloned()
    }

    pub fn live_turn_msg_overlay(&self, cid: &str) -> Option<LiveTurnOverlay> {
        let t = self.get_live_turn(cid)?;
        let g = lock_unpoison(&t);
        if g.done {
            return None;
        }
        Some((
            g.assistant_msg_id.clone(),
            g.content.clone(),
            g.thinking.clone(),
            g.tools.clone(),
            g.build_live_segments(),
        ))
    }

    pub fn get_queue(&self, cid: &str) -> Vec<String> {
        lock_unpoison(&self.queues)
            .get(cid)
            .map(|q| q.iter().map(|(p, _)| p.clone()).collect())
            .unwrap_or_default()
    }

    pub fn clear_queue(&self, cid: &str) {
        lock_unpoison(&self.queues).remove(cid);
        if let Some(t) = lock_unpoison(&self.turns).get(cid).cloned() {
            let mut g = lock_unpoison(&t);
            if !g.done {
                g.interrupt_for_queue = false;
                g.interrupted_for_queue = false;
                g.emit("queue_update", json!({"queue": []}));
            }
        }
    }

    pub fn list_pending_approvals(&self, cid: &str) -> Vec<Value> {
        lock_unpoison(&self.approvals)
            .values()
            .filter(|a| a.conversation_id == cid)
            .map(|a| a.to_public_json())
            .collect()
    }

    pub fn approval_conversation_id(&self, approval_id: &str) -> Option<String> {
        lock_unpoison(&self.approvals)
            .get(approval_id)
            .map(|a| a.conversation_id.clone())
    }

    pub fn question_conversation_id(&self, question_id: &str) -> Option<String> {
        lock_unpoison(&self.pending_questions)
            .get(question_id)
            .map(|q| q.conversation_id.clone())
    }

    pub fn resolve_approval(&self, approval_id: &str, approved: bool) -> bool {
        let item = lock_unpoison(&self.approvals).remove(approval_id);
        let Some(ap) = item else {
            return false;
        };
        let ok = ap.resolve(approved);
        if let Some(t) = lock_unpoison(&self.turns).get(&ap.conversation_id).cloned() {
            lock_unpoison(&t).emit(
                "approval_resolved",
                json!({"approval_id": approval_id, "approved": approved}),
            );
        }
        ok
    }

    pub fn list_pending_questions(&self, cid: &str) -> Vec<Value> {
        lock_unpoison(&self.pending_questions)
            .values()
            .filter(|q| q.conversation_id == cid)
            .map(|q| q.to_public_json())
            .collect()
    }

    pub fn resolve_question(&self, question_id: &str, answer: Option<Value>) -> bool {
        let item = lock_unpoison(&self.pending_questions).remove(question_id);
        let Some(pq) = item else {
            return false;
        };
        let answered = answer.is_some();
        let ok = pq.resolve(answer);
        if let Some(t) = lock_unpoison(&self.turns).get(&pq.conversation_id).cloned() {
            lock_unpoison(&t).emit(
                "question_resolved",
                json!({
                    "question_id": question_id,
                    "answered": answered,
                    "skipped": !answered,
                }),
            );
        }
        ok
    }

    pub fn start_or_queue(
        self: &Arc<Self>,
        cid: &str,
        raw_prompt: &str,
    ) -> (bool, Option<JoinHandle<()>>) {
        self.touch_activity();
        let force_compact = raw_prompt.starts_with(COMPACT_MARKER);
        let prompt = if force_compact {
            raw_prompt[COMPACT_MARKER.len()..].trim_start().to_string()
        } else {
            raw_prompt.to_string()
        };

        let mut turns_guard = lock_unpoison(&self.turns);
        if let Some(existing) = turns_guard.get(cid).cloned() {
            let mut g = lock_unpoison(&existing);
            if !g.done && !g.cancelled {
                let mut qs = lock_unpoison(&self.queues);
                let q = qs.entry(cid.to_string()).or_default();
                if q.len() < 16 {
                    q.push_back((prompt.clone(), force_compact));
                }
                let queue_view: Vec<String> = q.iter().map(|(p, _)| p.clone()).collect();
                drop(qs);
                g.interrupt_for_queue = true;
                g.emit("queue_update", json!({"queue": queue_view}));
                if g.running_tools == 0 {
                    g.interrupted_for_queue = true;
                    g.cancel_notify.notify_waiters();
                }
                return (true, None);
            }
        }

        let gen = {
            let mut gens = lock_unpoison(&self.turn_gens);
            let next = gens.get(cid).copied().unwrap_or(0) + 1;
            if gens.len() >= MAX_TURN_GENS && !gens.contains_key(cid) {
                gens.retain(|k, _| turns_guard.contains_key(k));
            }
            gens.insert(cid.to_string(), next);
            next
        };

        let turn = Arc::new(Mutex::new(LiveTurn::new(cid, gen, &prompt, force_compact)));
        turns_guard.insert(cid.to_string(), turn.clone());
        // Hold `turns_guard` while consuming any cancel tombstone (lock order:
        // turns -> cancel_tombstones) to eliminate TOCTOU race with cancel_turn.
        {
            let mut tombstones = lock_unpoison(&self.cancel_tombstones);
            if let Some(&ts) = tombstones.get(cid) {
                tombstones.remove(cid);
                if now_ts() - ts <= 3.0 {
                    let mut g = lock_unpoison(&turn);
                    g.cancelled = true;
                    g.cancel_notify.notify_waiters();
                }
            }
        }
        drop(turns_guard);

        let this = self.clone();
        let cid_s = cid.to_string();
        let handle = tokio::spawn(async move {
            this.drive_conversation_turns(cid_s, turn).await;
        });
        (false, Some(handle))
    }

    /// Atomically enqueue `prompt` ONLY if `cid` currently has an active,
    /// non-done, non-cancelled turn. Returns `true` when queued.
    pub fn queue_if_running(&self, cid: &str, raw_prompt: &str) -> bool {
        let force_compact = raw_prompt.starts_with(COMPACT_MARKER);
        let prompt = if force_compact {
            raw_prompt[COMPACT_MARKER.len()..].trim_start().to_string()
        } else {
            raw_prompt.to_string()
        };
        let turns_guard = lock_unpoison(&self.turns);
        let Some(existing) = turns_guard.get(cid).cloned() else {
            return false;
        };
        let mut g = lock_unpoison(&existing);
        if g.done || g.cancelled {
            return false;
        }
        let mut qs = lock_unpoison(&self.queues);
        let q = qs.entry(cid.to_string()).or_default();
        if q.len() < 16 {
            q.push_back((prompt, force_compact));
        }
        let queue_view: Vec<String> = q.iter().map(|(p, _)| p.clone()).collect();
        drop(qs);
        g.interrupt_for_queue = true;
        g.emit("queue_update", json!({"queue": queue_view}));
        if g.running_tools == 0 {
            g.interrupted_for_queue = true;
            g.cancel_notify.notify_waiters();
        }
        true
    }

    pub fn cancel_turn(&self, cid: &str) -> bool {
        self.cancel_turn_inner(cid, true)
    }

    /// Cancel every unfinished turn (shutdown drain). Reuses `cancel_turn`,
    /// which flags the turn, notifies `cancel_notify`, terminates background
    /// shells, and resolves pending approvals/questions. No tombstones are
    /// recorded, so a restart never self-cancels a fresh turn.
    pub fn cancel_all_turns(&self) {
        let cids: Vec<String> = lock_unpoison(&self.turns).keys().cloned().collect();
        for cid in cids {
            self.cancel_turn_inner(&cid, false);
        }
    }

    pub(super) fn cancel_turn_inner(&self, cid: &str, record_tombstone: bool) -> bool {
        let mut visited = std::collections::HashSet::new();
        self.cancel_turn_visited(cid, record_tombstone, &mut visited)
    }

    pub(super) fn cancel_turn_visited(
        &self,
        cid: &str,
        record_tombstone: bool,
        visited: &mut std::collections::HashSet<String>,
    ) -> bool {
        if !visited.insert(cid.to_string()) {
            return false;
        }
        lock_unpoison(&self.queues).remove(cid);
        let mut canceled_any = false;
        {
            let turns_guard = lock_unpoison(&self.turns);
            if let Some(t) = turns_guard.get(cid).cloned() {
                let mut g = lock_unpoison(&t);
                if !g.done {
                    let turn_id = g.turn_id.clone();
                    g.cancelled = true;
                    g.cancel_notify.notify_waiters();
                    self.shell_pool.terminate_turn_bg(&turn_id);
                    canceled_any = true;
                }
            }
            if !canceled_any && record_tombstone {
                // Hold `turns_guard` across tombstone insertion (lock order:
                // turns -> cancel_tombstones) so start_or_queue cannot sneak past.
                let mut tombs = lock_unpoison(&self.cancel_tombstones);
                let now = now_ts();
                tombs.retain(|_, ts| now - *ts <= 3.0);
                if tombs.len() >= 512 && !tombs.contains_key(cid) {
                    if let Some(oldest_k) = tombs
                        .iter()
                        .min_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
                        .map(|(k, _)| k.clone())
                    {
                        tombs.remove(&oldest_k);
                    }
                }
                tombs.insert(cid.to_string(), now);
            }
        }
        // Cancel any active subagent runs spawned from this conversation immediately.
        // Guarded by `visited` so parent/child cycles can never recurse infinitely.
        for sr in self.db.subagent_runs_list(Some(cid), 64, "") {
            if matches!(sr["status"].as_str(), Some("queued" | "running")) {
                if let Some(rid) = sr["id"].as_str() {
                    self.cancel_subagent_visited(rid, visited);
                }
            }
        }
        let ids: Vec<String> = lock_unpoison(&self.approvals)
            .iter()
            .filter(|(_, a)| a.conversation_id == cid)
            .map(|(k, _)| k.clone())
            .collect();
        for aid in ids {
            self.resolve_approval(&aid, false);
        }
        let qids: Vec<String> = lock_unpoison(&self.pending_questions)
            .iter()
            .filter(|(_, q)| q.conversation_id == cid)
            .map(|(k, _)| k.clone())
            .collect();
        for qid in qids {
            self.resolve_question(&qid, None);
        }
        canceled_any
    }

    pub fn reset_conversation(&self, cid: &str) {
        self.cancel_turn_inner(cid, false);
        lock_unpoison(&self.cancel_tombstones).remove(cid);
        self.invalidate_live_transcript(cid);
        super::kv_diag::clear_conv(cid);
        {
            let mut locks = lock_unpoison(&self.conv_locks);
            if locks
                .get(cid)
                .map(|v| Arc::strong_count(v) == 1)
                .unwrap_or(false)
            {
                locks.remove(cid);
            }
        }
        if let Some(tid) = lock_unpoison(&self.term_lru).remove(cid) {
            self.shell_pool.kill_term(&tid);
        }
    }

    pub fn sweep_finished_turns(&self) {
        const TURN_RETENTION_SECS: f64 = 2.0 * 3600.0;
        let now = now_ts();
        let cids: Vec<String> = lock_unpoison(&self.turns).keys().cloned().collect();
        for cid in cids {
            let is_done = {
                let g = lock_unpoison(&self.turns).get(&cid).cloned();
                match g {
                    None => false,
                    Some(t) => lock_unpoison(&t).done,
                }
            };
            if !is_done {
                lock_unpoison(&self.turn_done_since).remove(&cid);
                continue;
            }
            let first_done = *lock_unpoison(&self.turn_done_since)
                .entry(cid.clone())
                .or_insert(now);
            if now - first_done >= TURN_RETENTION_SECS {
                let mut turns = lock_unpoison(&self.turns);
                let still_done = turns
                    .get(&cid)
                    .map(|t| lock_unpoison(t).done)
                    .unwrap_or(false);
                if still_done {
                    turns.remove(&cid);
                    lock_unpoison(&self.turn_done_since).remove(&cid);
                }
            }
        }
        // Cap total retained finished turns (evict oldest first).
        {
            let mut done_entries: Vec<(String, f64)> = {
                let done_since = lock_unpoison(&self.turn_done_since);
                done_since.iter().map(|(k, v)| (k.clone(), *v)).collect()
            };
            if done_entries.len() > MAX_RETAINED_FINISHED_TURNS {
                done_entries.sort_by(|a, b| a.1.total_cmp(&b.1));
                let to_drop = done_entries.len() - MAX_RETAINED_FINISHED_TURNS;
                let mut turns = lock_unpoison(&self.turns);
                let mut done_since = lock_unpoison(&self.turn_done_since);
                for (cid, _) in done_entries.into_iter().take(to_drop) {
                    let still_done = turns
                        .get(&cid)
                        .map(|t| lock_unpoison(t).done)
                        .unwrap_or(false);
                    if still_done {
                        turns.remove(&cid);
                        done_since.remove(&cid);
                    }
                }
            }
        }
        // Prune expired cancel tombstones (TTL = 10s).
        lock_unpoison(&self.cancel_tombstones).retain(|_, ts| now - *ts <= 10.0);
        {
            let mut lts = lock_unpoison(&self.live_transcripts);
            if lts.len() > MAX_LIVE_TRANSCRIPTS {
                let active: HashSet<String> = lock_unpoison(&self.turns).keys().cloned().collect();
                lts.retain(|k, _| active.contains(k));
                if lts.len() > MAX_LIVE_TRANSCRIPTS {
                    let drop_keys: Vec<String> = lts
                        .keys()
                        .take(lts.len() - MAX_LIVE_TRANSCRIPTS)
                        .cloned()
                        .collect();
                    for k in drop_keys {
                        lts.remove(&k);
                    }
                }
            }
        }
        {
            let active: HashSet<String> = lock_unpoison(&self.turns).keys().cloned().collect();
            let mut locks = lock_unpoison(&self.conv_locks);
            if locks.len() > MAX_CONV_LOCKS {
                locks.retain(|k, v| {
                    active.contains(k) || Arc::strong_count(v) > 1 || v.try_lock().is_err()
                });
            }
            let mut gens = lock_unpoison(&self.turn_gens);
            if gens.len() > MAX_TURN_GENS {
                gens.retain(|k, _| active.contains(k));
            }
            let mut tlru = lock_unpoison(&self.term_lru);
            if tlru.len() > MAX_TERM_LRU {
                tlru.retain(|k, _| active.contains(k));
            }
            let running_wfs = lock_unpoison(&self.workflows_running).clone();
            let mut wf_canc = lock_unpoison(&self.workflows_cancelled);
            if wf_canc.len() > MAX_WF_CANCELLED {
                wf_canc.retain(|k| running_wfs.contains(k));
            }
        }
    }

    pub fn get_internal_proxy_info(&self) -> String {
        get_internal_proxy_base_url()
    }
}
