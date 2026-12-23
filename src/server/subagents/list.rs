//! Subagent and batch listing / fetch routes. Split 1:1 from `server/subagents.rs` (v5.23.0).

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::AppState;

use super::super::common::{api_err, auth_is_root, ensure_conv_access, ApiErr, AuthSession};

#[derive(Deserialize)]
pub(super) struct SubagentListQuery {
    #[serde(default, alias = "parent")]
    parent_cid: Option<String>,
    #[serde(default)]
    batch_id: String,
    #[serde(default = "default_sub_lim")]
    limit: usize,
}
fn default_sub_lim() -> usize {
    60
}

pub(super) async fn list_subagents_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    Query(q): Query<SubagentListQuery>,
) -> Result<Json<Value>, ApiErr> {
    let (user, is_root) = auth_is_root(&st.db, &sess);
    if let Some(ref pcid) = q.parent_cid {
        if !pcid.is_empty() {
            let _ = ensure_conv_access(&st.db, &sess, pcid)?;
        }
    }
    let mut runs =
        st.db
            .subagent_runs_list(q.parent_cid.as_deref(), q.limit.clamp(1, 500), &q.batch_id);
    if !is_root {
        runs.retain(|r| {
            let pcid = r["parent_conversation_id"].as_str().unwrap_or("");
            !pcid.is_empty() && st.db.user_owns_conversation(pcid, &user, false)
        });
    }
    Ok(Json(json!({"runs": runs})))
}

pub(super) async fn list_batches_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    Query(q): Query<SubagentListQuery>,
) -> Result<Json<Value>, ApiErr> {
    let (user, is_root) = auth_is_root(&st.db, &sess);
    if let Some(ref pcid) = q.parent_cid {
        if !pcid.is_empty() {
            let _ = ensure_conv_access(&st.db, &sess, pcid)?;
        }
    }
    let mut batches = st
        .db
        .subagent_batches_list(q.parent_cid.as_deref(), q.limit.clamp(1, 500));
    if !is_root {
        batches.retain(|b| {
            let pcid = b["parent_conversation_id"].as_str().unwrap_or("");
            !pcid.is_empty() && st.db.user_owns_conversation(pcid, &user, false)
        });
    }
    Ok(Json(json!({"batches": batches})))
}

pub(super) async fn get_batch_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(batch_id): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let runs = st.db.subagent_runs_list(None, 200, &batch_id);
    if runs.is_empty() {
        return Err(api_err(StatusCode::NOT_FOUND, "Batch not found"));
    }
    let mut seen_pcids = std::collections::HashSet::new();
    for r in &runs {
        let pcid = r["parent_conversation_id"].as_str().unwrap_or("");
        if seen_pcids.insert(pcid.to_string()) {
            let _ = ensure_conv_access(&st.db, &sess, pcid)?;
        }
    }
    Ok(Json(json!({
        "batch_id": batch_id,
        "runs": runs,
        "stats": st.db.subagent_batch_stats(&batch_id),
    })))
}

pub(super) async fn get_subagent_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(rid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let Some(run) = st.db.subagent_run_get(&rid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Subagent run not found"));
    };
    let pcid = run["parent_conversation_id"].as_str().unwrap_or("");
    let _ = ensure_conv_access(&st.db, &sess, pcid)?;
    let msgs = st.db.subagent_run_messages(&rid);
    Ok(Json(json!({"run": run, "messages": msgs})))
}
