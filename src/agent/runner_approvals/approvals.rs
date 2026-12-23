//! Approval gating: wait_for_subagent_run and request_approval. Split 1:1 from `runner_approvals.rs` (v5.22.0).

use std::sync::{Arc, Mutex};

use std::time::Duration;

use serde_json::{json, Value};

use tokio::sync::oneshot;

use uuid::Uuid;

use crate::push::send_push;

use crate::util::{lock_unpoison, now_ts};

use super::super::live_turn::{wait_turn_cancel, LiveTurn, PendingApproval};
use super::super::AgentManager;
use super::APPROVAL_TIMEOUT_SECS;

impl AgentManager {
    pub(in crate::agent) async fn wait_for_subagent_run(
        &self,
        parent_turn: &Arc<Mutex<LiveTurn>>,
        rid: &str,
        tool_err: &mut String,
    ) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3600);
        loop {
            {
                let g = lock_unpoison(parent_turn);
                if g.cancelled {
                    drop(g);
                    self.cancel_subagent(rid);
                    *tool_err = "Cancelled".to_string();
                    return "Subagent cancelled.".to_string();
                }
                if g.interrupted_for_queue {
                    drop(g);
                    self.cancel_subagent(rid);
                    *tool_err = "Interrupted by queued message".to_string();
                    return "Interrupted by queued message while waiting for subagent.".to_string();
                }
            }
            if tokio::time::Instant::now() >= deadline {
                self.cancel_subagent(rid);
                *tool_err = "Subagent wait timed out after 3600s".to_string();
                return tool_err.clone();
            }
            match self.db.subagent_run_get(rid) {
                Some(cur) => match cur["status"].as_str().unwrap_or("") {
                    "done" => return cur["result"].as_str().unwrap_or("").to_string(),
                    "error" | "cancelled" => {
                        *tool_err = cur["error"]
                            .as_str()
                            .unwrap_or("Subagent failed")
                            .to_string();
                        return tool_err.clone();
                    }
                    _ => {}
                },
                None => {
                    *tool_err = "Subagent run record disappeared".to_string();
                    return tool_err.clone();
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Surface an approval prompt (SSE + push) and wait for the user's
    /// Allow/Deny. Times out to DENY after 300s; cancellation also denies.
    pub(in crate::agent) async fn request_approval(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        tool_name: &str,
        args: &Value,
        diff: &str,
    ) -> bool {
        let aid = Uuid::new_v4().simple().to_string()[..12].to_string();
        let (tx, rx) = oneshot::channel();
        let ap = PendingApproval::new_with_sender(
            aid.clone(),
            cid.to_string(),
            tool_name.to_string(),
            args.clone(),
            diff.to_string(),
            now_ts(),
            tx,
        );
        let pub_json = ap.to_public_json();
        {
            let mut g = lock_unpoison(turn);
            if g.cancelled || g.interrupted_for_queue {
                return false;
            }
            lock_unpoison(&self.approvals).insert(aid.clone(), ap);
            g.emit("approval_required", pub_json);
        }

        let db_c = self.db.clone();
        let client_c = self.http.clone();
        let title = format!("Approval needed: {tool_name}");
        let body = format!("Tap to review pending {tool_name} action");
        let url = format!("/?cid={cid}");
        let tag = format!("approval-{aid}");
        tokio::spawn(async move {
            let _ = send_push(&db_c, &client_c, &title, &body, &url, &tag, "").await;
        });

        enum ApprovalWaitOutcome {
            Cancelled,
            TimedOut,
            Resolved(bool),
        }
        let outcome = tokio::select! {
            _ = wait_turn_cancel(turn) => ApprovalWaitOutcome::Cancelled,
            _ = tokio::time::sleep(Duration::from_secs(APPROVAL_TIMEOUT_SECS)) => ApprovalWaitOutcome::TimedOut,
            r = rx => ApprovalWaitOutcome::Resolved(r.unwrap_or(false)),
        };
        let was_pending = lock_unpoison(&self.approvals).remove(&aid).is_some();
        match outcome {
            ApprovalWaitOutcome::Resolved(b) => b,
            ApprovalWaitOutcome::TimedOut => {
                if was_pending {
                    lock_unpoison(turn).emit(
                        "approval_resolved",
                        json!({"approval_id": aid, "approved": false, "timeout": true}),
                    );
                }
                false
            }
            ApprovalWaitOutcome::Cancelled => {
                if was_pending {
                    lock_unpoison(turn).emit(
                        "approval_resolved",
                        json!({"approval_id": aid, "approved": false, "cancelled": true}),
                    );
                }
                false
            }
        }
    }
}
