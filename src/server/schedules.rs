//! Scheduled automations CRUD, manual trigger routes, and cron execution engine.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use cron::Schedule;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::get_default_workspace;
use crate::util::{lock_unpoison, now_ts};
use crate::workflows::normalize_spec;
use crate::AppState;

use super::common::{api_err, ApiErr, AuthSession};

static SCHED_INFLIGHT: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

struct ClaimGuard(String);
impl Drop for ClaimGuard {
    fn drop(&mut self) {
        lock_unpoison(&SCHED_INFLIGHT).remove(&self.0);
    }
}

/// True when the schedule's trigger is currently executing (skip re-trigger).
pub fn schedule_inflight(sid: &str) -> bool {
    lock_unpoison(&SCHED_INFLIGHT).contains(sid)
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/schedules", get(list_schedules_handler).post(create_schedule_handler))
        .route(
            "/api/schedules/:sid",
            patch(patch_schedule_handler).delete(delete_schedule_handler),
        )
        .route("/api/schedules/:sid/run", post(run_schedule_handler))
        .route("/api/automations", get(list_automations_handler))
        .route("/api/automations/runs", get(list_automation_runs_handler))
}

async fn list_schedules_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(json!({"schedules": st.db.list_schedules()})))
}

async fn create_schedule_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let name = body["name"].as_str().unwrap_or("Scheduled Task");
    let cron_expr = body["cron_expr"]
        .as_str()
        .or_else(|| body["cron"].as_str())
        .unwrap_or("0 * * * *");
    let full = if cron_expr.split_whitespace().count() == 5 {
        format!("0 {cron_expr}")
    } else {
        cron_expr.to_string()
    };
    if full.parse::<Schedule>().is_err() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid cron expression"));
    }
    let prompt = body["prompt"].as_str().unwrap_or("").trim();
    let raw_steps = body["steps"].as_array().cloned().unwrap_or_default();
    if prompt.is_empty() && raw_steps.is_empty() {
        return Err(api_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Provide either prompt or workflow steps",
        ));
    }
    let steps = if raw_steps.is_empty() {
        Vec::new()
    } else {
        normalize_spec(&raw_steps).map_err(|e| api_err(StatusCode::UNPROCESSABLE_ENTITY, e))?
    };
    let sched = st
        .db
        .create_schedule(
            name,
            cron_expr,
            prompt,
            body["workspace"].as_str().unwrap_or(""),
            body["backend"].as_str().unwrap_or("auto"),
            body["persona_id"].as_str().unwrap_or(""),
            body["enabled"].as_bool().unwrap_or(true),
            None,
            &steps,
        )
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"ok": true, "schedule": sched})))
}

async fn patch_schedule_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let map = body.as_object().cloned().unwrap_or_default();
    let Some(sched) = st.db.update_schedule_fields(&sid, &map) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Schedule not found"));
    };
    Ok(Json(json!({"ok": true, "schedule": sched})))
}

async fn delete_schedule_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st.db.delete_schedule(&sid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Schedule not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn run_schedule_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let Some(sched) = st.db.get_schedule(&sid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Schedule not found"));
    };
    let st_c = st.clone();
    tokio::spawn(async move {
        execute_schedule_trigger(&st_c, &sched).await;
    });
    Ok(Json(json!({"ok": true, "triggered": true})))
}

async fn list_automations_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(json!({
        "schedules": st.db.list_schedules(),
        "runs": st.db.list_schedule_runs(None, 40),
    })))
}

#[derive(Deserialize)]
struct RunListQuery {
    #[serde(default)]
    schedule_id: Option<String>,
    #[serde(default = "default_runs_lim")]
    limit: usize,
}
fn default_runs_lim() -> usize {
    50
}

async fn list_automation_runs_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Query(q): Query<RunListQuery>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(json!({"runs": st.db.list_schedule_runs(q.schedule_id.as_deref(), q.limit)})))
}

pub async fn execute_schedule_trigger(st: &AppState, sched: &Value) {
    let sid = sched["id"].as_str().unwrap_or("");
    let sname = sched["name"].as_str().unwrap_or("Scheduled");
    {
        let mut guard = lock_unpoison(&SCHED_INFLIGHT);
        if !guard.insert(sid.to_string()) {
            return;
        }
    }
    let _claim = ClaimGuard(sid.to_string());

    let ws = sched["workspace"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(get_default_workspace);
    let run = st.db.create_schedule_run(sid, sname, "running").ok();
    let run_id = run.as_ref().and_then(|r| r["id"].as_str()).unwrap_or("").to_string();

    let conv = st.db.create_conversation(
        &format!("[Cron] {sname}"),
        &ws,
        "auto",
        sched["backend"].as_str().unwrap_or("auto"),
        "",
        sched["persona_id"].as_str().unwrap_or(""),
        false,
        true,
        false,
        false,
        &[],
        "medium",
    );
    let Ok(c) = conv else {
        return;
    };
    let cid = c["id"].as_str().unwrap_or("").to_string();
    let prompt = sched["prompt"].as_str().unwrap_or("");
    let start_ts = now_ts();
    {
        let mut su = serde_json::Map::new();
        su.insert("last_run_at".to_string(), json!(start_ts));
        su.insert("last_status".to_string(), json!("running"));
        su.insert("last_conversation_id".to_string(), json!(cid));
        st.db.update_schedule_fields(sid, &su);
    }
    let mut status = "done".to_string();
    if !prompt.is_empty() {
        let (queued, handle) = st.manager.start_or_queue(&cid, prompt);
        if queued {
            status = "queued".to_string();
        } else if let Some(h) = handle {
            let _ = h.await;
        }
    }

    let now = now_ts();
    let mut su = serde_json::Map::new();
    su.insert("last_run_at".to_string(), json!(now));
    su.insert("last_status".to_string(), json!(status));
    su.insert("last_conversation_id".to_string(), json!(cid));
    st.db.update_schedule_fields(sid, &su);

    if !run_id.is_empty() {
        let mut ru = serde_json::Map::new();
        ru.insert("status".to_string(), json!(status));
        ru.insert("finished_at".to_string(), json!(now));
        ru.insert("conversation_id".to_string(), json!(cid));
        st.db.update_schedule_run(&run_id, &ru);
    }
}
