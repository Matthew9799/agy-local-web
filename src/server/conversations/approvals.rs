//! Approvals and questions: list/resolve. Split 1:1 from `conversations.rs` (v5.22.0).

use axum::extract::{Path as AxumPath, State};

use axum::http::StatusCode;

use axum::Json;

use serde_json::{json, Value};

use crate::AppState;

use super::super::common::{api_err, ensure_conv_access, ApiErr, AuthSession};

pub(super) async fn list_approvals_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    Ok(Json(json!({
        "pending": st.manager.list_pending_approvals(&cid),
        "pending_questions": st.manager.list_pending_questions(&cid),
        "running": st.manager.is_running(&cid),
    })))
}

pub(super) async fn resolve_approval_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(approval_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let Some(cid) = st.manager.approval_conversation_id(&approval_id) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Approval not found"));
    };
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    let approved = body["approved"]
        .as_bool()
        .or_else(|| body["allow"].as_bool())
        .unwrap_or(false);
    let ok = st.manager.resolve_approval(&approval_id, approved);
    Ok(Json(json!({"ok": ok, "approved": approved})))
}

pub(super) async fn list_questions_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    Ok(Json(json!({
        "pending": st.manager.list_pending_questions(&cid),
        "running": st.manager.is_running(&cid),
    })))
}

pub(super) async fn resolve_question_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(question_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let Some(cid) = st.manager.question_conversation_id(&question_id) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Question not found"));
    };
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    let skipped = body["skipped"]
        .as_bool()
        .or_else(|| body["skip"].as_bool())
        .unwrap_or(false);
    let payload = if skipped { None } else { Some(body) };
    let ok = st.manager.resolve_question(&question_id, payload);
    Ok(Json(json!({"ok": ok, "skipped": skipped})))
}
