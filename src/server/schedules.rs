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

use super::common::{api_err, ApiErr, RequireRoot};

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
        .route(
            "/api/schedules",
            get(list_schedules_handler).post(create_schedule_handler),
        )
        .route(
            "/api/schedules/:sid",
            patch(patch_schedule_handler).delete(delete_schedule_handler),
        )
        .route("/api/schedules/:sid/run", post(run_schedule_handler))
        .route("/api/automations", get(list_automations_handler))
        .route("/api/automations/runs", get(list_automation_runs_handler))
}

async fn list_schedules_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let schedules = st
        .db
        .try_list_schedules()
        .map_err(|e| api_err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    Ok(Json(json!({"schedules": schedules})))
}

async fn create_schedule_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<crate::contracts::CreateScheduleReq>,
) -> Result<Json<Value>, ApiErr> {
    let name = body.name.as_deref().unwrap_or("Scheduled Task");
    let cron_expr = body
        .cron_expr
        .as_deref()
        .or(body.cron.as_deref())
        .unwrap_or("0 * * * *");
    let full = if cron_expr.split_whitespace().count() == 5 {
        format!("0 {cron_expr}")
    } else {
        cron_expr.to_string()
    };
    if full.parse::<Schedule>().is_err() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid cron expression"));
    }
    let prompt = body.prompt.as_deref().unwrap_or("").trim();
    let raw_steps = body.steps.unwrap_or_default();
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
            body.workspace.as_deref().unwrap_or(""),
            body.backend.as_deref().unwrap_or("auto"),
            body.persona_id.as_deref().unwrap_or(""),
            body.enabled.unwrap_or(true),
            None,
            &steps,
        )
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"ok": true, "schedule": sched})))
}

async fn patch_schedule_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
    Json(body): Json<crate::contracts::PatchScheduleReq>,
) -> Result<Json<Value>, ApiErr> {
    let Some(existing) = st.db.get_schedule(&sid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Schedule not found"));
    };
    let mut map = serde_json::Map::new();
    for (k, v) in [
        ("name", body.name.as_deref()),
        ("prompt", body.prompt.as_deref()),
        ("workspace", body.workspace.as_deref()),
        ("backend", body.backend.as_deref()),
        ("persona_id", body.persona_id.as_deref()),
    ] {
        if let Some(s) = v {
            map.insert(k.to_string(), json!(s));
        }
    }
    if let Some(en) = body.enabled {
        map.insert("enabled".to_string(), json!(en));
    }
    if let Some(cron_raw) = body.cron_expr.as_deref().or(body.cron.as_deref()) {
        let cron_str = cron_raw.trim();
        if cron_str.is_empty() {
            return Err(api_err(StatusCode::BAD_REQUEST, "Invalid cron expression"));
        }
        let full = if cron_str.split_whitespace().count() == 5 {
            format!("0 {cron_str}")
        } else {
            cron_str.to_string()
        };
        if full.parse::<Schedule>().is_err() {
            return Err(api_err(StatusCode::BAD_REQUEST, "Invalid cron expression"));
        }
        map.insert("cron_expr".to_string(), json!(cron_str));
        // Clear stale next_run_at so the scheduler immediately recomputes from the new cron.
        map.insert("next_run_at".to_string(), json!(0.0));
    }
    let mut steps_empty = existing["steps"]
        .as_array()
        .map(|a| a.is_empty())
        .or_else(|| {
            existing["steps_json"]
                .as_str()
                .and_then(|s| serde_json::from_str::<Vec<Value>>(s).ok())
                .map(|v| v.is_empty())
        })
        .unwrap_or(true);
    if let Some(arr) = body.steps {
        let norm = if arr.is_empty() {
            Vec::new()
        } else {
            normalize_spec(&arr).map_err(|e| api_err(StatusCode::UNPROCESSABLE_ENTITY, e))?
        };
        steps_empty = norm.is_empty();
        let sj = serde_json::to_string(&norm)
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        map.insert("steps_json".to_string(), json!(sj));
    }
    let eff_prompt = map
        .get("prompt")
        .and_then(|v| v.as_str())
        .or_else(|| existing["prompt"].as_str())
        .unwrap_or("")
        .trim();
    if eff_prompt.is_empty() && steps_empty {
        return Err(api_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Provide either prompt or workflow steps",
        ));
    }
    let Some(sched) = st.db.update_schedule_fields(&sid, &map) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Schedule not found"));
    };
    Ok(Json(json!({"ok": true, "schedule": sched})))
}

async fn delete_schedule_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st.db.delete_schedule(&sid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Schedule not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn run_schedule_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let Some(sched) = st.db.get_schedule(&sid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Schedule not found"));
    };
    let claimed = {
        let mut guard = lock_unpoison(&SCHED_INFLIGHT);
        guard.insert(sid.clone())
    };
    if !claimed {
        return Ok(Json(
            json!({"ok": true, "triggered": false, "already_running": true}),
        ));
    }
    let claim = ClaimGuard(sid.clone());
    let st_c = st.clone();
    tokio::spawn(async move {
        execute_schedule_trigger_claimed(&st_c, &sched, claim).await;
    });
    Ok(Json(json!({"ok": true, "triggered": true})))
}

