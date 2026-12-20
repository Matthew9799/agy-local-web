//! Personas, prompt templates, and shared skills library CRUD routes.

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, patch};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::skills::{delete_skill, get_skill, list_skills, save_skill, set_skill_enabled};
use crate::AppState;

use super::common::{api_err, ApiErr, AuthSession, RequireRoot};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/personas",
            get(list_personas_handler).post(create_persona_handler),
        )
        .route("/api/personas/:pid", delete(delete_persona_handler))
        .route(
            "/api/templates",
            get(list_templates_handler).post(create_template_handler),
        )
        .route("/api/templates/:tid", delete(delete_template_handler))
        .route(
            "/api/skills",
            get(list_skills_handler).post(create_skill_handler),
        )
        .route(
            "/api/skills/:name",
            patch(patch_skill_handler).delete(delete_skill_handler),
        )
}

async fn list_personas_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(json!({"personas": st.db.list_personas()})))
}

#[derive(Deserialize)]
struct PersonaCreateReq {
    name: String,
    #[serde(default)]
    instructions: String,
    #[serde(default)]
    system_prompt: String,
}

async fn create_persona_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<PersonaCreateReq>,
) -> Result<Json<Value>, ApiErr> {
    let instr = if !body.instructions.is_empty() {
        &body.instructions
    } else {
        &body.system_prompt
    };
    let p = st
        .db
        .create_persona(&body.name, instr)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({"ok": true, "persona": p})))
}

async fn delete_persona_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    AxumPath(pid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st.db.delete_persona(&pid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Persona not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn list_templates_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(json!({"templates": st.db.list_templates()})))
}

#[derive(Deserialize)]
struct TemplateCreateReq {
    name: String,
    prompt: String,
}

async fn create_template_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<TemplateCreateReq>,
) -> Result<Json<Value>, ApiErr> {
    let t = st
        .db
        .create_template(&body.name, &body.prompt)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({"ok": true, "template": t})))
}

async fn delete_template_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    AxumPath(tid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st.db.delete_template(&tid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Template not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn list_skills_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(json!({"skills": list_skills(&st.db)})))
}

#[derive(Deserialize)]
struct SkillCreateReq {
    name: String,
    #[serde(default)]
    description: String,
    content: String,
    #[serde(default = "default_true")]
    enabled: bool,
}
fn default_true() -> bool {
    true
}

async fn create_skill_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    Json(body): Json<SkillCreateReq>,
) -> Result<Json<Value>, ApiErr> {
    let sk = save_skill(
        &st.db,
        &body.name,
        &body.description,
        &body.content,
        body.enabled,
    )
    .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({"ok": true, "skill": sk})))
}

async fn patch_skill_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let Some(cur) = get_skill(&st.db, &name) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Skill not found"));
    };
    let content = body["content"].as_str().unwrap_or(&cur.content);
    let desc = body["description"].as_str().unwrap_or(&cur.description);
    let en = body["enabled"].as_bool().unwrap_or(cur.enabled);
    if body.get("content").is_some() || body.get("description").is_some() {
        let sk = save_skill(&st.db, &cur.name, desc, content, en)
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
        return Ok(Json(json!({"ok": true, "skill": sk})));
    }
    if body.get("enabled").and_then(|v| v.as_bool()).is_some() {
        if let Some(sk) = set_skill_enabled(&st.db, &name, en) {
            return Ok(Json(json!({"ok": true, "skill": sk})));
        }
    }
    Ok(Json(json!({"ok": true, "skill": cur})))
}

async fn delete_skill_handler(
    _auth: RequireRoot,
    State(st): State<AppState>,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !delete_skill(&st.db, &name) {
        return Err(api_err(StatusCode::NOT_FOUND, "Skill not found"));
    }
    Ok(Json(json!({"ok": true})))
}
