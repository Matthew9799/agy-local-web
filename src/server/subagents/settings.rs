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
    Json(body): Json<crate::contracts::PutSubagentSettingsReq>,
) -> Result<Json<Value>, ApiErr> {
    for (val_opt, db_key) in [
        (body.enabled, "subagents_enabled"),
        (body.native_enabled, "native_subagents_enabled"),
        (body.orchestrator_only, "subagents_orchestrator_only"),
    ] {
        if let Some(b) = val_opt {
            st.db.set_setting(db_key, &json!(b)).map_err(|e| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to save {db_key}: {e}"),
                )
            })?;
        }
    }
    if let Some(n) = body.max_parallel {
        if !(0..=32).contains(&n) {
            return Err(api_err(
                StatusCode::BAD_REQUEST,
                "max_parallel must be an integer between 0 and 32",
            ));
        }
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
