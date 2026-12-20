//! Subagent settings, launches, parallel batches, steering, retries, and synthesis routes.

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::AppState;

use super::common::{api_err, auth_is_root, ensure_conv_access, ApiErr, AuthSession, RequireRoot};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/subagents/settings",
            get(get_subagent_settings_handler).put(put_subagent_settings_handler),
        )
        .route("/api/subagents", get(list_subagents_handler))
        .route(
            "/api/conversations/:cid/subagents",
            post(create_subagent_handler),
        )
        .route(
            "/api/conversations/:cid/subagents/batch",
            post(create_subagent_batch_handler),
        )
        .route("/api/subagents/batches", get(list_batches_handler))
        .route("/api/subagents/batches/:batch_id", get(get_batch_handler))
        .route(
            "/api/subagents/batches/:batch_id/cancel",
            post(cancel_batch_handler),
        )
        .route(
            "/api/subagents/batches/:batch_id/retry-failed",
            post(retry_batch_handler),
        )
        .route("/api/subagents/:rid", get(get_subagent_handler))
        .route("/api/subagents/:rid/steer", post(steer_subagent_handler))
        .route("/api/subagents/:rid/retry", post(retry_subagent_handler))
        .route("/api/subagents/:rid/cancel", post(cancel_subagent_handler))
        .route(
            "/api/subagents/:rid/synthesize",
            post(synthesize_subagent_handler),
        )
}

async fn get_subagent_settings_handler(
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

async fn put_subagent_settings_handler(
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

#[derive(Deserialize)]
struct SubagentListQuery {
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

async fn list_subagents_handler(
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

async fn create_subagent_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let (_, is_root) = ensure_conv_access(&st.db, &sess, &cid)?;
    let ws = body["workspace"].as_str().unwrap_or("");
    if !is_root && !ws.trim().is_empty() {
        let Ok(cand) = crate::tools::canonicalize_partial_strict(std::path::Path::new(ws.trim()))
        else {
            return Err(api_err(
                StatusCode::FORBIDDEN,
                "Refusing unresolvable workspace path",
            ));
        };
        let ok = crate::config::get_default_workspaces().iter().any(|root| {
            crate::tools::canonicalize_partial_strict(std::path::Path::new(root))
                .is_ok_and(|rc| cand.starts_with(&rc))
        });
        if !ok {
            return Err(api_err(
                StatusCode::FORBIDDEN,
                "Workspace must be inside configured workspace roots",
            ));
        }
    }
    let prompt = body["prompt"].as_str().unwrap_or("").trim();
    if prompt.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Prompt is required"));
    }
    let batch_id = body["batch_id"].as_str().unwrap_or("").trim();
    if !batch_id.is_empty() {
        if st.db.workflow_get(batch_id).is_some() {
            return Err(api_err(
                StatusCode::FORBIDDEN,
                "Cannot attach subagent run to a workflow ID",
            ));
        }
        let existing = st.db.subagent_runs_list(None, 200, batch_id);
        for r in &existing {
            let pcid = r["parent_conversation_id"].as_str().unwrap_or("");
            if !pcid.is_empty() {
                let _ = ensure_conv_access(&st.db, &sess, pcid)?;
            }
        }
    }
    let run = st
        .manager
        .launch_subagent(
            &cid,
            prompt,
            body["title"].as_str().unwrap_or(""),
            batch_id,
            body["role"].as_str().unwrap_or(""),
            body["model"].as_str().unwrap_or(""),
            ws,
            body["read_only"].as_bool().unwrap_or(false),
        )
        .map_err(|e| api_err(StatusCode::CONFLICT, e))?;
    Ok(Json(json!({"ok": true, "run": run})))
}

async fn create_subagent_batch_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let (_, is_root) = ensure_conv_access(&st.db, &sess, &cid)?;
    let items = body["items"]
        .as_array()
        .or_else(|| body["tasks"].as_array())
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Batch items are required"));
    }
    if items.len() > 25 {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "Batch cannot exceed 25 subagent items",
        ));
    }
    if !is_root {
        let allowed = crate::config::get_default_workspaces();
        for it in &items {
            let ws = it["workspace"].as_str().unwrap_or("").trim();
            if !ws.is_empty() {
                let Ok(cand) = crate::tools::canonicalize_partial_strict(std::path::Path::new(ws))
                else {
                    return Err(api_err(
                        StatusCode::FORBIDDEN,
                        "Refusing unresolvable workspace path",
                    ));
                };
                let ok = allowed.iter().any(|root| {
                    crate::tools::canonicalize_partial_strict(std::path::Path::new(root))
                        .is_ok_and(|rc| cand.starts_with(&rc))
                });
                if !ok {
                    return Err(api_err(
                        StatusCode::FORBIDDEN,
                        "Workspace must be inside configured workspace roots",
                    ));
                }
            }
        }
    }
    let has_non_empty = items
        .iter()
        .any(|it| !it["prompt"].as_str().unwrap_or("").trim().is_empty());
    if !has_non_empty {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "At least one batch item must include a non-empty prompt",
        ));
    }
    let mp = body["max_parallel"]
        .as_u64()
        .map(|n| (n as usize).clamp(1, 32))
        .unwrap_or_else(|| st.manager.subagents_max_parallel().clamp(1, 32));
    let out = st
        .manager
        .launch_subagent_batch(&cid, &items, mp)
        .await
        .map_err(|e| api_err(StatusCode::CONFLICT, e))?;
    Ok(Json(
        json!({"ok": true, "batch_id": out["batch_id"], "runs": out["runs"], "stats": out["stats"]}),
    ))
}

