//! DAG workflow execution and reusable workflow template routes.

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::workflows::{normalize_spec, run_workflow};
use crate::AppState;

use super::common::{api_err, auth_is_root, ensure_conv_access, ApiErr, AuthSession, RequireRoot};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/conversations/:cid/workflows",
            post(create_workflow_handler),
        )
        .route("/api/workflows", get(list_workflows_handler))
        .route(
            "/api/workflows/:wid",
            get(get_workflow_handler).delete(delete_workflow_handler),
        )
        .route(
            "/api/workflows/:wid/steps/:step_no/steer",
            post(steer_workflow_step_handler),
        )
        .route(
            "/api/workflows/:wid/steps/:step_no/retry",
            post(retry_workflow_step_handler),
        )
        .route("/api/workflows/:wid/cancel", post(cancel_workflow_handler))
        .route(
            "/api/workflow-templates",
            get(list_wf_templates_handler).post(create_wf_template_handler),
        )
        .route(
            "/api/workflow-templates/:tid",
            get(get_wf_template_handler)
                .patch(patch_wf_template_handler)
                .delete(delete_wf_template_handler),
        )
        .route(
            "/api/workflow-templates/:tid/launch",
            post(launch_wf_template_handler),
        )
}

async fn create_workflow_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Json(body): Json<crate::contracts::CreateWorkflowReq>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    let steps_raw = body.steps.unwrap_or_default();
    let normalized =
        normalize_spec(&steps_raw).map_err(|e| api_err(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    for step in &normalized {
        let conv_spec = step["conversation"].as_str().unwrap_or("self");
        if conv_spec != "self" && conv_spec != cid {
            let _ = ensure_conv_access(&st.db, &sess, conv_spec)?;
        }
    }
    let title = body.title.as_deref().unwrap_or("Workflow");
    let wf = st
        .db
        .workflow_create(&cid, title, &normalized)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let wid = wf["id"].as_str().unwrap_or("").to_string();

    let mgr_c = st.manager.clone();
    let db_c = st.db.clone();
    let wid_c = wid.clone();
    tokio::spawn(async move {
        run_workflow(mgr_c, db_c, wid_c, true).await;
    });

    Ok(Json(json!({
        "ok": true,
        "workflow": wf,
        "steps": st.db.workflow_steps_list(&wid),
        "stats": st.db.workflow_stats(&wid),
    })))
}

#[derive(Deserialize)]
struct WorkflowListQuery {
    #[serde(default)]
    parent_cid: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default = "default_wf_lim")]
    limit: usize,
}
fn default_wf_lim() -> usize {
    50
}

async fn list_workflows_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    Query(q): Query<WorkflowListQuery>,
) -> Result<Json<Value>, ApiErr> {
    let (user, is_root) = auth_is_root(&st.db, &sess);
    if let Some(ref pcid) = q.parent_cid {
        if !pcid.is_empty() {
            let _ = ensure_conv_access(&st.db, &sess, pcid)?;
        }
    }
    let mut items = st
        .db
        .workflows_list(q.parent_cid.as_deref(), q.limit.clamp(1, 500), &q.status);
    if !is_root {
        items.retain(|w| {
            let pcid = w["parent_conversation_id"].as_str().unwrap_or("");
            !pcid.is_empty() && st.db.user_owns_conversation(pcid, &user, false)
        });
    }
    for w in &mut items {
        if let Some(wid) = w["id"].as_str().map(str::to_string) {
            let stats = st.db.workflow_stats(&wid);
            if let Some(o) = w.as_object_mut() {
                o.insert("stats".to_string(), stats);
            }
        }
    }
    Ok(Json(json!({"workflows": items})))
}

async fn get_workflow_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(wid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let Some(wf) = st.db.workflow_get(&wid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Workflow not found"));
    };
    let pcid = wf["parent_conversation_id"].as_str().unwrap_or("");
    let _ = ensure_conv_access(&st.db, &sess, pcid)?;
    Ok(Json(json!({
        "workflow": wf,
        "steps": st.db.workflow_steps_list(&wid),
        "stats": st.db.workflow_stats(&wid),
    })))
}

async fn steer_workflow_step_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath((wid, step_no)): AxumPath<(String, i64)>,
    Json(body): Json<crate::contracts::SteerTextReq>,
) -> Result<Json<Value>, ApiErr> {
    let Some(wf) = st.db.workflow_get(&wid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Workflow not found"));
    };
    let pcid = wf["parent_conversation_id"].as_str().unwrap_or("");
    let _ = ensure_conv_access(&st.db, &sess, pcid)?;
    let text = body.text.as_deref().unwrap_or("");
    if text.trim().is_empty() {
        return Err(api_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "text is required",
        ));
    }
    let step = st
        .manager
        .steer_workflow_step(&wid, step_no, text)
        .await
        .map_err(|e| api_err(StatusCode::CONFLICT, e))?;
    Ok(Json(json!({"ok": true, "step": step})))
}