async fn list_automations_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    let schedules = st
        .db
        .try_list_schedules()
        .map_err(|e| api_err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    Ok(Json(json!({
        "schedules": schedules,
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
    _auth: RequireRoot,
    State(st): State<AppState>,
    Query(q): Query<RunListQuery>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(
        json!({"runs": st.db.list_schedule_runs(q.schedule_id.as_deref(), q.limit.clamp(1, 500))}),
    ))
}

pub async fn execute_schedule_trigger(st: &AppState, sched: &Value) {
    let sid = sched["id"].as_str().unwrap_or("");
    let claimed = {
        let mut guard = lock_unpoison(&SCHED_INFLIGHT);
        guard.insert(sid.to_string())
    };
    if !claimed {
        return;
    }
    let claim = ClaimGuard(sid.to_string());
    execute_schedule_trigger_claimed(st, sched, claim).await;
}

async fn execute_schedule_trigger_claimed(st: &AppState, sched: &Value, _claim: ClaimGuard) {
    let sid = sched["id"].as_str().unwrap_or("");
    let sname = sched["name"].as_str().unwrap_or("Scheduled");

    let ws = sched["workspace"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(get_default_workspace);
    let run = st.db.create_schedule_run(sid, sname, "running").ok();
    let run_id = run
        .as_ref()
        .and_then(|r| r["id"].as_str())
        .unwrap_or("")
        .to_string();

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
        if !run_id.is_empty() {
            let mut ru = serde_json::Map::new();
            ru.insert("status".to_string(), json!("error"));
            ru.insert("finished_at".to_string(), json!(now_ts()));
            ru.insert(
                "output".to_string(),
                json!("Failed to create schedule conversation"),
            );
            st.db.update_schedule_run(&run_id, &ru);
        }
        return;
    };
    let cid = c["id"].as_str().unwrap_or("").to_string();
    let prompt = sched["prompt"].as_str().unwrap_or("");
    let steps: Vec<Value> = sched["steps"]
        .as_array()
        .cloned()
        .or_else(|| {
            sched["steps_json"]
                .as_str()
                .and_then(|s| serde_json::from_str::<Vec<Value>>(s).ok())
        })
        .unwrap_or_default();
    let start_ts = now_ts();
    {
        let mut su = serde_json::Map::new();
        su.insert("last_run_at".to_string(), json!(start_ts));
        su.insert("last_status".to_string(), json!("running"));
        su.insert("last_conversation_id".to_string(), json!(cid));
        st.db.update_schedule_fields(sid, &su);
    }
    let mut status = "done".to_string();
    let mut workflow_id_opt: Option<String> = None;
    if !steps.is_empty() {
        match st.db.workflow_create(&cid, sname, &steps) {
            Ok(wf) => {
                let wid = wf["id"].as_str().unwrap_or("").to_string();
                if !wid.is_empty() {
                    workflow_id_opt = Some(wid.clone());
                    crate::workflows::run_workflow(
                        st.manager.clone(),
                        st.db.clone(),
                        wid.clone(),
                        false,
                    )
                    .await;
                    if let Some(wf_after) = st.db.workflow_get(&wid) {
                        status = wf_after["status"].as_str().unwrap_or("done").to_string();
                    }
                }
            }
            Err(_) => {
                status = "error".to_string();
            }
        }
    } else if !prompt.is_empty() {
        let (queued, handle) = st.manager.start_or_queue(&cid, prompt);
        if queued {
            status = "queued".to_string();
        } else if let Some(h) = handle {
            let _ = h.await;
            let msgs = st.db.get_messages(&cid);
            if let Some(last_asst) = msgs
                .iter()
                .rev()
                .find(|m| m["role"].as_str() == Some("assistant"))
            {
                match last_asst["status"].as_str() {
                    Some("error") => status = "error".to_string(),
                    Some("cancelled") => status = "cancelled".to_string(),
                    _ => {}
                }
            }
        }
    }

    let now = now_ts();
    let mut su = serde_json::Map::new();
    su.insert("last_run_at".to_string(), json!(now));
    su.insert("last_status".to_string(), json!(status));
    su.insert("last_conversation_id".to_string(), json!(cid));
    if let Some(ref wid) = workflow_id_opt {
        su.insert("workflow_id".to_string(), json!(wid));
    }
    st.db.update_schedule_fields(sid, &su);

    if !run_id.is_empty() {
        let mut ru = serde_json::Map::new();
        ru.insert("status".to_string(), json!(status));
        ru.insert("finished_at".to_string(), json!(now));
        ru.insert("conversation_id".to_string(), json!(cid));
        st.db.update_schedule_run(&run_id, &ru);
    }
}