async fn list_batches_handler(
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

async fn get_batch_handler(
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

async fn cancel_batch_handler(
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
    let cancelled = st.manager.cancel_batch(&batch_id);
    Ok(Json(json!({"ok": true, "cancelled": cancelled})))
}

async fn retry_batch_handler(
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
    let runs = st.manager.retry_failed_batch(&batch_id).await;
    Ok(Json(json!({"ok": true, "runs": runs})))
}

async fn get_subagent_handler(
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

async fn steer_subagent_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(rid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let Some(run) = st.db.subagent_run_get(&rid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Subagent run not found"));
    };
    let pcid = run["parent_conversation_id"].as_str().unwrap_or("");
    let _ = ensure_conv_access(&st.db, &sess, pcid)?;
    let text = body["text"].as_str().unwrap_or("").trim();
    if text.is_empty() {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "Steering text is required",
        ));
    }
    let res = st
        .manager
        .steer_subagent(&rid, text)
        .map_err(|e| api_err(StatusCode::CONFLICT, e))?;
    Ok(Json(res))
}

async fn retry_subagent_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(rid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let Some(run) = st.db.subagent_run_get(&rid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Subagent run not found"));
    };
    let pcid = run["parent_conversation_id"].as_str().unwrap_or("");
    let _ = ensure_conv_access(&st.db, &sess, pcid)?;
    let run = st
        .manager
        .retry_subagent(&rid)
        .await
        .map_err(|e| api_err(StatusCode::CONFLICT, e))?;
    Ok(Json(json!({"ok": true, "run": run})))
}

async fn cancel_subagent_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(rid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let Some(run) = st.db.subagent_run_get(&rid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Subagent run not found"));
    };
    let pcid = run["parent_conversation_id"].as_str().unwrap_or("");
    let _ = ensure_conv_access(&st.db, &sess, pcid)?;
    let ok = st.manager.cancel_subagent(&rid);
    Ok(Json(json!({"ok": ok})))
}

async fn synthesize_subagent_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(rid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let Some(run) = st.db.subagent_run_get(&rid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Subagent run not found"));
    };
    let parent_cid = run["parent_conversation_id"].as_str().unwrap_or("");
    let _ = ensure_conv_access(&st.db, &sess, parent_cid)?;
    if parent_cid.is_empty() || st.db.get_conversation(parent_cid).is_none() {
        return Err(api_err(
            StatusCode::NOT_FOUND,
            "Parent conversation not found",
        ));
    }
    let body_text = run["result"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| run["error"].as_str())
        .unwrap_or("")
        .trim();
    if body_text.is_empty() {
        return Err(api_err(StatusCode::CONFLICT, "Subagent has no result yet"));
    }
    let title = run["title"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(&rid);
    let prompt = format!(
        "[Subagent result — {title}]\n\n{}",
        body_text.chars().take(12_000).collect::<String>()
    );
    let (queued, _) = st.manager.start_or_queue(parent_cid, &prompt);
    Ok(Json(json!({
        "ok": true,
        "parent_conversation_id": parent_cid,
        "queued": queued,
    })))
}
