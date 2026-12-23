//! Subagent / batch create, cancel, steer, retry, and synthesize routes. Split 1:1 from `server/subagents.rs` (v5.23.0).

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::Json;
use serde_json::{json, Value};

use crate::AppState;

use super::super::common::{api_err, ensure_conv_access, ApiErr, AuthSession};

pub(super) async fn create_subagent_handler(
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

pub(super) async fn create_subagent_batch_handler(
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

pub(super) async fn cancel_batch_handler(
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

pub(super) async fn retry_batch_handler(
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

pub(super) async fn steer_subagent_handler(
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

pub(super) async fn retry_subagent_handler(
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

pub(super) async fn cancel_subagent_handler(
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

pub(super) async fn synthesize_subagent_handler(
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
