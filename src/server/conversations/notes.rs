//! Resume notes: get, put, delete. Split 1:1 from `conversations.rs` (v5.22.0).

use axum::extract::{Path as AxumPath, State};

use axum::http::StatusCode;

use axum::Json;

use serde_json::{json, Value};

use crate::AppState;

use super::super::common::{api_err, ensure_conv_access, ApiErr, AuthSession};

pub(super) async fn get_resume_note_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    Ok(Json(json!({"note": st.db.agent_note_get(&cid)})))
}

pub(super) async fn put_resume_note_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    let Some(note) = body["note"].as_str() else {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "note field must be a string",
        ));
    };
    let saved = st
        .db
        .agent_note_set(&cid, note)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"ok": true, "note": saved})))
}

pub(super) async fn delete_resume_note_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    Ok(Json(
        json!({"ok": true, "deleted": st.db.agent_note_delete(&cid)}),
    ))
}