async fn retry_workflow_step_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath((wid, step_no)): AxumPath<(String, i64)>,
) -> Result<Json<Value>, ApiErr> {
    let Some(wf) = st.db.workflow_get(&wid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Workflow not found"));
    };
    let pcid = wf["parent_conversation_id"].as_str().unwrap_or("");
    let _ = ensure_conv_access(&st.db, &sess, pcid)?;
    let step = st
        .manager
        .retry_workflow_step(&wid, step_no)
        .await
        .map_err(|e| api_err(StatusCode::CONFLICT, e))?;
    Ok(Json(json!({"ok": true, "step": step})))
}

async fn cancel_workflow_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(wid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let Some(wf) = st.db.workflow_get(&wid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Workflow not found"));
    };
    let pcid = wf["parent_conversation_id"].as_str().unwrap_or("");
    let _ = ensure_conv_access(&st.db, &sess, pcid)?;
    let out = st.manager.cancel_workflow(&wid).await;
    Ok(Json(json!({"ok": true, "workflow": out["workflow"]})))
}

async fn delete_workflow_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(wid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let Some(wf) = st.db.workflow_get(&wid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Workflow not found"));
    };
    let pcid = wf["parent_conversation_id"].as_str().unwrap_or("");
    let _ = ensure_conv_access(&st.db, &sess, pcid)?;
    let _ = st.manager.cancel_workflow(&wid).await;
    if !st.db.workflow_delete(&wid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Workflow not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn list_wf_templates_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(json!({"templates": st.db.wf_templates_list(100)})))
}

async fn create_wf_template_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<crate::contracts::CreateWfTemplateReq>,
) -> Result<Json<Value>, ApiErr> {
    let name = body.name.as_deref().unwrap_or("").trim();
    if name.is_empty() {
        return Err(api_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Template name is required",
        ));
    }
    let steps_raw = body.steps.unwrap_or_default();
    let normalized =
        normalize_spec(&steps_raw).map_err(|e| api_err(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    let tpl = st
        .db
        .wf_template_create(name, &normalized)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"ok": true, "template": tpl})))
}

async fn get_wf_template_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(tid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let Some(tpl) = st.db.wf_template_get(&tid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Template not found"));
    };
    Ok(Json(json!({"template": tpl})))
}

async fn patch_wf_template_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    AxumPath(tid): AxumPath<String>,
    Json(body): Json<crate::contracts::PatchWfTemplateReq>,
) -> Result<Json<Value>, ApiErr> {
    let Some(_tpl) = st.db.wf_template_get(&tid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Template not found"));
    };
    let name_opt = match body.name.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(api_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Template name is required",
                ));
            }
            Some(trimmed)
        }
        None => None,
    };
    let steps_norm = if let Some(ref arr) = body.steps {
        Some(normalize_spec(arr).map_err(|e| api_err(StatusCode::UNPROCESSABLE_ENTITY, e))?)
    } else {
        None
    };
    let tpl = st
        .db
        .wf_template_update(&tid, name_opt, steps_norm.as_deref());
    Ok(Json(json!({"ok": true, "template": tpl})))
}

async fn delete_wf_template_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    AxumPath(tid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st.db.wf_template_delete(&tid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Template not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn launch_wf_template_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(tid): AxumPath<String>,
    Json(body): Json<crate::contracts::LaunchWfTemplateReq>,
) -> Result<Json<Value>, ApiErr> {
    let cid = body.conversation_id.as_deref().unwrap_or("");
    let _ = ensure_conv_access(&st.db, &sess, cid)?;
    let Some(tpl) = st.db.wf_template_get(&tid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Template not found"));
    };
    if let Some(steps) = tpl["steps"].as_array() {
        for step in steps {
            let conv_spec = step["conversation"].as_str().unwrap_or("self");
            if conv_spec != "self" && conv_spec != cid {
                let _ = ensure_conv_access(&st.db, &sess, conv_spec)?;
            }
        }
    }
    let out = st
        .manager
        .launch_workflow_template(&tid, cid)
        .await
        .map_err(|e| api_err(StatusCode::CONFLICT, e))?;
    let wid = out["workflow"]["id"].as_str().unwrap_or("");
    Ok(Json(json!({
        "ok": true,
        "workflow": out["workflow"],
        "steps": out["steps"],
        "stats": st.db.workflow_stats(wid),
    })))
}
