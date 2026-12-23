//! User question cards: request_user_question. Split 1:1 from `runner_approvals.rs` (v5.22.0).

use std::sync::{Arc, Mutex};

use std::time::Duration;

use serde_json::{json, Value};

use tokio::sync::oneshot;

use uuid::Uuid;

use crate::push::send_push;

use crate::tools::{format_ask_user_answer_result, parse_ask_user_args, truncate_chars};

use crate::util::{lock_unpoison, now_ts};

use super::super::live_turn::{wait_turn_cancel, LiveTurn, PendingQuestion};
use super::super::AgentManager;
use super::QUESTION_TIMEOUT_SECS;

impl AgentManager {
    pub(in crate::agent) async fn request_user_question(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        tool_call_id: &str,
        args: &Value,
        tool_err: &mut String,
    ) -> String {
        let (title, questions) = match parse_ask_user_args(args) {
            Ok(parsed) => parsed,
            Err(err) => {
                *tool_err = err.clone();
                return err;
            }
        };
        let qid = Uuid::new_v4().simple().to_string()[..12].to_string();
        let (tx, rx) = oneshot::channel();
        let pq = PendingQuestion::new_with_sender(
            qid.clone(),
            cid.to_string(),
            tool_call_id.to_string(),
            title.clone(),
            questions.clone(),
            now_ts(),
            tx,
        );
        let pub_json = pq.to_public_json();
        {
            let mut g = lock_unpoison(turn);
            if g.cancelled || g.interrupted_for_queue {
                *tool_err = "Cancelled by user.".to_string();
                return "Cancelled by user.".to_string();
            }
            lock_unpoison(&self.pending_questions).insert(qid.clone(), pq);
            g.emit("question_required", pub_json);
        }

        let first_q = questions
            .first()
            .and_then(|q| q["question"].as_str())
            .unwrap_or("Input requested");
        let db_c = self.db.clone();
        let client_c = self.http.clone();
        let push_title = if title.is_empty() {
            "Question from Antigravity".to_string()
        } else {
            format!("Question: {title}")
        };
        let push_body = truncate_chars(first_q, 120);
        let url = format!("/?cid={cid}");
        let tag = format!("question-{qid}");
        tokio::spawn(async move {
            let _ = send_push(&db_c, &client_c, &push_title, &push_body, &url, &tag, "").await;
        });

        enum WaitOutcome {
            Cancelled,
            TimedOut,
            Resolved(Option<Value>),
        }
        let outcome = tokio::select! {
            _ = wait_turn_cancel(turn) => WaitOutcome::Cancelled,
            _ = tokio::time::sleep(Duration::from_secs(QUESTION_TIMEOUT_SECS)) => WaitOutcome::TimedOut,
            r = rx => WaitOutcome::Resolved(r.unwrap_or(None)),
        };
        let was_still_pending = lock_unpoison(&self.pending_questions)
            .remove(&qid)
            .is_some();

        match outcome {
            WaitOutcome::Cancelled => {
                if was_still_pending {
                    lock_unpoison(turn).emit(
                        "question_resolved",
                        json!({"question_id": qid, "answered": false, "skipped": true}),
                    );
                }
                *tool_err = "Cancelled by user.".to_string();
                "Cancelled by user.".to_string()
            }
            WaitOutcome::TimedOut => {
                if was_still_pending {
                    lock_unpoison(turn).emit(
                        "question_resolved",
                        json!({"question_id": qid, "answered": false, "skipped": false, "timeout": true}),
                    );
                }
                json!({
                    "status": "timed_out",
                    "note": "User did not respond within 10 minutes."
                })
                .to_string()
            }
            WaitOutcome::Resolved(Some(submission)) => {
                format_ask_user_answer_result(&questions, &submission)
            }
            WaitOutcome::Resolved(None) => json!({
                "status": "skipped",
                "note": "User dismissed the prompt without answering. Proceed with reasonable defaults or ask again only if strictly blocked."
            })
            .to_string(),
        }
    }
}
