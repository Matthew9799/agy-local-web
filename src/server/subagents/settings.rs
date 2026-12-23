//! Subagent settings routes. Split 1:1 from `server/subagents.rs` (v5.23.0).

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use serde_json::{json, Value};

use crate::AppState;

use super::super::common::{api_err, ApiErr, AuthSession, RequireRoot};

pub(super) async fn get_subagent_settings_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(json!({
        "enabled": st.manager.subagents_enabled(),
        "max_parallel": st.manager.subagents_max_parallel(),
        "active": st.db.subagent_active_count(None),
        "native_enabled": st.manager.native_subagents_enabled(),
        "orchestrator_only": st.manager.orchestrator_only_enabled(),
    })))
}

pub(super) async fn put_subagent_settings_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    for (body_key, db_key) in [
        ("enabled", "subagents_enabled"),
        ("native_enabled", "native_subagents_enabled"),
        ("orchestrator_only", "subagents_orchestrator_only"),
    ] {
        if let Some(v) = body.get(body_key) {
            if !v.is_boolean() {
                return Err(api_err(
                    StatusCode::BAD_REQUEST,
                    format!("{body_key} must be a boolean"),
                ));
            }
            st.db.set_setting(db_key, v).map_err(|e| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to save {db_key}: {e}"),
                )
            })?;
        }
    }
    if let Some(v) = body.get("max_parallel") {
        let Some(n) = v.as_i64().filter(|n| (0..=32).contains(n)) else {
            return Err(api_err(
                StatusCode::BAD_REQUEST,
                "max_parallel must be an integer between 0 and 32",
            ));
        };
        st.db
            .set_setting("subagents_max_parallel", &json!(n))
            .map_err(|e| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to save subagents_max_parallel: {e}"),
                )
            })?;
    }
    Ok(Json(json!({
        "ok": true,
        "enabled": st.manager.subagents_enabled(),
        "max_parallel": st.manager.subagents_max_parallel(),
        "active": st.db.subagent_active_count(None),
        "native_enabled": st.manager.native_subagents_enabled(),
        "orchestrator_only": st.manager.orchestrator_only_enabled(),
    })))
}
