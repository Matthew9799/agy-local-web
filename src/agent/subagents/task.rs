//! Subagent task runner: acquire_subagent_slot and run_subagent_task. Split 1:1 from `subagents.rs` (v5.22.0).

use std::sync::atomic::{AtomicBool, Ordering};

use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use crate::config::load_config_cached;

use crate::strata::get_full_status_cached;

use crate::util::lock_unpoison;

use super::super::live_turn::LiveTurn;

use super::super::AgentManager;

use super::SubagentSlotGuard;

impl AgentManager {
    pub(in crate::agent) async fn acquire_subagent_slot(
        self: &Arc<Self>,
        rid: &str,
        parent_cid: &str,
        effective_limit: usize,
        cancel_flag: &AtomicBool,
        cancel_notify: &Notify,
    ) -> Option<SubagentSlotGuard> {
        let limit = effective_limit.max(1);
        let mut marked_queued = false;
        loop {
            if cancel_flag.load(Ordering::SeqCst) {
                return None;
            }
            let notified = self.subagent_slot_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let cur = self.subagent_running_count.load(Ordering::SeqCst);
            if cur < limit {
                if self
                    .subagent_running_count
                    .compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    return Some(SubagentSlotGuard { mgr: self.clone() });
                }
                continue;
            }
            if !marked_queued {
                marked_queued = true;
                self.db.subagent_run_update(
                    rid,
                    Some("queued"),
                    None,
                    None,
                    Some("Waiting for parallel worker slot…"),
                    None,
                );
                self.emit_subagent_update_to_parent(parent_cid, rid);
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = cancel_notify.notified() => {
                    if cancel_flag.load(Ordering::SeqCst) {
                        return None;
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) async fn run_subagent_task(
        self: Arc<Self>,
        rid: String,
        parent_cid: String,
        child_cid: String,
        prompt: String,
        role: String,
        model: String,
        read_only: bool,
        max_steps: Option<u32>,
        cancel_flag: Arc<AtomicBool>,
        notify: Arc<Notify>,
    ) {
        struct SubagentCleanupGuard {
            mgr: Arc<AgentManager>,
            rid: String,
            child_cid: String,
            counted_active: bool,
            completed: bool,
            inserted_turns: Vec<Arc<Mutex<LiveTurn>>>,
            relay: Option<tokio::task::JoinHandle<()>>,
        }
        impl Drop for SubagentCleanupGuard {
            fn drop(&mut self) {
                if let Some(r) = self.relay.take() {
                    r.abort();
                }
                if !self.completed {
                    if let Some(cur) = self.mgr.db.subagent_run_get(&self.rid) {
                        if matches!(cur["status"].as_str(), Some("queued" | "running")) {
                            self.mgr.db.subagent_run_update(
                                &self.rid,
                                Some("error"),
                                None,
                                Some("Subagent terminated unexpectedly"),
                                None,
                                None,
                            );
                        }
                    }
                }
                if self.counted_active {
                    let mut cnt = lock_unpoison(&self.mgr.active_turns);
                    *cnt = cnt.saturating_sub(1);
                }
                lock_unpoison(&self.mgr.held_subagent_locks).remove(&self.rid);
                lock_unpoison(&self.mgr.subagent_tasks).remove(&self.rid);
                lock_unpoison(&self.mgr.subagent_cancels).remove(&self.rid);
                if !self.inserted_turns.is_empty() {
                    let mut turns = lock_unpoison(&self.mgr.turns);
                    if let Some(cur) = turns.get(&self.child_cid) {
                        if self.inserted_turns.iter().any(|t| Arc::ptr_eq(cur, t)) {
                            turns.remove(&self.child_cid);
                        }
                    }
                }
                lock_unpoison(&self.mgr.queues).remove(&self.child_cid);
            }
        }

        let mut cleanup = SubagentCleanupGuard {
            mgr: self.clone(),
            rid: rid.clone(),
            child_cid: child_cid.clone(),
            counted_active: false,
            completed: false,
            inserted_turns: Vec::new(),
            relay: None,
        };

        if cancel_flag.load(Ordering::SeqCst) {
            self.finish_cancelled_subagent(&rid, &parent_cid);
            return;
        }

        let cfg = load_config_cached(&self.db);
        let is_strata = cfg["provider"]["type"]
            .as_str()
            .map(|s| s.eq_ignore_ascii_case("strata"))
            .unwrap_or(false);
        let single_slot = if is_strata {
            let st = get_full_status_cached(&self.http, &cfg).await;
            st.get("desktop_reachable").and_then(|v| v.as_bool()) == Some(true)
                && st.get("concurrency_serving").and_then(|v| v.as_i64()) == Some(1)
        } else {
            false
        };

        let effective_limit = if single_slot {
            1
        } else {
            self.subagents_max_parallel().max(1)
        };

        let Some(_concurrency_guard) = self
            .acquire_subagent_slot(&rid, &parent_cid, effective_limit, &cancel_flag, &notify)
            .await
        else {
            self.finish_cancelled_subagent(&rid, &parent_cid);
            return;
        };

        let _slot_guard = if single_slot {
            lock_unpoison(&self.held_subagent_locks).insert(rid.clone());
            let mut lock_fut = std::pin::pin!(self.single_slot_subagent_lock.lock());
            loop {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if cancel_flag.load(Ordering::SeqCst) {
                    self.finish_cancelled_subagent(&rid, &parent_cid);
                    return;
                }
                tokio::select! {
                    guard = &mut lock_fut => break Some(guard),
                    _ = &mut notified => {
                        if cancel_flag.load(Ordering::SeqCst) {
                            self.finish_cancelled_subagent(&rid, &parent_cid);
                            return;
                        }
                    }
                }
            }
        } else {
            None
        };

        if cancel_flag.load(Ordering::SeqCst) {
            self.finish_cancelled_subagent(&rid, &parent_cid);
            return;
        }

        self.db
            .subagent_run_update(&rid, Some("running"), None, None, Some("running"), None);
        self.emit_subagent_update_to_parent(&parent_cid, &rid);

        {
            let mut cnt = lock_unpoison(&self.active_turns);
            *cnt += 1;
            cleanup.counted_active = true;
        }

        let mut cur_prompt = prompt;
        let mut final_err = String::new();
        let mut total_tokens = 0u64;

        let (final_cancelled, out_text) = loop {
            let gen = {
                let mut gens = lock_unpoison(&self.turn_gens);
                let n = gens.get(&child_cid).copied().unwrap_or(0) + 1;
                gens.insert(child_cid.clone(), n);
                n
            };
            let mut fresh_turn = LiveTurn::new(&child_cid, gen, &cur_prompt, false);
            fresh_turn.max_steps_override = max_steps;
            let turn = Arc::new(Mutex::new(fresh_turn));
            lock_unpoison(&self.turns).insert(child_cid.clone(), turn.clone());
            cleanup.inserted_turns.push(turn.clone());

            let turn_cancel = lock_unpoison(&turn).cancel_notify.clone();
            let turn_for_relay = turn.clone();
            let flag_for_relay = cancel_flag.clone();
            let notify_c = notify.clone();
            if let Some(old_relay) = cleanup.relay.take() {
                old_relay.abort();
            }
            cleanup.relay = Some(tokio::spawn(async move {
                loop {
                    let notified = notify_c.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if flag_for_relay.load(Ordering::SeqCst) {
                        lock_unpoison(&turn_for_relay).cancelled = true;
                        turn_cancel.notify_waiters();
                        break;
                    }
                    notified.await;
                }
            }));

            Box::pin(self.execute_single_turn(
                &child_cid,
                &turn,
                &cur_prompt,
                false,
                if model.is_empty() {
                    None
                } else {
                    Some(model.as_str())
                },
                read_only,
                &role,
                &rid,
            ))
            .await;

            if let Some(r) = cleanup.relay.take() {
                r.abort();
            }
            self.touch_activity();

            let (turn_cancelled, turn_out, turn_toks, assist_id) = {
                let g = lock_unpoison(&turn);
                (
                    g.cancelled,
                    g.content.clone(),
                    g.total_tokens,
                    g.assistant_msg_id.clone(),
                )
            };
            total_tokens = total_tokens.saturating_add(turn_toks);
            let cancelled_now = turn_cancelled || cancel_flag.load(Ordering::SeqCst);

            let msg_status = if !assist_id.is_empty() {
                self.db
                    .get_messages(&child_cid)
                    .into_iter()
                    .find(|m| m["id"].as_str() == Some(assist_id.as_str()))
                    .and_then(|m| m["status"].as_str().map(String::from))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            if msg_status == "error" {
                final_err = turn_out.clone();
                break (cancelled_now, turn_out);
            }
            if cancelled_now {
                break (true, turn_out);
            }
            let next_steer = {
                let mut qs = lock_unpoison(&self.queues);
                let item = qs.get_mut(&child_cid).and_then(|q| q.pop_front());
                if qs.get(&child_cid).map(|q| q.is_empty()).unwrap_or(false) {
                    qs.remove(&child_cid);
                }
                item
            };
            if let Some((next_p, _)) = next_steer {
                cur_prompt = next_p;
            } else {
                break (false, turn_out);
            }
        };

        let status = if final_cancelled {
            "cancelled"
        } else if !final_err.is_empty() {
            "error"
        } else {
            "done"
        };

        let (child_snaps, child_order) = {
            let mut snaps = std::collections::HashMap::new();
            let mut order = Vec::new();
            for t in &cleanup.inserted_turns {
                let mut g = lock_unpoison(t);
                for p in &g.edited_file_order {
                    if !snaps.contains_key(p) {
                        if let Some(s) = g.file_snapshots.get(p) {
                            snaps.insert(p.clone(), s.clone());
                            order.push(p.clone());
                        }
                    }
                }
                for (p, s) in g.file_snapshots.drain() {
                    if !snaps.contains_key(&p) {
                        snaps.insert(p.clone(), s);
                        order.push(p);
                    }
                }
                g.file_snapshots.shrink_to_fit();
            }
            (snaps, order)
        };
        if !child_snaps.is_empty() {
            self.merge_subagent_file_changes(&parent_cid, child_snaps, child_order)
                .await;
        }

        self.db.subagent_run_update(
            &rid,
            Some(status),
            if status == "done" {
                Some(&out_text)
            } else {
                None
            },
            if status == "error" {
                Some(&final_err)
            } else if status == "cancelled" {
                Some("Cancelled by user")
            } else {
                None
            },
            Some(status),
            if total_tokens > 0 {
                Some(total_tokens)
            } else {
                None
            },
        );

        cleanup.completed = true;
        self.emit_subagent_update_to_parent(&parent_cid, &rid);
    }
}
