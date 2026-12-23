//! Conversation artifact CRUD routes. Split 1:1 from `uploads.rs` (v5.22.0).

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::AppState;

use super::super::common::{api_err, auth_is_root, ensure_conv_access, ApiErr, AuthSession};

#[derive(Deserialize)]
pub(super) struct ArtifactQuery {
    #[serde(default)]
    conversation_id: Option<String>,
}

pub(super) async fn list_artifacts_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    Query(q): Query<ArtifactQuery>,
) -> Result<Json<Value>, ApiErr> {
    let (user, is_root) = auth_is_root(&st.db, &sess);
    if let Some(ref cid) = q.conversation_id {
        if !cid.is_empty() {
            let _ = ensure_conv_access(&st.db, &sess, cid)?;
        }
    }
    let items = st
        .db
        .list_artifacts_for_user(q.conversation_id.as_deref(), &user, is_root);
    Ok(Json(json!({"artifacts": items})))
}

#[derive(Deserialize)]
pub(super) struct ArtifactCreateReq {
    #[serde(default)]
    conversation_id: String,
    title: String,
    content: String,
    #[serde(default = "default_kind")]
    kind: String,
}
fn default_kind() -> String {
    "note".to_string()
}

pub(super) async fn create_artifact_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    Json(body): Json<ArtifactCreateReq>,
) -> Result<Json<Value>, ApiErr> {
    let (_, is_root) = auth_is_root(&st.db, &sess);
    if !body.conversation_id.is_empty() {
        let _ = ensure_conv_access(&st.db, &sess, &body.conversation_id)?;
    } else if !is_root {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "conversation_id is required",
        ));
    }
    let a = st
        .db
        .create_artifact(
            &body.conversation_id,
            &body.title,
            &body.content,
            &body.kind,
        )
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({"ok": true, "artifact": a})))
}

pub(super) async fn delete_artifact_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(aid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let Some(cid) = st.db.get_artifact_conversation_id(&aid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Artifact not found"));
    };
    let (_, is_root) = auth_is_root(&st.db, &sess);
    if !cid.is_empty() {
        let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    } else if !is_root {
        return Err(api_err(StatusCode::NOT_FOUND, "Artifact not found"));
    }
    if !st.db.delete_artifact(&aid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Artifact not found"));
    }
    Ok(Json(json!({"ok": true})))
}
