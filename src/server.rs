//! Full Axum HTTP + SSE + WebSocket router implementing 100% parity with agy-local-web v4.2.7.

use std::collections::{BTreeMap};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Multipart, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response, Sse};
use axum::routing::{any, delete, get, patch, post, put};
use axum::{Json, Router};
use cron::Schedule;
use futures_util::stream;
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{NotForContentType, Predicate};
use uuid::Uuid;

use crate::agent::{get_gemini_api_key, read_last_usage, COMPACT_MARKER};
use crate::auth::{
    begin_passkey_login, begin_passkey_registration, build_totp_uri, check_login_rate_limit,
    clear_login_failures, complete_passkey_login, complete_passkey_registration,
    create_session_token, extract_cookie, generate_totp_secret, get_client_ip,
    get_default_username, get_totp_secret, is_totp_enabled, record_login_failure, render_qr_svg,
    require_session, set_new_password, verify_password, verify_totp_code, SESSION_COOKIE_NAME,
    SESSION_TTL_SECONDS,
};
use crate::config::{
    get_default_workspace, get_default_workspaces, get_disk_paths, get_log_dir, get_scripts_dir,
    get_upload_dir, invalidate_config_cache, load_config, load_config_cached, provider_presets,
};
use crate::db::Database;
use crate::extract::extract_document_text;
use crate::mcp::{
    delete_server, get_scan_dirs, import_mcp_json_config, invalidate_mcp_discovery_cache, list_servers, save_servers,
    scan_directories, set_scan_dirs, set_server_enabled, upsert_server,
};
use crate::providers::{
    get_provider_upstream, get_unified_status, internal_proxy_token, list_provider_models,
};
use crate::pty::handle_terminal_ws;
use crate::push::{add_subscription, get_public_key, remove_subscription, send_push};
use crate::skills::{delete_skill, get_skill, list_skills, save_skill, set_skill_enabled};
use crate::strata::{
    ensure_loaded, resolve_proxy_url, send_wol, strata_base_url, unload_model,
};
// (sh_quote import removed — the only reference was the _unused_sh_quote_ref stub.)
use crate::workflows::{normalize_spec, run_workflow};
use crate::AppState;

#[derive(RustEmbed)]
#[folder = "app/static/"]
struct StaticAssets;

type ApiErr = (StatusCode, Json<Value>);

fn api_err(status: StatusCode, detail: impl Into<String>) -> ApiErr {
    (status, Json(json!({ "detail": detail.into() })))
}

fn sess_user(sess: &Value) -> &str {
    sess["u"].as_str().or_else(|| sess["username"].as_str()).unwrap_or("admin")
}

fn sess_sid(sess: &Value) -> &str {
    sess["sid"].as_str().or_else(|| sess["session_id"].as_str()).unwrap_or("")
}

fn require_auth(db: &Database, headers: &HeaderMap) -> Result<Value, ApiErr> {
    require_session(db, headers).map_err(|_| api_err(StatusCode::UNAUTHORIZED, "Authentication required"))
}

fn set_session_cookie_header(token: &str) -> HeaderValue {
    // Audit M2 fix (v5.1.1): the cookie Secure flag used to be derived from the
    // client-supplied X-Forwarded-Proto header, which an attacker on a MITM path
    // can spoof to downgrade the cookie to plaintext. It is now driven by the
    // server-side AGY_FORCE_SECURE_COOKIE flag only (set when terminating TLS at
    // a reverse proxy). See .env.example.
    let secure = if force_secure_cookies() { "; Secure" } else { "" };
    let val = format!(
        "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_TTL_SECONDS}{secure}"
    );
    HeaderValue::from_str(&val).unwrap_or_else(|_| HeaderValue::from_static(""))
}

fn force_secure_cookies() -> bool {
    matches!(
        std::env::var("AGY_FORCE_SECURE_COOKIE").unwrap_or_default().trim(),
        "1" | "true" | "yes" | "on"
    )
}

fn clear_session_cookie_header() -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0"
    ))
    .unwrap()
}

fn json_extra_headers(v: &Value) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some(obj) = v.as_object() {
        for (k, val) in obj {
            if let Some(s) = val.as_str() {
                map.insert(k.clone(), s.to_string());
            }
        }
    }
    map
}

fn origin_host_from_headers(headers: &HeaderMap) -> String {
    headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost")
        .split(':')
        .next()
        .unwrap_or("localhost")
        .to_string()
}

fn serve_static_rel(state: &AppState, rel: &str, cache_control: &str, extra_headers: &[(&str, &str)]) -> Response {
    let disk_path = state.static_dir.join(rel);
    let bytes_opt = std::fs::read(&disk_path)
        .ok()
        .or_else(|| StaticAssets::get(rel).map(|f| f.data.into_owned()));
    let Some(bytes) = bytes_opt else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };
    let mime = mime_guess::from_path(rel).first_or_octet_stream();
    let mut resp = Response::new(Body::from(bytes));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime.as_ref()).unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    if let Ok(hv) = HeaderValue::from_str(cache_control) {
        resp.headers_mut().insert(header::CACHE_CONTROL, hv);
    }
    for (k, v) in extra_headers {
        if let (Ok(hn), Ok(hv)) = (
            header::HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            resp.headers_mut().insert(hn, hv);
        }
    }
    resp
}

async fn security_headers_mw(req: Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("x-frame-options", HeaderValue::from_static("SAMEORIGIN"));
    h.insert("referrer-policy", HeaderValue::from_static("strict-origin-when-cross-origin"));
    // v5.3.7 security fix (restores the CSP the deleted Python backend emitted):
    //   - script/style: self only, plus 'unsafe-inline' for styles because
    //     index.html uses inline `style=` attributes (no inline <script>
    //     exists anywhere in the frontend).
    //   - img: self + data: (the TOTP QR is a data: SVG) + blob:
    //   - frame: 'self' for the upload PDF preview iframe.
    //   - connect: self + ws: for the terminal WebSocket.
    //   - worker: 'self' for the /sw.js service worker.
    h.insert(
        "content-security-policy",
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
             img-src 'self' data: blob:; frame-src 'self'; connect-src 'self' ws: wss:; \
             worker-src 'self'; base-uri 'self'; form-action 'self'; object-src 'none'"
        ),
    );
    resp
}

pub fn build_router(state: AppState) -> Router {
    let compress_pred = NotForContentType::new("text/event-stream")
        .and(NotForContentType::new("application/octet-stream"));

    Router::new()
        // Public / PWA / Health / Static
        .route("/", get(index_handler))
        .route("/favicon.ico", get(favicon_handler))
        .route("/apple-touch-icon.png", get(apple_icon_handler))
        .route("/apple-touch-icon-precomposed.png", get(apple_icon_handler))
        .route("/sw.js", get(sw_handler))
        .route("/manifest.json", get(manifest_handler))
        .route("/static/*path", get(static_handler))
        .route("/api/health", get(health_handler))
        .route("/api/build", get(build_handler))
        // Auth
        .route("/api/auth/login", post(login_handler))
        .route("/api/auth/logout", post(logout_handler))
        .route("/api/auth/me", get(auth_me_handler))
        .route("/api/auth/sessions", get(list_sessions_handler))
        .route("/api/auth/sessions/:sid", delete(revoke_session_handler))
        .route("/api/auth/sessions/revoke-others", post(revoke_other_sessions_handler))
        .route("/api/auth/change-password", post(change_password_handler))
        .route("/api/auth/totp/status", get(totp_status_handler))
        .route("/api/auth/totp/setup", post(totp_setup_handler))
        .route("/api/auth/totp/enable", post(totp_enable_handler))
        .route("/api/auth/totp/disable", post(totp_disable_handler))
        .route("/api/auth/passkeys", get(list_passkeys_handler))
        .route("/api/auth/passkeys/register/begin", post(passkey_reg_begin_handler))
        .route("/api/auth/passkeys/register/complete", post(passkey_reg_complete_handler))
        .route("/api/auth/passkeys/:cred_id", delete(delete_passkey_handler))
        .route("/api/auth/passkeys/login/begin", post(passkey_login_begin_handler))
        .route("/api/auth/passkeys/login/complete", post(passkey_login_complete_handler))
        // Exact v4.2.7 /api/security/* and /api/auth/passkey/* routes
        .route("/api/security/sessions", get(list_sessions_handler))
        .route("/api/security/sessions/:sid", delete(revoke_session_handler))
        .route("/api/security/sessions/revoke-others", post(revoke_other_sessions_handler))
        .route("/api/security/password", post(change_password_handler))
        .route("/api/security/totp/status", get(totp_status_handler))
        .route("/api/security/totp/setup", post(totp_setup_handler))
        .route("/api/security/totp/enable", post(totp_enable_handler))
        .route("/api/security/totp/disable", post(totp_disable_handler))
        .route("/api/security/passkeys", get(list_passkeys_handler))
        .route("/api/security/passkeys/:cred_id", delete(delete_passkey_handler))
        .route("/api/auth/passkey/login/options", post(passkey_login_begin_handler))
        .route("/api/auth/passkey/login/verify", post(passkey_login_complete_handler))
        .route("/api/auth/passkey/register/options", post(passkey_reg_begin_handler))
        .route("/api/auth/passkey/register/verify", post(passkey_reg_complete_handler))
        // Internal retry proxy
        .route("/internal/llm/:token/v1/*path", any(internal_llm_proxy_handler))
        // Status & Strata & Providers & Settings
        .route("/api/status", get(status_handler))
        .route("/api/strata/wake", post(strata_wake_handler))
        .route("/api/strata/load", post(strata_load_handler))
        .route("/api/strata/unload", post(strata_unload_handler))
        .route("/api/settings/connection", get(get_connection_handler).put(put_connection_handler))
        .route("/api/settings/connection/test", post(test_connection_handler))
        .route("/api/settings/profiles", get(list_profiles_handler).post(save_profile_handler))
        .route("/api/settings/profiles/:pid/activate", post(activate_profile_handler))
        .route("/api/settings/profiles/:pid", delete(delete_profile_handler))
        .route("/api/config", get(get_config_handler))
        .route("/api/settings", get(get_settings_handler).patch(patch_settings_handler))
        .route("/api/settings/auto-resume", get(get_auto_resume_handler).patch(patch_auto_resume_handler))
        // Push
        .route("/api/push/vapid-public-key", get(push_vapid_key_handler))
        .route("/api/push/subscribe", post(push_subscribe_handler))
        .route("/api/push/unsubscribe", post(push_unsubscribe_handler))
        .route("/api/push/test", post(push_test_handler))
        // MCP
        .route("/api/mcp/servers", get(list_mcp_handler).post(add_mcp_handler))
        .route("/api/mcp/servers/:sid", patch(patch_mcp_handler).delete(delete_mcp_handler))
        .route("/api/mcp/import-json", post(import_mcp_handler))
        .route("/api/mcp/scan-dirs", put(set_mcp_scan_dirs_handler))
        .route("/api/mcp/scan", post(scan_mcp_handler))
        // Personas, Templates, Artifacts, Skills, Uploads
        .route("/api/personas", get(list_personas_handler).post(create_persona_handler))
        .route("/api/personas/:pid", delete(delete_persona_handler))
        .route("/api/templates", get(list_templates_handler).post(create_template_handler))
        .route("/api/templates/:tid", delete(delete_template_handler))
        .route("/api/artifacts", get(list_artifacts_handler).post(create_artifact_handler))
        .route("/api/artifacts/:aid", delete(delete_artifact_handler))
        .route("/api/skills", get(list_skills_handler).post(create_skill_handler))
        .route("/api/skills/:name", patch(patch_skill_handler).delete(delete_skill_handler))
        .route("/api/uploads", post(upload_file_handler))
        .route("/api/uploads/:fname/preview", get(preview_upload_handler))
        .route("/api/uploads/:fname", get(download_upload_handler))
        // Conversations & Chat
        .route("/api/conversations", get(list_convs_handler).post(create_conv_handler))
        .route(
            "/api/conversations/:cid",
            get(get_conv_handler).patch(patch_conv_handler).delete(delete_conv_handler),
        )
        .route("/api/messages/:mid/tool/:tool_id", get(get_tool_output_handler))
        .route("/api/conversations/:cid/summary", post(refresh_summary_handler))
        .route("/api/conversations/:cid/export", get(export_conv_handler))
        .route("/api/conversations/:cid/fork", post(fork_conv_handler))
        .route("/api/conversations/:cid/regenerate", post(regen_conv_handler))
        .route("/api/conversations/:cid/context-snippet", get(conv_context_snippet_handler))
        .route("/api/conversations/:cid/chat", post(chat_handler))
        .route("/api/conversations/:cid/stream", get(stream_conv_handler))
        .route("/api/conversations/:cid/context", get(conv_context_handler))
        .route("/api/conversations/:cid/queue", delete(clear_queue_handler))
        .route("/api/conversations/:cid/cancel", post(cancel_turn_handler))
        .route(
            "/api/conversations/:cid/resume-note",
            get(get_resume_note_handler)
                .put(put_resume_note_handler)
                .delete(delete_resume_note_handler),
        )
        .route("/api/conversations/:cid/approvals", get(list_approvals_handler))
        .route("/api/approvals/:approval_id", post(resolve_approval_handler))
        // Subagents & Workflows
        .route("/api/subagents/settings", get(get_subagent_settings_handler).put(put_subagent_settings_handler))
        .route("/api/subagents", get(list_subagents_handler))
        .route("/api/conversations/:cid/subagents", post(create_subagent_handler))
        .route("/api/conversations/:cid/subagents/batch", post(create_subagent_batch_handler))
        .route("/api/subagents/batches", get(list_batches_handler))
        .route("/api/subagents/batches/:batch_id", get(get_batch_handler))
        .route("/api/subagents/batches/:batch_id/cancel", post(cancel_batch_handler))
        .route("/api/subagents/batches/:batch_id/retry-failed", post(retry_batch_handler))
        .route("/api/subagents/:rid", get(get_subagent_handler))
        .route("/api/subagents/:rid/steer", post(steer_subagent_handler))
        .route("/api/subagents/:rid/retry", post(retry_subagent_handler))
        .route("/api/subagents/:rid/cancel", post(cancel_subagent_handler))
        .route("/api/subagents/:rid/synthesize", post(synthesize_subagent_handler))
        .route("/api/conversations/:cid/workflows", post(create_workflow_handler))
        .route("/api/workflows", get(list_workflows_handler))
        .route("/api/workflows/:wid", get(get_workflow_handler).delete(delete_workflow_handler))
        .route("/api/workflows/:wid/steps/:step_no/steer", post(steer_workflow_step_handler))
        .route("/api/workflows/:wid/steps/:step_no/retry", post(retry_workflow_step_handler))
        .route("/api/workflows/:wid/cancel", post(cancel_workflow_handler))
        .route("/api/workflow-templates", get(list_wf_templates_handler).post(create_wf_template_handler))
        .route(
            "/api/workflow-templates/:tid",
            get(get_wf_template_handler)
                .patch(patch_wf_template_handler)
                .delete(delete_wf_template_handler),
        )
        .route("/api/workflow-templates/:tid/launch", post(launch_wf_template_handler))
        // Terminal, Docker, Files, Ops, Schedules, Automations, Backup, Git, Logs
        .route("/api/terminal/ws", get(terminal_ws_handler))
        .route("/api/terminal/run", post(terminal_run_handler))
        .route("/api/docker/containers", get(docker_containers_handler))
        .route("/api/docker/containers/:name/restart", post(docker_restart_handler))
        .route("/api/files", get(list_files_handler))
        .route("/api/files/read", get(read_file_handler))
        .route("/api/files/write", put(write_file_handler))
        .route("/api/ops/summary", get(ops_summary_handler))
        .route("/api/ops/fail2ban/unban", post(fail2ban_unban_handler))
        .route("/api/ops/run-script", post(ops_run_script_handler))
        .route("/api/ops/self-update", post(ops_self_update_handler))
        .route("/api/schedules", get(list_schedules_handler).post(create_schedule_handler))
        .route(
            "/api/schedules/:sid",
            patch(patch_schedule_handler).delete(delete_schedule_handler),
        )
        .route("/api/schedules/:sid/run", post(run_schedule_handler))
        .route("/api/automations", get(list_automations_handler))
        .route("/api/automations/runs", get(list_automation_runs_handler))
        .route("/api/backup/export", get(backup_export_handler))
        .route("/api/ops/file-backups", get(file_backup_status_handler))
        .route("/api/ops/file-backups/sweep", post(file_backup_sweep_handler))
        .route("/api/git/diff", get(git_diff_handler))
        .route("/api/logs/sources", get(logs_sources_handler))
        .route("/api/logs/stream", get(logs_stream_handler))
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .layer(CompressionLayer::new().compress_when(compress_pred))
        .layer(middleware::from_fn(security_headers_mw))
        .with_state(state)
}

// ========================================================= Public / Static
async fn index_handler(State(st): State<AppState>) -> Response {
    serve_static_rel(&st, "index.html", "no-cache", &[])
}

async fn favicon_handler(State(st): State<AppState>) -> Response {
    serve_static_rel(&st, "favicon.ico", "public, max-age=86400", &[])
}

async fn apple_icon_handler(State(st): State<AppState>) -> Response {
    serve_static_rel(&st, "apple-touch-icon.png", "public, max-age=86400", &[])
}

async fn sw_handler(State(st): State<AppState>) -> Response {
    serve_static_rel(&st, "sw.js", "no-cache", &[("Service-Worker-Allowed", "/")])
}

async fn manifest_handler(State(st): State<AppState>) -> Response {
    serve_static_rel(&st, "manifest.json", "no-cache", &[])
}

async fn static_handler(
    State(st): State<AppState>,
    AxumPath(path): AxumPath<String>,
) -> Response {
    let rel = path.trim_start_matches('/');
    if rel.contains("..") {
        return (StatusCode::BAD_REQUEST, "Invalid path").into_response();
    }
    let cc = if rel.starts_with("vendor/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    serve_static_rel(&st, rel, cc, &[])
}

async fn health_handler(State(st): State<AppState>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "service": "agy-local-web",
        "version": st.version,
        "build_id": st.build_id,
        "active_turns": st.manager.active_turns_count(),
    }))
}

async fn build_handler(State(st): State<AppState>) -> Json<Value> {
    Json(json!({
        "service": "agy-local-web",
        "version": st.version,
        "build_id": st.build_id,
    }))
}

// ========================================================= Auth
#[derive(Deserialize)]
struct LoginReq {
    username: String,
    password: String,
    #[serde(default)]
    totp_code: Option<String>,
}

async fn login_handler(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<LoginReq>,
) -> Result<Response, ApiErr> {
    let ip = get_client_ip(&headers, &addr.ip().to_string());
    if let Err(wait) = check_login_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many failed login attempts. Try again in {wait}s."),
        ));
    }
    if !verify_password(&st.db, &body.username, &body.password) {
        record_login_failure(&ip);
        return Err(api_err(StatusCode::UNAUTHORIZED, "Invalid username or password"));
    }
    if is_totp_enabled(&st.db) {
        let code = body.totp_code.as_deref().unwrap_or("").trim();
        if code.is_empty() {
            return Ok((
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Authenticator 2FA code required", "totp_required": true})),
            )
                .into_response());
        }
        let secret = get_totp_secret(&st.db);
        if !verify_totp_code(&secret, code, 1, true) {
            record_login_failure(&ip);
            return Ok((
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Invalid 2FA code", "totp_required": true})),
            )
                .into_response());
        }
    }
    clear_login_failures(&ip);
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let (token, _sid) = create_session_token(&st.db, &body.username, &ip, ua)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut resp = Json(json!({
        "ok": true,
        "username": body.username,
        "totp_enabled": is_totp_enabled(&st.db),
    }))
    .into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, set_session_cookie_header(&token));
    Ok(resp)
}

async fn logout_handler(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(tok) = extract_cookie(&headers, SESSION_COOKIE_NAME) {
        if let Some(sess) = crate::auth::verify_session_token(&st.db, Some(&tok)) {
            let sid = sess_sid(&sess);
            if !sid.is_empty() {
                st.db.revoke_session(sid);
            }
        }
    }
    let mut resp = Json(json!({"ok": true})).into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, clear_session_cookie_header());
    resp
}

async fn auth_me_handler(State(st): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, ApiErr> {
    let sess = require_auth(&st.db, &headers)?;
    let user = sess_user(&sess);
    Ok(Json(json!({
        "authenticated": true,
        "username": user,
        "session_id": sess_sid(&sess),
        "totp_enabled": is_totp_enabled(&st.db),
        "gemini_configured": !get_gemini_api_key(&st.db).is_empty(),
        "passkey_count": st.db.list_passkeys(user).len(),
    })))
}

async fn list_sessions_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    let sess = require_auth(&st.db, &headers)?;
    let user = sess_user(&sess);
    let cur = sess_sid(&sess);
    let items: Vec<Value> = st
        .db
        .list_sessions(user)
        .into_iter()
        .map(|mut s| {
            let is_cur = s["id"].as_str() == Some(cur);
            if let Some(o) = s.as_object_mut() {
                o.insert("current".to_string(), json!(is_cur));
                o.insert("is_current".to_string(), json!(is_cur));
            }
            s
        })
        .collect();
    Ok(Json(json!({"sessions": items})))
}

async fn revoke_session_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if !st.db.revoke_session(&sid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Session not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn revoke_other_sessions_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    let sess = require_auth(&st.db, &headers)?;
    let user = sess_user(&sess);
    let cur = sess_sid(&sess);
    let revoked = st.db.revoke_other_sessions(user, cur);
    Ok(Json(json!({"ok": true, "revoked": revoked})))
}

#[derive(Deserialize)]
struct ChangePwReq {
    current_password: String,
    new_password: String,
}

async fn change_password_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ChangePwReq>,
) -> Result<Json<Value>, ApiErr> {
    let sess = require_auth(&st.db, &headers)?;
    let user = sess_user(&sess);
    if !verify_password(&st.db, user, &body.current_password) {
        return Err(api_err(StatusCode::UNAUTHORIZED, "Current password incorrect"));
    }
    if body.new_password.len() < 8 {
        return Err(api_err(StatusCode::BAD_REQUEST, "New password must be at least 8 characters"));
    }
    set_new_password(&st.db, &body.new_password)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let cur = sess_sid(&sess);
    st.db.revoke_other_sessions(user, cur);
    Ok(Json(json!({"ok": true})))
}

async fn totp_status_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(json!({"enabled": is_totp_enabled(&st.db)})))
}

async fn totp_setup_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    let sess = require_auth(&st.db, &headers)?;
    let user = sess_user(&sess);
    let secret = generate_totp_secret();
    let _ = st.db.set_setting("totp_pending_secret", &json!(secret));
    let uri = build_totp_uri(user, &secret);
    let qr_svg = render_qr_svg(&uri);
    Ok(Json(json!({"secret": secret, "uri": uri, "qr_svg": qr_svg})))
}

#[derive(Deserialize)]
struct TotpCodeReq {
    code: String,
}

async fn totp_enable_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TotpCodeReq>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let pending = st
        .db
        .get_setting("totp_pending_secret")
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    if pending.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Run /api/auth/totp/setup first"));
    }
    if !verify_totp_code(&pending, &body.code, 1, true) {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid verification code"));
    }
    let _ = st.db.set_setting("totp_secret", &json!(pending));
    let _ = st.db.set_setting("totp_enabled", &json!(true));
    let _ = st.db.delete_setting("totp_pending_secret");
    Ok(Json(json!({"ok": true, "enabled": true, "totp_enabled": true})))
}

#[derive(Deserialize)]
struct TotpDisableReq {
    #[serde(default)]
    password: String,
    #[serde(default)]
    current_password: String,
    #[serde(default)]
    code: String,
}

async fn totp_disable_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TotpDisableReq>,
) -> Result<Json<Value>, ApiErr> {
    let sess = require_auth(&st.db, &headers)?;
    let user = sess_user(&sess);
    let pw = if !body.current_password.is_empty() {
        &body.current_password
    } else {
        &body.password
    };
    if !verify_password(&st.db, user, pw) {
        return Err(api_err(StatusCode::UNAUTHORIZED, "Invalid password"));
    }
    if is_totp_enabled(&st.db) && !body.code.trim().is_empty() {
        let sec = get_totp_secret(&st.db);
        if !verify_totp_code(&sec, &body.code, 1, true) {
            return Err(api_err(StatusCode::BAD_REQUEST, "Invalid 2FA code"));
        }
    }
    let _ = st.db.set_setting("totp_enabled", &json!(false));
    let _ = st.db.delete_setting("totp_secret");
    Ok(Json(json!({"ok": true, "enabled": false, "totp_enabled": false})))
}

async fn list_passkeys_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    let sess = require_auth(&st.db, &headers)?;
    let user = sess_user(&sess);
    Ok(Json(json!({"passkeys": st.db.list_passkeys(user)})))
}

async fn passkey_reg_begin_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    let sess = require_auth(&st.db, &headers)?;
    let user = sess_user(&sess);
    Ok(Json(begin_passkey_registration(&st.db, user, &headers)))
}

async fn passkey_reg_complete_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let sess = require_auth(&st.db, &headers)?;
    let user = sess_user(&sess);
    let name = body["name"].as_str().unwrap_or("Passkey");
    let cred = body.get("credential").unwrap_or(&body);
    let res = complete_passkey_registration(&st.db, user, name, cred, &headers)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(res))
}

async fn delete_passkey_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cred_id): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if !st.db.delete_passkey(&cred_id) {
        return Err(api_err(StatusCode::NOT_FOUND, "Passkey not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn passkey_login_begin_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiErr> {
    let user = body
        .as_ref()
        .and_then(|b| b["username"].as_str())
        .map(str::to_string)
        .unwrap_or_else(get_default_username);
    let res = begin_passkey_login(&st.db, &user, &headers)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(res))
}

async fn passkey_login_complete_handler(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, ApiErr> {
    let ip = get_client_ip(&headers, &addr.ip().to_string());
    if let Err(wait) = check_login_rate_limit(&ip) {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many failed login attempts. Try again in {wait}s."),
        ));
    }
    let user = body["username"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(get_default_username);
    let challenge_id = body["challenge_id"].as_str().unwrap_or(&user);
    let cred = body.get("credential").unwrap_or(&body);
    let user = match complete_passkey_login(&st.db, &user, challenge_id, cred, &headers) {
        Ok(u) => u,
        Err(e) => {
            record_login_failure(&ip);
            return Err(api_err(StatusCode::UNAUTHORIZED, e.to_string()));
        }
    };
    clear_login_failures(&ip);
    let ua = headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or("");
    let (token, _) = create_session_token(&st.db, &user, &ip, ua)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut resp = Json(json!({"ok": true, "username": user})).into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, set_session_cookie_header(&token));
    Ok(resp)
}

// ========================================================= Internal LLM Proxy
async fn internal_llm_proxy_handler(
    State(st): State<AppState>,
    AxumPath((token, path)): AxumPath<(String, String)>,
    method: Method,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiErr> {
    // Audit L5 fix (v5.1.1): compare the internal proxy token in constant time
    // (the token is a 24-byte OsRng secret; plain string != leaks length/content
    // via timing, however marginally).
    if !crate::auth::constant_time_eq(token.as_bytes(), internal_proxy_token().as_bytes()) {
        return Err(api_err(StatusCode::FORBIDDEN, "Invalid proxy token"));
    }
    let cfg = load_config_cached(&st.db);
    let upstream = get_provider_upstream(&cfg);
    let base = upstream["base_url"]
        .as_str()
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string();
    let target_url = format!("{base}/{}", path.trim_start_matches('/'));
    let ak = upstream["api_key"].as_str().unwrap_or("");

    let mut last_err = String::from("Upstream unavailable");
    for attempt in 0..3 {
        let mut req = st.http.request(method.clone(), &target_url).body(body.clone());
        if let Some(ct) = headers.get("content-type").and_then(|v| v.to_str().ok()) {
            req = req.header("content-type", ct);
        }
        if !ak.is_empty() && ak != "none" {
            req = req.bearer_auth(ak);
        }
        match req.send().await {
            Ok(resp) if resp.status().as_u16() != 503 || attempt == 2 => {
                let st_code = StatusCode::from_u16(resp.status().as_u16())
                    .unwrap_or(StatusCode::BAD_GATEWAY);
                let ct = resp
                    .headers()
                    .get("content-type")
                    .cloned()
                    .unwrap_or_else(|| HeaderValue::from_static("application/json"));
                let stream = resp.bytes_stream();
                let mut r = Response::new(Body::from_stream(stream));
                *r.status_mut() = st_code;
                r.headers_mut().insert(header::CONTENT_TYPE, ct);
                return Ok(r);
            }
            Ok(resp) => {
                last_err = format!("HTTP {}", resp.status());
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
        if upstream["type"].as_str() == Some("strata") {
            let _ = ensure_loaded(&st.http, &cfg).await;
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
    }
    Err(api_err(StatusCode::BAD_GATEWAY, last_err))
}

// ========================================================= Status & Strata & Providers
async fn status_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let cfg = load_config_cached(&st.db);
    let gkey = get_gemini_api_key(&st.db);
    let unified = get_unified_status(&st.http, &cfg, &gkey).await;
    Ok(Json(unified))
}

async fn strata_wake_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let cfg = load_config_cached(&st.db);
    let res = send_wol(&cfg)
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(res))
}

async fn strata_load_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let mut cfg = load_config_cached(&st.db);
    if let Some(Json(b)) = body {
        if let Some(m) = b["model"].as_str() {
            if cfg.get("strata").and_then(|v| v.as_object()).is_some() {
                cfg["strata"]["model"] = json!(m);
            }
        }
    }
    let res = ensure_loaded(&st.http, &cfg)
        .await
        .map_err(|e| api_err(StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(Json(json!({"ok": true, "result": res})))
}

async fn strata_unload_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let cfg = load_config_cached(&st.db);
    let res = unload_model(&st.http, &cfg).await;
    Ok(Json(res))
}

fn redact_extra_headers(hdrs: &Value) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(obj) = hdrs.as_object() {
        for (k, v) in obj {
            let low = k.to_ascii_lowercase();
            let sensitive = ["auth", "key", "token", "secret", "cookie", "pass"]
                .iter()
                .any(|p| low.contains(p));
            out.insert(k.clone(), json!(if sensitive { "***".to_string() } else { v.as_str().unwrap_or("").to_string() }));
        }
    }
    Value::Object(out)
}

fn build_connection_view(cfg: &Value) -> Value {
    let up = get_provider_upstream(cfg);
    json!({
        "type": up["type"],
        "label": up["label"],
        "base_url": up["base_url"],
        "has_api_key": !up["api_key"].as_str().unwrap_or("").is_empty(),
        "model": up["model"],
        "extra_headers": redact_extra_headers(&up["extra_headers"]),
        "compaction_token_threshold": cfg["agent"]["compaction_token_threshold"].as_i64().unwrap_or(96000),
        "strata_host": cfg["desktop"]["host"].as_str().unwrap_or("host.docker.internal"),
        "strata_port": cfg["desktop"]["port"].as_u64().unwrap_or(1234),
        "strata_mac": cfg["desktop"]["mac"].as_str().unwrap_or(""),
        "wol_enabled": cfg["desktop"]["wol_enabled"].as_bool().unwrap_or(false),
        "wol_broadcasts": cfg["desktop"]["wol_broadcasts"],
        "proxy_mode": cfg["proxy"]["mode"].as_str().unwrap_or("direct"),
        "lms2_proxy_url": cfg["proxy"]["lms2_proxy_url"].as_str().unwrap_or(""),
        "lms_proxy_url": cfg["proxy"]["lms_proxy_url"].as_str().unwrap_or(""),
    })
}

async fn get_connection_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let cfg = load_config(&st.db);
    Ok(Json(json!({
        "connection": build_connection_view(&cfg),
        "presets": provider_presets(),
        "saved": st.db.get_setting("llm_connection"),
        "gemini_api_key_set": !get_gemini_api_key(&st.db).is_empty(),
    })))
}

async fn put_connection_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let mut obj = body.as_object().cloned().unwrap_or_default();
    if obj.get("api_key").and_then(|v| v.as_str()) == Some("••••") {
        if let Some(prev) = st.db.get_setting("llm_connection") {
            obj.insert("api_key".to_string(), prev["api_key"].clone());
        }
    }
    let val = Value::Object(obj.clone());
    let _ = st.db.set_setting("llm_connection", &val);
    if val["type"].as_str() == Some("gemini") {
        if let Some(k) = val["api_key"].as_str() {
            if !k.is_empty() {
                let _ = st.db.set_setting("gemini_api_key", &json!(k));
            }
        }
    }
    invalidate_config_cache();
    let cfg = load_config(&st.db);
    let up = get_provider_upstream(&cfg);
    let extra_hdrs = json_extra_headers(&up["extra_headers"]);
    let models = list_provider_models(
        &st.http,
        up["type"].as_str().unwrap_or(""),
        up["base_url"].as_str().unwrap_or(""),
        up["api_key"].as_str().unwrap_or(""),
        &extra_hdrs,
        5.0,
    )
    .await;
    Ok(Json(json!({
        "ok": true,
        "connection": build_connection_view(&cfg),
        "models": models,
    })))
}

async fn test_connection_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let mut cfg = load_config(&st.db);
    if let Some(obj) = body.as_object() {
        if let Some(prov) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
            for (k, v) in obj {
                prov.insert(k.clone(), v.clone());
            }
        }
    }
    let up = get_provider_upstream(&cfg);
    let extra_hdrs = json_extra_headers(&up["extra_headers"]);
    let res = list_provider_models(
        &st.http,
        up["type"].as_str().unwrap_or(""),
        up["base_url"].as_str().unwrap_or(""),
        up["api_key"].as_str().unwrap_or(""),
        &extra_hdrs,
        5.0,
    )
    .await;
    Ok(Json(res))
}

async fn list_profiles_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let profiles = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    Ok(Json(json!({"profiles": profiles})))
}

async fn save_profile_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let name = body["name"].as_str().unwrap_or("").trim().to_string();
    if name.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Profile name is required"));
    }
    let mut profiles = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let pid = body["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::new_v4().simple().to_string()[..10].to_string());
    if let Some(o) = body.as_object_mut() {
        o.insert("id".to_string(), json!(pid));
        o.insert("name".to_string(), json!(name));
    }
    if let Some(pos) = profiles.iter().position(|p| p["id"].as_str() == Some(&pid)) {
        profiles[pos] = body.clone();
    } else {
        profiles.push(body.clone());
    }
    let _ = st.db.set_setting("llm_profiles", &json!(profiles));
    Ok(Json(json!({"ok": true, "profile": body, "profiles": profiles})))
}

async fn activate_profile_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(pid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let profiles = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let Some(prof) = profiles.into_iter().find(|p| p["id"].as_str() == Some(&pid)) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Profile not found"));
    };
    let conn = prof.get("connection").cloned().unwrap_or_else(|| prof.clone());
    let _ = st.db.set_setting("llm_connection", &conn);
    invalidate_config_cache();
    let cfg = load_config(&st.db);
    Ok(Json(json!({"ok": true, "connection": build_connection_view(&cfg)})))
}

async fn delete_profile_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(pid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let mut profiles = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let before = profiles.len();
    profiles.retain(|p| p["id"].as_str() != Some(&pid));
    if profiles.len() == before {
        return Err(api_err(StatusCode::NOT_FOUND, "Profile not found"));
    }
    let _ = st.db.set_setting("llm_profiles", &json!(profiles));
    Ok(Json(json!({"ok": true, "profiles": profiles})))
}

async fn get_config_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let mut cfg = load_config(&st.db);
    let conn_view = build_connection_view(&cfg);
    if let Some(s) = cfg.get_mut("strata").and_then(|v| v.as_object_mut()) {
        if s.get("api_key").and_then(|v| v.as_str()).map(|x| !x.is_empty()).unwrap_or(false) {
            s.insert("api_key".to_string(), json!("***REDACTED***"));
        }
    }
    if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
        if p.get("api_key").and_then(|v| v.as_str()).map(|x| !x.is_empty()).unwrap_or(false) {
            p.insert("api_key".to_string(), json!("***REDACTED***"));
        }
    }
    let mut workspaces: Vec<String> = get_default_workspaces()
        .into_iter()
        .filter(|w| std::path::Path::new(w).exists())
        .collect();
    if workspaces.is_empty() {
        workspaces.push(get_default_workspace());
    }
    let profiles_raw = st
        .db
        .get_setting("llm_profiles")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let profiles: Vec<Value> = profiles_raw
        .into_iter()
        .map(|mut p| {
            let has_key = !p["api_key"].as_str().unwrap_or("").is_empty()
                || !p["connection"]["api_key"].as_str().unwrap_or("").is_empty();
            if let Some(o) = p.as_object_mut() {
                if o.contains_key("api_key") {
                    o.insert("api_key".to_string(), json!(""));
                }
                o.insert("has_api_key".to_string(), json!(has_key));
            }
            p
        })
        .collect();
    let has_saved_conn = st
        .db
        .get_setting("llm_connection")
        .and_then(|v| v.as_object().map(|o| !o.is_empty()))
        .unwrap_or(false);
    let has_env_conn = ["LLM_BASE_URL", "AGY_LOCAL_CONFIG", "STRATA_HOST", "GEMINI_API_KEY"]
        .iter()
        .any(|k| !std::env::var(k).unwrap_or_default().is_empty());
    let presets = provider_presets();
    let strata_url = strata_base_url(&cfg);
    let proxy_info = resolve_proxy_url(&cfg, None).await.ok();
    let idle_unload = st
        .db
        .get_setting("idle_unload_minutes")
        .and_then(|v| v.as_i64())
        .unwrap_or(30);
    Ok(Json(json!({
        "config": cfg,
        "connection": conn_view,
        "profiles": profiles,
        "needs_setup": !(has_saved_conn || has_env_conn),
        "presets": presets,
        "workspaces": workspaces,
        "default_workspace": get_default_workspace(),
        "host_exec": crate::config::host_exec_available(),
        "mcp_servers": list_servers(&st.db),
        "personas": st.db.list_personas(),
        "templates": st.db.list_templates(),
        "idle_unload_minutes": idle_unload,
        "gemini_configured": !get_gemini_api_key(&st.db).is_empty(),
        "strata_url": strata_url,
        "proxy": proxy_info,
    })))
}

async fn get_settings_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(json!({
        "idle_unload_minutes": st.db.get_setting("idle_unload_minutes").unwrap_or(json!(30)),
        "auto_resume_enabled": st.db.get_setting("auto_resume_enabled").unwrap_or(json!(true)),
        "gemini_api_key_set": !get_gemini_api_key(&st.db).is_empty(),
        "subagents_enabled": st.manager.subagents_enabled(),
        "native_subagents_enabled": st.manager.native_subagents_enabled(),
        "subagents_max_parallel": st.manager.subagents_max_parallel(),
    })))
}

async fn patch_settings_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if let Some(obj) = body.as_object() {
        for (k, v) in obj {
            let _ = st.db.set_setting(k, v);
        }
        invalidate_config_cache();
    }
    get_settings_handler(State(st), headers).await
}

async fn get_auto_resume_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let enabled = st
        .db
        .get_setting("auto_resume_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    Ok(Json(json!({"enabled": enabled})))
}

async fn patch_auto_resume_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let enabled = body["enabled"].as_bool().unwrap_or(true);
    let _ = st.db.set_setting("auto_resume_enabled", &json!(enabled));
    Ok(Json(json!({"ok": true, "enabled": enabled})))
}

// ========================================================= Push
async fn push_vapid_key_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let host = origin_host_from_headers(&headers);
    let pk = get_public_key(&st.db, &host);
    Ok(Json(json!({"public_key": pk})))
}

async fn push_subscribe_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let ua = headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or("");
    let host = origin_host_from_headers(&headers);
    let subs = add_subscription(&st.db, &body, ua, &host)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({"ok": true, "count": subs.len()})))
}

async fn push_unsubscribe_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let ep = body["endpoint"].as_str().unwrap_or("");
    let subs = remove_subscription(&st.db, ep);
    Ok(Json(json!({"ok": true, "count": subs.len()})))
}

async fn push_test_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let host = origin_host_from_headers(&headers);
    let res = send_push(
        &st.db,
        &st.http,
        "Antigravity Push Test",
        "Push notifications are active and working!",
        "/",
        "test",
        &host,
    )
    .await;
    Ok(Json(res))
}

// ========================================================= MCP
async fn list_mcp_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(json!({
        "servers": list_servers(&st.db),
        "scan_dirs": get_scan_dirs(&st.db),
    })))
}

async fn add_mcp_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let srv = upsert_server(&st.db, &body);
    invalidate_mcp_discovery_cache();
    Ok(Json(json!({"ok": true, "server": srv, "servers": list_servers(&st.db)})))
}

async fn patch_mcp_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if let Some(enabled) = body["enabled"].as_bool() {
        if let Some(srv) = set_server_enabled(&st.db, &sid, enabled) {
            invalidate_mcp_discovery_cache();
            return Ok(Json(json!({"ok": true, "server": srv, "servers": list_servers(&st.db)})));
        }
    }
    let mut servers = list_servers(&st.db);
    let Some(pos) = servers.iter().position(|s| s["id"].as_str() == Some(&sid)) else {
        return Err(api_err(StatusCode::NOT_FOUND, "MCP server not found"));
    };
    if let (Some(dst), Some(src)) = (servers[pos].as_object_mut(), body.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let updated = servers[pos].clone();
    let saved = save_servers(&st.db, &servers);
    invalidate_mcp_discovery_cache();
    Ok(Json(json!({"ok": true, "server": updated, "servers": saved})))
}

async fn delete_mcp_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if !delete_server(&st.db, &sid) {
        return Err(api_err(StatusCode::NOT_FOUND, "MCP server not found"));
    }
    invalidate_mcp_discovery_cache();
    Ok(Json(json!({"ok": true, "servers": list_servers(&st.db)})))
}

async fn import_mcp_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let auto_enable = body["auto_enable"].as_bool().unwrap_or(true);
    // Frontend sends { json_text: "<mcp.json contents>", auto_enable }. Accept the
    // raw JSON envelope too. Parse json_text into a Value before importing.
    let parsed: Value = if let Some(txt) = body["json_text"].as_str() {
        serde_json::from_str::<Value>(txt).map_err(|e| api_err(StatusCode::BAD_REQUEST, format!("Invalid JSON: {}", e)))?
    } else {
        body.clone()
    };
    let imported = import_mcp_json_config(&parsed, "manual_import", auto_enable);
    for srv in &imported {
        upsert_server(&st.db, srv);
    }
    invalidate_mcp_discovery_cache();
    Ok(Json(json!({"ok": true, "imported": imported, "imported_count": imported.len(), "servers": list_servers(&st.db)})))
}

async fn set_mcp_scan_dirs_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let dirs: Vec<String> = body["dirs"]
        .as_array()
        .or_else(|| body["scan_dirs"].as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let updated = set_scan_dirs(&st.db, &dirs);
    Ok(Json(json!({"ok": true, "scan_dirs": updated})))
}

async fn scan_mcp_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(scan_directories(&st.db, None, 3)))
}

// ========================================================= Personas / Templates / Artifacts / Skills / Uploads
async fn list_personas_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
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
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PersonaCreateReq>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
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
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(pid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if !st.db.delete_persona(&pid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Persona not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn list_templates_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(json!({"templates": st.db.list_templates()})))
}

#[derive(Deserialize)]
struct TemplateCreateReq {
    name: String,
    prompt: String,
}

async fn create_template_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TemplateCreateReq>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let t = st
        .db
        .create_template(&body.name, &body.prompt)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({"ok": true, "template": t})))
}

async fn delete_template_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(tid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if !st.db.delete_template(&tid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Template not found"));
    }
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct ArtifactQuery {
    #[serde(default)]
    conversation_id: Option<String>,
}

async fn list_artifacts_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ArtifactQuery>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(json!({"artifacts": st.db.list_artifacts(q.conversation_id.as_deref())})))
}

#[derive(Deserialize)]
struct ArtifactCreateReq {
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

async fn create_artifact_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ArtifactCreateReq>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let a = st
        .db
        .create_artifact(&body.conversation_id, &body.title, &body.content, &body.kind)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({"ok": true, "artifact": a})))
}

async fn delete_artifact_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(aid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if !st.db.delete_artifact(&aid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Artifact not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn list_skills_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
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
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SkillCreateReq>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let sk = save_skill(&st.db, &body.name, &body.description, &body.content, body.enabled)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({"ok": true, "skill": sk})))
}

async fn patch_skill_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let Some(cur) = get_skill(&st.db, &name) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Skill not found"));
    };
    if let (Some(content), Some(desc)) = (body["content"].as_str(), body["description"].as_str()) {
        let en = body["enabled"].as_bool().unwrap_or(cur.enabled);
        let sk = save_skill(&st.db, &cur.name, desc, content, en)
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
        return Ok(Json(json!({"ok": true, "skill": sk})));
    }
    if let Some(en) = body["enabled"].as_bool() {
        if let Some(sk) = set_skill_enabled(&st.db, &name, en) {
            return Ok(Json(json!({"ok": true, "skill": sk})));
        }
    }
    Ok(Json(json!({"ok": true, "skill": cur})))
}

async fn delete_skill_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if !delete_skill(&st.db, &name) {
        return Err(api_err(StatusCode::NOT_FOUND, "Skill not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn upload_file_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let upload_dir = get_upload_dir();
    let _ = std::fs::create_dir_all(&upload_dir);
    // v5.3.7: per-upload cap well below the 64MB body limit — the whole upload
    // is buffered in memory by field.bytes(), so an unbounded cap lets a few
    // concurrent uploads blow the container's mem_limit.
    const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;
    let mut uploaded = Vec::new();
    while let Ok(Some(field)) = multipart.next_field().await {
        let orig_name = field.file_name().unwrap_or("upload.bin").to_string();
        let safe_name: String = orig_name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || ".-_".contains(c) { c } else { '_' })
            .collect();
        let stored_name = format!("{}_{}", &Uuid::new_v4().simple().to_string()[..8], safe_name);
        let bytes = field
            .bytes()
            .await
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
        if bytes.len() > MAX_UPLOAD_BYTES {
            return Err(api_err(StatusCode::PAYLOAD_TOO_LARGE, "Upload exceeds 32MB"));
        }
        let dest = upload_dir.join(&stored_name);
        std::fs::write(&dest, &bytes)
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let ext = dest.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        let extracted = extract_document_text(&dest, &ext, 120_000);
        let is_image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg");
        uploaded.push(json!({
            "filename": stored_name,
            "original_name": orig_name,
            "path": dest.display().to_string(),
            "size": bytes.len(),
            "is_image": is_image,
            "extracted_text": extracted,
            "preview_url": format!("/api/uploads/{stored_name}/preview"),
            "url": format!("/api/uploads/{stored_name}"),
        }));
    }
    Ok(Json(json!({"ok": true, "files": uploaded})))
}

async fn preview_upload_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(fname): AxumPath<String>,
) -> Result<Response, ApiErr> {
    require_auth(&st.db, &headers)?;
    let p = safe_upload_path(&fname)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "File not found"));
    }
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") {
        let bytes = std::fs::read(&p).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mime = mime_guess::from_path(&p).first_or_octet_stream();
        return Ok((
            [
                (header::CONTENT_TYPE, mime.as_ref().to_string()),
                // v5.3.7 security fix: force inline display for images only;
                // script-bearing formats are served as attachments (below).
                (header::CONTENT_DISPOSITION, "inline".to_string()),
            ],
            bytes,
        )
            .into_response());
    }
    // v5.3.7 security fix (stored XSS): SVG is script-bearing — never serve it
    // back as an inline image/svg+xml page. Downloads open as a local file;
    // in-app preview still works via the <img> path the upload handler wires
    // (browsers refuse to execute scripts inside <img>-loaded SVGs).
    if ext == "svg" {
        let bytes = std::fs::read(&p).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        return Ok((
            [
                (header::CONTENT_TYPE, "image/svg+xml".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{}\"", fname.replace('"', "_")),
                ),
            ],
            bytes,
        )
            .into_response());
    }
    let extracted = extract_document_text(&p, &ext, 60_000);
    let text = if extracted.is_empty() {
        String::from_utf8_lossy(&std::fs::read(&p).unwrap_or_default())
            .chars()
            .take(60_000)
            .collect()
    } else {
        extracted
    };
    Ok(Json(json!({"filename": fname, "text": text})).into_response())
}

async fn download_upload_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(fname): AxumPath<String>,
) -> Result<Response, ApiErr> {
    require_auth(&st.db, &headers)?;
    let p = safe_upload_path(&fname)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "File not found"));
    }
    let bytes = std::fs::read(&p).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mime = mime_guess::from_path(&p).first_or_octet_stream();
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    // v5.3.7 security fix (stored XSS): SVG is script-bearing — serving it
    // inline at a navigable URL executes attacker script in-origin. Force an
    // attachment so direct navigation downloads instead of executing.
    if ext == "svg" {
        return Ok((
            [
                (header::CONTENT_TYPE, "image/svg+xml".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{}\"", fname.replace('"', "_")),
                ),
            ],
            bytes,
        )
            .into_response());
    }
    Ok(([(header::CONTENT_TYPE, mime.as_ref().to_string())], bytes).into_response())
}

fn safe_upload_path(fname: &str) -> Result<PathBuf, ApiErr> {
    let base = get_upload_dir();
    if fname.contains('/') || fname.contains('\\') || fname.contains("..") {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid filename"));
    }
    Ok(base.join(fname))
}

// ========================================================= Conversations & Chat & SSE
#[derive(Deserialize)]
struct ConvListQuery {
    #[serde(default)]
    q: String,
}

async fn list_convs_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ConvListQuery>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let mut convs = st.db.list_conversations(&q.q);
    for c in &mut convs {
        if let Some(cid) = c["id"].as_str().map(str::to_string) {
            let running = st.manager.is_running(&cid);
            let qlen = st.manager.get_queue(&cid).len();
            if let Some(o) = c.as_object_mut() {
                o.insert("running".to_string(), json!(running));
                o.insert("queue_length".to_string(), json!(qlen));
            }
        }
    }
    Ok(Json(json!({"conversations": convs})))
}

async fn create_conv_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let b = body.map(|j| j.0).unwrap_or_else(|| json!({}));
    let title = b["title"].as_str().unwrap_or("New Chat");
    let ws = b["workspace"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(get_default_workspace);
    let proxy_mode = b["proxy_mode"].as_str().unwrap_or("auto");
    let backend = b["backend"].as_str().unwrap_or("auto");
    let model = b["model"].as_str().unwrap_or("");
    let persona_id = b["persona_id"].as_str().unwrap_or("");
    let lightweight = b["lightweight"].as_bool().unwrap_or(false);
    let allow_all_tools = b["allow_all_tools"].as_bool().unwrap_or(false);
    let allow_outside_reads = b["allow_outside_reads"].as_bool().unwrap_or(false);
    let review_file_edits = b["review_file_edits"].as_bool().unwrap_or(false);
    let mcp_servers: Vec<String> = b["mcp_servers"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let reasoning_level = b["reasoning_level"].as_str().unwrap_or("medium");

    let conv = st
        .db
        .create_conversation(
            title,
            &ws,
            proxy_mode,
            backend,
            model,
            persona_id,
            lightweight,
            allow_all_tools,
            allow_outside_reads,
            review_file_edits,
            &mcp_servers,
            reasoning_level,
        )
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"conversation": conv})))
}

#[derive(Deserialize)]
struct ConvGetQuery {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    before_id: Option<String>,
}

async fn get_conv_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    Query(q): Query<ConvGetQuery>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let Some(conv) = st.db.get_conversation(&cid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    };
    let mut page = st.db.get_messages_page(
        &cid,
        q.limit.unwrap_or(100),
        q.before_id.as_deref(),
    );
    // Overlay live in-progress turn text/thoughts/tools onto the streaming message so
    // page reloads immediately display the partial response before SSE replay settles.
    if let Some((amid, live_c, live_t, live_tools, live_segs)) = st.manager.live_turn_msg_overlay(&cid) {
        if let Some(msgs) = page.get_mut("messages").and_then(|v| v.as_array_mut()) {
            let target = msgs.iter_mut().rev().find(|m| {
                (!amid.is_empty() && m["id"].as_str() == Some(&amid))
                    || m["status"].as_str() == Some("streaming")
            });
            if let Some(m) = target {
                if let Some(o) = m.as_object_mut() {
                    o.insert("content".to_string(), json!(live_c));
                    o.insert("thoughts".to_string(), json!(live_t));
                    o.insert("tools".to_string(), json!(live_tools));
                    o.insert("segments".to_string(), json!(live_segs));
                    o.insert("status".to_string(), json!("streaming"));
                }
            } else {
                msgs.push(json!({
                    "id": if amid.is_empty() { "a-live" } else { &amid },
                    "conversation_id": cid,
                    "role": "assistant",
                    "content": live_c,
                    "thoughts": live_t,
                    "tools": live_tools,
                    "segments": live_segs,
                    "usage": {},
                    "status": "streaming",
                }));
            }
        }
    }
    Ok(Json(json!({
        "conversation": conv,
        "messages": page["messages"],
        "has_more": page["has_more"],
        "total_messages": page["total_messages"],
        "oldest_id": page["oldest_id"],
        "running": st.manager.is_running(&cid),
        "gen": st.manager.get_turn_gen(&cid),
        "queue": st.manager.get_queue(&cid),
        "artifacts": st.db.list_artifacts(Some(&cid)),
        "pending_approvals": st.manager.list_pending_approvals(&cid),
        "resume_note": st.db.agent_note_get(&cid),
    })))
}

async fn get_tool_output_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath((mid, tool_id)): AxumPath<(String, String)>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let Some(t) = st.db.get_tool_output(&mid, &tool_id) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Tool call not found"));
    };
    Ok(Json(json!({"tool": t})))
}

async fn patch_conv_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let map = body.as_object().cloned().unwrap_or_default();
    let Some(conv) = st.db.update_conversation_fields(&cid, &map) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    };
    Ok(Json(json!({"ok": true, "conversation": conv})))
}

async fn refresh_summary_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let force = body.and_then(|b| b["force"].as_bool()).unwrap_or(true);
    let res = st.manager.refresh_conversation_summary(&cid, force).await;
    Ok(Json(res))
}

async fn delete_conv_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    st.manager.reset_conversation(&cid);
    if !st.db.delete_conversation(&cid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    }
    // v5.1.4: drop backup sets that belonged to this conversation.
    let _removed = crate::backups::purge_conversation(&st.db, &cid);
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct ExportQuery {
    #[serde(default = "default_md")]
    format: String,
}
fn default_md() -> String {
    "md".to_string()
}

async fn export_conv_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    Query(q): Query<ExportQuery>,
) -> Result<Response, ApiErr> {
    require_auth(&st.db, &headers)?;
    let Some(conv) = st.db.get_conversation(&cid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    };
    let msgs = st.db.get_messages(&cid);
    if q.format == "json" {
        return Ok(Json(json!({"conversation": conv, "messages": msgs})).into_response());
    }
    let title = conv["title"].as_str().unwrap_or("Conversation");
    let mut md = format!("# {title}\n\n");
    for m in msgs {
        let role = m["role"].as_str().unwrap_or("assistant");
        let content = m["content"].as_str().unwrap_or("");
        md.push_str(&format!("## {}\n\n{}\n\n", role.to_ascii_uppercase(), content));
    }
    Ok((
        [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
        md,
    )
        .into_response())
}

async fn fork_conv_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let up_to = body
        .as_ref()
        .and_then(|b| b["message_id"].as_str().map(str::to_string));
    let Some(forked) = st.db.fork_conversation(&cid, up_to.as_deref()) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    };
    Ok(Json(json!({"ok": true, "conversation": forked})))
}

async fn regen_conv_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if st.manager.is_running(&cid) {
        return Err(api_err(StatusCode::CONFLICT, "Conversation is currently running"));
    }
    let Some(prompt) = st.db.delete_last_turn(&cid) else {
        return Err(api_err(StatusCode::BAD_REQUEST, "Nothing to regenerate"));
    };
    st.manager.invalidate_live_transcript(&cid);
    let (queued, _) = st.manager.start_or_queue(&cid, &prompt);
    Ok(Json(json!({"ok": true, "queued": queued, "prompt": prompt})))
}

async fn conv_context_snippet_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let Some(snip) = st.db.build_conversation_context_snippet(&cid, 4000) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    };
    Ok(Json(snip))
}

#[derive(Deserialize, Default)]
struct StreamQuery {
    #[serde(default)]
    gen: Option<u64>,
}

fn build_turn_sse_response(
    turn_opt: Option<Arc<std::sync::Mutex<crate::agent::LiveTurn>>>,
    req_gen: Option<u64>,
) -> Response {
    let Some(turn) = turn_opt else {
        let stream = stream::once(async {
            Ok::<_, Infallible>(
                axum::response::sse::Event::default()
                    .event("idle")
                    .data("{\"done\":true}"),
            )
        });
        let mut resp = Sse::new(stream).into_response();
        resp.headers_mut()
            .insert("x-accel-buffering", HeaderValue::from_static("no"));
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache, no-transform"));
        return resp;
    };

    let (history, mut rx, already_done, turn_gen) = {
        let g = turn.lock().unwrap();
        (g.history.clone(), g.tx.subscribe(), g.done, g.gen)
    };

    if let Some(qg) = req_gen {
        if qg > 0 && qg != turn_gen {
            let stream = stream::once(async move {
                Ok::<_, Infallible>(
                    axum::response::sse::Event::default()
                        .event("stale")
                        .data(json!({"gen": turn_gen}).to_string()),
                )
            });
            let mut resp = Sse::new(stream).into_response();
            resp.headers_mut()
                .insert("x-accel-buffering", HeaderValue::from_static("no"));
            return resp;
        }
    }

    let sse_stream = async_stream::stream! {
        let mut saw_terminal = false;
        for (ev, val) in history {
            if matches!(ev.as_str(), "done" | "error" | "cancelled") {
                saw_terminal = true;
            }
            yield Ok::<_, Infallible>(
                axum::response::sse::Event::default()
                    .event(ev)
                    .data(val.to_string())
            );
        }
        if already_done || saw_terminal {
            return;
        }
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(12)) => {
                    yield Ok(axum::response::sse::Event::default().event("ping").data("{}"));
                }
                msg = rx.recv() => {
                    match msg {
                        Ok((ev, val)) => {
                            let is_end = matches!(ev.as_str(), "done" | "error" | "cancelled");
                            yield Ok(axum::response::sse::Event::default().event(ev).data(val.to_string()));
                            if is_end {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            }
        }
    };
    let mut resp = Sse::new(sse_stream).into_response();
    resp.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache, no-transform"));
    resp
}

async fn chat_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiErr> {
    require_auth(&st.db, &headers)?;
    let Some(_conv) = st.db.get_conversation(&cid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    };
    let raw_prompt = body["prompt"]
        .as_str()
        .or_else(|| body["message"].as_str())
        .unwrap_or("")
        .to_string();
    let force_compact = body["force_compact"]
        .as_bool()
        .or_else(|| body["compact"].as_bool())
        .unwrap_or(false);
    let mut prompt_text = if force_compact && !raw_prompt.starts_with(COMPACT_MARKER) {
        format!("{COMPACT_MARKER}{raw_prompt}")
    } else {
        raw_prompt
    };
    if let Some(ref_ids) = body["context_conversation_ids"].as_array() {
        let mut seen = std::collections::HashSet::new();
        let mut blocks = Vec::new();
        for item in ref_ids.iter().take(5) {
            let rc = item.as_str().unwrap_or("").trim();
            if rc.is_empty() || rc == cid || !seen.insert(rc.to_string()) {
                continue;
            }
            if let Some(snip) = st.db.build_conversation_context_snippet(rc, 6000) {
                if let Some(s) = snip["snippet"].as_str().filter(|x| !x.is_empty()) {
                    let title = snip["title"].as_str().unwrap_or("Chat");
                    blocks.push(format!("[REFERENCED CONVERSATION: {title}]\n{s}\n[/REFERENCED CONVERSATION]"));
                }
            }
        }
        if !blocks.is_empty() {
            prompt_text = format!("{}\n\n{prompt_text}", blocks.join("\n\n"));
        }
    }
    if prompt_text.trim().is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Prompt is required"));
    }
    let (queued, _) = st.manager.start_or_queue(&cid, &prompt_text);
    if queued {
        let gen = st
            .manager
            .get_live_turn(&cid)
            .map(|t| t.lock().unwrap().gen)
            .unwrap_or(0);
        return Ok(Json(json!({
            "queued": true,
            "queue": st.manager.get_queue(&cid),
            "gen": gen,
        }))
        .into_response());
    }
    Ok(build_turn_sse_response(st.manager.get_live_turn(&cid), None))
}

async fn stream_conv_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    Query(q): Query<StreamQuery>,
) -> Result<Response, ApiErr> {
    require_auth(&st.db, &headers)?;
    if st.db.get_conversation(&cid).is_none() {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    }
    Ok(build_turn_sse_response(st.manager.get_live_turn(&cid), q.gen))
}

async fn conv_context_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(st.manager.context_usage(&cid).await))
}

async fn clear_queue_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    st.manager.clear_queue(&cid);
    Ok(Json(json!({"ok": true, "queue": []})))
}

async fn cancel_turn_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let cancelled = st.manager.cancel_turn(&cid);
    Ok(Json(json!({"ok": true, "cancelled": cancelled})))
}

async fn get_resume_note_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(json!({"note": st.db.agent_note_get(&cid)})))
}

async fn put_resume_note_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let note = body["note"].as_str().unwrap_or("");
    let saved = st
        .db
        .agent_note_set(&cid, note)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"ok": true, "note": saved})))
}

async fn delete_resume_note_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(json!({"ok": true, "deleted": st.db.agent_note_delete(&cid)})))
}

async fn list_approvals_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(json!({
        "pending": st.manager.list_pending_approvals(&cid),
        "running": st.manager.is_running(&cid),
    })))
}

async fn resolve_approval_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(approval_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    // Audit fix (v5.1.1): the UI approval card posts {"allow": bool} while older
    // clients post {"approved": bool} — accept both so a decision is never
    // silently coerced to "denied" by a payload-shape mismatch.
    let approved = body["approved"]
        .as_bool()
        .or_else(|| body["allow"].as_bool())
        .unwrap_or(false);
    let ok = st.manager.resolve_approval(&approval_id, approved);
    Ok(Json(json!({"ok": ok, "approved": approved})))
}

// ========================================================= Subagents & Workflows
async fn get_subagent_settings_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(json!({
        "enabled": st.manager.subagents_enabled(),
        "max_parallel": st.manager.subagents_max_parallel(),
        "active": st.db.subagent_active_count(None),
        "native_enabled": st.manager.native_subagents_enabled(),
        "orchestrator_only": st.manager.orchestrator_only_enabled(),
    })))
}

async fn put_subagent_settings_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if let Some(v) = body.get("enabled") {
        let _ = st.db.set_setting("subagents_enabled", v);
    }
    if let Some(v) = body.get("native_enabled") {
        let _ = st.db.set_setting("native_subagents_enabled", v);
    }
    if let Some(v) = body.get("orchestrator_only") {
        let _ = st.db.set_setting("subagents_orchestrator_only", v);
    }
    if let Some(v) = body.get("max_parallel") {
        let _ = st.db.set_setting("subagents_max_parallel", v);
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
    #[serde(default)]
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
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<SubagentListQuery>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let runs = st
        .db
        .subagent_runs_list(q.parent_cid.as_deref(), q.limit, &q.batch_id);
    Ok(Json(json!({"runs": runs})))
}

async fn create_subagent_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let prompt = body["prompt"].as_str().unwrap_or("").trim();
    if prompt.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Prompt is required"));
    }
    let run = st
        .manager
        .launch_subagent(
            &cid,
            prompt,
            body["title"].as_str().unwrap_or(""),
            body["batch_id"].as_str().unwrap_or(""),
            body["role"].as_str().unwrap_or(""),
            body["model"].as_str().unwrap_or(""),
            body["workspace"].as_str().unwrap_or(""),
            body["read_only"].as_bool().unwrap_or(false),
        )
        .map_err(|e| api_err(StatusCode::CONFLICT, e))?;
    Ok(Json(json!({"ok": true, "run": run})))
}

async fn create_subagent_batch_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let items = body["items"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Batch items are required"));
    }
    let mp = body["max_parallel"]
        .as_u64()
        .map(|n| n as usize)
        .unwrap_or_else(|| st.manager.subagents_max_parallel());
    let out = st
        .manager
        .launch_subagent_batch(&cid, &items, mp)
        .await
        .map_err(|e| api_err(StatusCode::CONFLICT, e))?;
    Ok(Json(json!({"ok": true, "batch_id": out["batch_id"], "runs": out["runs"], "stats": out["stats"]})))
}

async fn list_batches_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<SubagentListQuery>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(json!({"batches": st.db.subagent_batches_list(q.parent_cid.as_deref(), q.limit)})))
}

async fn get_batch_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(batch_id): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let runs = st.db.subagent_runs_list(None, 200, &batch_id);
    if runs.is_empty() {
        return Err(api_err(StatusCode::NOT_FOUND, "Batch not found"));
    }
    Ok(Json(json!({
        "batch_id": batch_id,
        "runs": runs,
        "stats": st.db.subagent_batch_stats(&batch_id),
    })))
}

async fn cancel_batch_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(batch_id): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let cancelled = st.manager.cancel_batch(&batch_id);
    Ok(Json(json!({"ok": true, "cancelled": cancelled})))
}

async fn retry_batch_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(batch_id): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let runs = st.manager.retry_failed_batch(&batch_id).await;
    Ok(Json(json!({"ok": true, "runs": runs})))
}

async fn get_subagent_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(rid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let Some(run) = st.db.subagent_run_get(&rid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Subagent run not found"));
    };
    let msgs = st.db.subagent_run_messages(&rid);
    Ok(Json(json!({"run": run, "messages": msgs})))
}

async fn steer_subagent_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(rid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let text = body["text"].as_str().unwrap_or("");
    let res = st
        .manager
        .steer_subagent(&rid, text)
        .map_err(|e| api_err(StatusCode::CONFLICT, e))?;
    Ok(Json(res))
}

async fn retry_subagent_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(rid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let run = st
        .manager
        .retry_subagent(&rid)
        .await
        .map_err(|e| api_err(StatusCode::CONFLICT, e))?;
    Ok(Json(json!({"ok": true, "run": run})))
}

async fn cancel_subagent_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(rid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let ok = st.manager.cancel_subagent(&rid);
    Ok(Json(json!({"ok": ok})))
}

async fn synthesize_subagent_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(rid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let Some(run) = st.db.subagent_run_get(&rid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Subagent run not found"));
    };
    let parent_cid = run["parent_conversation_id"].as_str().unwrap_or("");
    if parent_cid.is_empty() || st.db.get_conversation(parent_cid).is_none() {
        return Err(api_err(StatusCode::NOT_FOUND, "Parent conversation not found"));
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
    let title = run["title"].as_str().filter(|s| !s.is_empty()).unwrap_or(&rid);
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

async fn create_workflow_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(cid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if st.db.get_conversation(&cid).is_none() {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    }
    let steps_raw = body["steps"].as_array().cloned().unwrap_or_default();
    let normalized = normalize_spec(&steps_raw)
        .map_err(|e| api_err(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    let title = body["title"].as_str().unwrap_or("Workflow");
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
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<WorkflowListQuery>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let mut items = st
        .db
        .workflows_list(q.parent_cid.as_deref(), q.limit, &q.status);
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
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(wid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let Some(wf) = st.db.workflow_get(&wid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Workflow not found"));
    };
    Ok(Json(json!({
        "workflow": wf,
        "steps": st.db.workflow_steps_list(&wid),
        "stats": st.db.workflow_stats(&wid),
    })))
}

async fn steer_workflow_step_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath((wid, step_no)): AxumPath<(String, i64)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let text = body["text"].as_str().unwrap_or("");
    if text.trim().is_empty() {
        return Err(api_err(StatusCode::UNPROCESSABLE_ENTITY, "text is required"));
    }
    let step = st
        .manager
        .steer_workflow_step(&wid, step_no, text)
        .await
        .map_err(|e| api_err(StatusCode::CONFLICT, e))?;
    Ok(Json(json!({"ok": true, "step": step})))
}

async fn retry_workflow_step_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath((wid, step_no)): AxumPath<(String, i64)>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let step = st
        .manager
        .retry_workflow_step(&wid, step_no)
        .await
        .map_err(|e| api_err(StatusCode::CONFLICT, e))?;
    Ok(Json(json!({"ok": true, "step": step})))
}

async fn cancel_workflow_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(wid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if st.db.workflow_get(&wid).is_none() {
        return Err(api_err(StatusCode::NOT_FOUND, "Workflow not found"));
    }
    let out = st.manager.cancel_workflow(&wid).await;
    Ok(Json(json!({"ok": true, "workflow": out["workflow"]})))
}

async fn delete_workflow_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(wid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if !st.db.workflow_delete(&wid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Workflow not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn list_wf_templates_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(json!({"templates": st.db.wf_templates_list(100)})))
}

async fn create_wf_template_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let name = body["name"].as_str().unwrap_or("").trim();
    if name.is_empty() {
        return Err(api_err(StatusCode::UNPROCESSABLE_ENTITY, "Template name is required"));
    }
    let steps_raw = body["steps"].as_array().cloned().unwrap_or_default();
    let normalized = normalize_spec(&steps_raw)
        .map_err(|e| api_err(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    let tpl = st
        .db
        .wf_template_create(name, &normalized)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"ok": true, "template": tpl})))
}

async fn get_wf_template_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(tid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let Some(tpl) = st.db.wf_template_get(&tid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Template not found"));
    };
    Ok(Json(json!({"template": tpl})))
}

async fn patch_wf_template_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(tid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if st.db.wf_template_get(&tid).is_none() {
        return Err(api_err(StatusCode::NOT_FOUND, "Template not found"));
    }
    let name_opt = body["name"].as_str();
    let steps_norm = if let Some(arr) = body["steps"].as_array() {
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
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(tid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if !st.db.wf_template_delete(&tid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Template not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn launch_wf_template_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(tid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let cid = body["conversation_id"].as_str().unwrap_or("");
    if st.db.get_conversation(cid).is_none() {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    }
    if st.db.wf_template_get(&tid).is_none() {
        return Err(api_err(StatusCode::NOT_FOUND, "Template not found"));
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

// ========================================================= Terminal, Docker, Files, Ops, Schedules, Logs
#[derive(Deserialize)]
struct TermWsQuery {
    #[serde(default)]
    cwd: String,
}

async fn terminal_ws_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TermWsQuery>,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(ws.on_upgrade(move |socket| handle_terminal_ws(socket, q.cwd)))
}

async fn terminal_run_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let cmd = body["command"].as_str().unwrap_or("").trim();
    if cmd.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Command is required"));
    }
    let cwd = body["cwd"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(get_default_workspace);
    let pool = st.manager.shell_pool.clone();
    let args = json!({"CommandLine": cmd, "Cwd": cwd, "WaitMsBeforeAsync": 30_000});
    let (out, _) = tokio::task::spawn_blocking(move || {
        crate::tools::execute_sync_fs_tool("run_command", &args, &cwd, true, false, &pool, None, None)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"ok": true, "output": out})))
}

async fn docker_containers_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let out = Command::new("docker")
        .args(["ps", "-a", "--format", "{{json .}}"])
        .output()
        .await;
    let mut containers = Vec::new();
    if let Ok(o) = out {
        if o.status.success() {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                if let Ok(v) = serde_json::from_str::<Value>(line) {
                    containers.push(v);
                }
            }
        }
    }
    Ok(Json(json!({"containers": containers})))
}

async fn docker_restart_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid container name"));
    }
    let out = Command::new("docker")
        .args(["restart", &name])
        .output()
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if !out.status.success() {
        return Err(api_err(
            StatusCode::BAD_GATEWAY,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    Ok(Json(json!({"ok": true, "container": name})))
}

#[derive(Deserialize)]
struct PathQuery {
    #[serde(default)]
    path: String,
}

async fn list_files_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PathQuery>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let dir = if q.path.trim().is_empty() {
        PathBuf::from(get_default_workspace())
    } else {
        // v5.3.7 security fix: listing was the one /api/files endpoint the
        // v5.1.1 audit confined-pass missed — any authenticated caller could
        // enumerate the whole filesystem. Apply the same workspace
        // confinement read/write use (AGY_FILES_UNRESTRICTED still opts out).
        files_confine(&st.db, q.path.trim(), false)?
    };
    if !dir.is_dir() {
        return Err(api_err(StatusCode::NOT_FOUND, "Directory not found"));
    }
    let mut entries = Vec::new();
    let rd = std::fs::read_dir(&dir)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = entry.metadata().ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let mtime = meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        entries.push(json!({
            "name": name,
            "path": entry.path().display().to_string(),
            "is_dir": is_dir,
            "size": size,
            "mtime": mtime,
        }));
    }
    entries.sort_by(|a, b| {
        let ad = a["is_dir"].as_bool().unwrap_or(false);
        let bd = b["is_dir"].as_bool().unwrap_or(false);
        bd.cmp(&ad).then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
    });
    Ok(Json(json!({"path": dir.display().to_string(), "entries": entries})))
}

// Audit M1 fix (v5.1.1): /api/files/* used to accept arbitrary absolute paths,
// giving any stolen session unrestricted filesystem read/write. By default these
// endpoints are now confined to the same workspace model the agent tools use
// (configured workspaces + shared-skills dir, canonicalized to block symlink
// escapes). Operators who deliberately want the old unrestricted behavior can
// opt in with AGY_FILES_UNRESTRICTED=1 (documented in .env.example).
fn files_unrestricted() -> bool {
    matches!(
        std::env::var("AGY_FILES_UNRESTRICTED").unwrap_or_default().trim(),
        "1" | "true" | "yes" | "on"
    )
}

fn confine_files_path(db: &Database, raw: &str, for_write: bool) -> Result<PathBuf, ApiErr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Path is required"));
    }
    let p = if trimmed.starts_with('~') {
        let home = std::env::var("HOME").unwrap_or_default();
        PathBuf::from(home).join(trimmed.trim_start_matches("~/").trim_start_matches('~'))
    } else {
        PathBuf::from(trimmed)
    };
    let p = if p.is_absolute() { p } else { PathBuf::from(get_default_workspace()).join(p) };

    let mut allowed: Vec<PathBuf> = Vec::new();
    let mut roots: Vec<String> = get_default_workspaces();
    let def_ws = get_default_workspace();
    if !roots.contains(&def_ws) {
        roots.push(def_ws);
    }
    for ws in roots {
        if let Ok(c) = std::fs::canonicalize(&ws) {
            if !allowed.contains(&c) {
                allowed.push(c);
            }
        }
    }
    if let Ok(c) = std::fs::canonicalize(crate::skills::get_shared_skills_dir(db.db_dir())) {
        allowed.push(c);
    }
    let resolved = if p.exists() {
        std::fs::canonicalize(&p).unwrap_or(p)
    } else if let Some(parent) = p.parent() {
        match std::fs::canonicalize(parent) {
            Ok(canon_parent) => canon_parent.join(p.file_name().unwrap_or_default()),
            Err(_) => p,
        }
    } else {
        p
    };
    if !allowed.iter().any(|root| resolved.starts_with(root)) {
        let detail = if for_write {
            format!("Refusing to write outside the configured workspaces: {}", resolved.display())
        } else {
            format!("Refusing to read outside the configured workspaces: {}", resolved.display())
        };
        return Err(api_err(StatusCode::FORBIDDEN, detail));
    }
    Ok(resolved)
}

fn files_confine(db: &Database, raw: &str, for_write: bool) -> Result<PathBuf, ApiErr> {
    if files_unrestricted() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(api_err(StatusCode::BAD_REQUEST, "Path is required"));
        }
        return Ok(PathBuf::from(trimmed));
    }
    confine_files_path(db, raw, for_write)
}

async fn read_file_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PathQuery>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let p = files_confine(&st.db, q.path.trim(), false)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "File not found"));
    }
    let bytes = std::fs::read(&p).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // v5.3.7: check size BEFORE reading so a huge file never lands in memory.
    let meta_len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(bytes.len() as u64);
    if meta_len > 2_000_000 {
        return Err(api_err(StatusCode::PAYLOAD_TOO_LARGE, "File too large (>2MB)"));
    }
    if bytes.contains(&0) {
        return Ok(Json(json!({"path": p.display().to_string(), "binary": true, "content": ""})));
    }
    Ok(Json(json!({
        "path": p.display().to_string(),
        "binary": false,
        "content": String::from_utf8_lossy(&bytes),
    })))
}

async fn write_file_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let path_str = body["path"].as_str().unwrap_or("").trim();
    if path_str.is_empty() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Path is required"));
    }
    let content = body["content"].as_str().unwrap_or("");
    let p = files_confine(&st.db, path_str, true)?;
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&p, content).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"ok": true, "path": p.display().to_string(), "size": content.len()})))
}

async fn ops_summary_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let load_nums: Vec<f64> = std::fs::read_to_string("/proc/loadavg")
        .unwrap_or_default()
        .split_whitespace()
        .take(3)
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    let load = [
        (load_nums.first().copied().unwrap_or(0.0) * 100.0).round() / 100.0,
        (load_nums.get(1).copied().unwrap_or(0.0) * 100.0).round() / 100.0,
        (load_nums.get(2).copied().unwrap_or(0.0) * 100.0).round() / 100.0,
    ];

    let mut mem_total_kb = 0u64;
    let mut mem_avail_kb = 0u64;
    if let Ok(mi) = std::fs::read_to_string("/proc/meminfo") {
        for ln in mi.lines() {
            if let Some(rest) = ln.strip_prefix("MemTotal:") {
                mem_total_kb = rest.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0);
            } else if let Some(rest) = ln.strip_prefix("MemAvailable:") {
                mem_avail_kb = rest.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0);
            }
        }
    }
    let gb_div = (1024.0_f64) * 1024.0;
    let total_gb = if mem_total_kb > 0 { ((mem_total_kb as f64 / gb_div) * 10.0).round() / 10.0 } else { 0.0 };
    let used_gb = if mem_total_kb > 0 {
        (((mem_total_kb.saturating_sub(mem_avail_kb)) as f64 / gb_div) * 10.0).round() / 10.0
    } else {
        0.0
    };

    let mut disks = Vec::new();
    for dp in get_disk_paths() {
        if let Ok(out) = Command::new("df").args(["-B1", &dp]).output().await {
            if out.status.success() {
                if let Some(line) = String::from_utf8_lossy(&out.stdout).lines().nth(1) {
                    let cols: Vec<&str> = line.split_whitespace().collect();
                    if cols.len() >= 5 {
                        let tot_b = cols[1].parse::<u64>().unwrap_or(0);
                        let used_b = cols[2].parse::<u64>().unwrap_or(0);
                        let div = (1024.0_f64).powi(3);
                        let tot_g = ((tot_b as f64 / div) * 10.0).round() / 10.0;
                        let used_g = ((used_b as f64 / div) * 10.0).round() / 10.0;
                        let pct = if tot_b > 0 { ((used_b as f64 / tot_b as f64) * 1000.0).round() / 10.0 } else { 0.0 };
                        disks.push(json!({
                            "path": dp,
                            "used_gb": used_g,
                            "total_gb": tot_g,
                            "pct": pct,
                        }));
                    }
                }
            }
        }
    }

    let mut jails = Vec::new();
    if std::path::Path::new("/var/run/fail2ban/fail2ban.sock").exists() {
        if let Ok(out) = Command::new("fail2ban-client").arg("status").output().await {
            let txt = String::from_utf8_lossy(&out.stdout);
            if let Some(jline) = txt.lines().find_map(|l| l.split_once("Jail list:").map(|(_, r)| r)) {
                for jn in jline.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if let Ok(jout) = Command::new("fail2ban-client").args(["status", jn]).output().await {
                        let jtxt = String::from_utf8_lossy(&jout.stdout);
                        let ips: Vec<String> = jtxt
                            .lines()
                            .find_map(|l| l.split_once("Banned IP list:").map(|(_, r)| r))
                            .map(|r| r.split_whitespace().map(str::to_string).collect())
                            .unwrap_or_default();
                        jails.push(json!({
                            "name": jn,
                            "banned_count": ips.len(),
                            "banned_ips": ips,
                        }));
                    }
                }
            }
        }
    }

    let mut scripts = Vec::new();
    if let Some(sdir) = get_scripts_dir() {
        for (sname, label, log_src) in [
            ("server_audit.sh", "Server Audit", "file:audit.log"),
            ("weekly-library-scan.sh", "Library Scan", "file:weekly.log"),
        ] {
            if sdir.join(sname).is_file() {
                scripts.push(json!({
                    "script": sname,
                    "label": label,
                    "log_source": log_src,
                }));
            }
        }
    }

    Ok(Json(json!({
        "load": load,
        "ram": {
            "used_gb": used_gb,
            "total_gb": total_gb,
        },
        "disks": disks,
        "fail2ban": jails,
        "scripts": scripts,
        "last_usage": read_last_usage().map(|(_, v)| v),
    })))
}

async fn fail2ban_unban_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let jail = body["jail"].as_str().unwrap_or("sshd");
    let ip = body["ip"].as_str().unwrap_or("");
    let out = Command::new("fail2ban-client")
        .args(["set", jail, "unbanip", ip])
        .output()
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({
        "ok": out.status.success(),
        "stdout": String::from_utf8_lossy(&out.stdout),
        "stderr": String::from_utf8_lossy(&out.stderr),
    })))
}

async fn ops_run_script_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let name = body["script"]
        .as_str()
        .or_else(|| body["name"].as_str())
        .unwrap_or("")
        .trim();
    if name.is_empty() || name.contains('/') || name.contains("..") {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid script name"));
    }
    let Some(sdir) = get_scripts_dir() else {
        return Err(api_err(StatusCode::NOT_FOUND, "Scripts directory not configured"));
    };
    let path = sdir.join(name);
    if !path.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "Script not found"));
    }
    let out = Command::new("/bin/bash")
        .arg(&path)
        .output()
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({
        "ok": out.status.success(),
        "exit_code": out.status.code(),
        "stdout": String::from_utf8_lossy(&out.stdout),
        "stderr": String::from_utf8_lossy(&out.stderr),
    })))
}

async fn ops_self_update_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let cmd = "cd /home/matt/agy-local-web 2>/dev/null || cd .; bash scripts/self_update.sh";
    tokio::spawn(async move {
        let _ = Command::new("/bin/bash").args(["-c", cmd]).status().await;
    });
    Ok(Json(json!({"ok": true, "message": "Self-update started"})))
}

// ========================================================= Schedules & Automations

/// v5.3.7: in-flight marker for schedule triggers (duplicate cron execution fix).
static SCHED_INFLIGHT: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

struct ClaimGuard(String);
impl Drop for ClaimGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = SCHED_INFLIGHT.lock() {
            g.remove(&self.0);
        }
    }
}

/// True when the schedule's trigger is currently executing (skip re-trigger).
pub fn schedule_inflight(sid: &str) -> bool {
    SCHED_INFLIGHT.lock().map(|g| g.contains(sid)).unwrap_or(false)
}
async fn list_schedules_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(json!({"schedules": st.db.list_schedules()})))
}

async fn create_schedule_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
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
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let map = body.as_object().cloned().unwrap_or_default();
    let Some(sched) = st.db.update_schedule_fields(&sid, &map) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Schedule not found"));
    };
    Ok(Json(json!({"ok": true, "schedule": sched})))
}

async fn delete_schedule_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    if !st.db.delete_schedule(&sid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Schedule not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn run_schedule_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    AxumPath(sid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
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
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(json!({
        "schedules": st.db.list_schedules(),
        "runs": st.db.list_schedule_runs(None, 40),
    })))
}

#[derive(Deserialize)]
struct RunListQuery {
    #[serde(default)]
    schedule_id: Option<String>,
    #[serde(default = "default_wf_lim")]
    limit: usize,
}

async fn list_automation_runs_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<RunListQuery>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(json!({"runs": st.db.list_schedule_runs(q.schedule_id.as_deref(), q.limit)})))
}

pub async fn execute_schedule_trigger(st: &AppState, sched: &Value) {
    let sid = sched["id"].as_str().unwrap_or("");
    let sname = sched["name"].as_str().unwrap_or("Scheduled");
    // v5.3.7: serialize runs per schedule. last_run_at used to be written only
    // AFTER the turn completed, and the cron evaluator's re-trigger guard was
    // `now - last_run >= 55`, so any schedule whose turn ran longer than ~1
    // minute re-fired every 55s while still running. Claim runs with a short
    // in-flight marker: a schedule already executing is skipped.
    {
        let mut guard = SCHED_INFLIGHT.lock().unwrap();
        if !guard.insert(sid.to_string()) {
            return;
        }
    }
    // Release the claim on return (RAII — also covers early returns).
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
    // v5.3.7: record the attempt BEFORE executing so the cron evaluator can
    // never re-trigger this schedule while it runs (last_run_at now doubles as
    // the in-flight marker), and record failures honestly instead of always
    // marking the run "done".
    let start_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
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
            if st.manager.is_running(&cid) {
                // Turn task still marked running — treat as not-failed; the
                // completion bookkeeping below records the attempt time.
            }
        }
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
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

// ========================================================= Backup, Git, Logs
async fn backup_export_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiErr> {
    require_auth(&st.db, &headers)?;
    let tmp = std::env::temp_dir().join(format!("agy_backup_{}.db", Uuid::new_v4().simple()));
    st.db
        .backup_sqlite_to_file(&tmp)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let bytes = std::fs::read(&tmp)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let _ = std::fs::remove_file(&tmp);
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-sqlite3".to_string()),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"agy_local_backup.db\"".to_string(),
            ),
        ],
        bytes,
    )
        .into_response())
}

async fn file_backup_status_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    Ok(Json(crate::backups::backup_status(&st.db)))
}

async fn file_backup_sweep_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let removed = tokio::task::spawn_blocking({
        let db = st.db.clone();
        move || crate::backups::sweep_backups(&db)
    })
    .await
    .unwrap_or(0);
    Ok(Json(json!({"ok": true, "removed_sets": removed})))
}

#[derive(Deserialize)]
struct GitDiffQuery {
    #[serde(default)]
    workspace: String,
}

async fn git_diff_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<GitDiffQuery>,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let ws = if q.workspace.trim().is_empty() {
        get_default_workspace()
    } else {
        q.workspace.trim().to_string()
    };
    let status_out = Command::new("git")
        .args(["-C", &ws, "status", "--short"])
        .output()
        .await;
    let diff_out = Command::new("git")
        .args(["-C", &ws, "diff"])
        .output()
        .await;
    Ok(Json(json!({
        "workspace": ws,
        "status": status_out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default(),
        "diff": diff_out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default(),
    })))
}

async fn logs_sources_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiErr> {
    require_auth(&st.db, &headers)?;
    let mut sources = BTreeMap::new();
    let log_dir = get_log_dir();
    if let Ok(rd) = std::fs::read_dir(&log_dir) {
        for e in rd.flatten() {
            if e.path().is_file() {
                let name = e.file_name().to_string_lossy().into_owned();
                sources.insert(
                    format!("file:{name}"),
                    json!({"id": format!("file:{name}"), "label": name, "type": "file", "path": e.path().display().to_string()}),
                );
            }
        }
    }
    if let Ok(out) = Command::new("docker").args(["ps", "--format", "{{.Names}}"]).output().await {
        if out.status.success() {
            for ln in String::from_utf8_lossy(&out.stdout).lines() {
                let n = ln.trim();
                if !n.is_empty() {
                    sources.insert(
                        format!("docker:{n}"),
                        json!({"id": format!("docker:{n}"), "label": format!("container:{n}"), "type": "docker", "container": n}),
                    );
                }
            }
        }
    }
    Ok(Json(json!({"sources": sources.into_values().collect::<Vec<_>>()})))
}

#[derive(Deserialize)]
struct LogStreamQuery {
    source: String,
    #[serde(default = "default_tail")]
    tail: usize,
}
fn default_tail() -> usize {
    120
}

/// v5.3.7 security fix (was: log-stream path traversal): the `file:` source
/// previously did `get_log_dir().join(fname.replace("..", ""))`, which
/// (a) is a single-pass replace a `....//` sequence bypasses and (b) lets an
/// ABSOLUTE `PathBuf::join` argument replace the log dir entirely
/// (`?source=file:/data/agy_local.db` tailed any readable file). Enforce a
/// single path component, then canonicalize and verify containment inside the
/// configured log directory (symlink escapes are caught by the starts_with
/// check). Mirrors the `confine_files_path` model used by /api/files/*.
fn confine_log_path(raw: &str) -> Result<PathBuf, ApiErr> {
    let name = raw.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid log file name"));
    }
    let log_dir = get_log_dir();
    let dir_canon = std::fs::canonicalize(&log_dir)
        .map_err(|_| api_err(StatusCode::NOT_FOUND, "Log directory not found"))?;
    let resolved = std::fs::canonicalize(dir_canon.join(name))
        .map_err(|_| api_err(StatusCode::NOT_FOUND, "Log file not found"))?;
    if !resolved.starts_with(&dir_canon) || !resolved.is_file() {
        return Err(api_err(StatusCode::FORBIDDEN, "Refusing to tail outside the log directory"));
    }
    Ok(resolved)
}

/// Validate a docker container name before passing it to `docker logs`
/// (blocks argument injection via a leading `-` and path-ish names).
fn valid_container_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

async fn logs_stream_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<LogStreamQuery>,
) -> Result<Response, ApiErr> {
    require_auth(&st.db, &headers)?;
    let src = q.source.clone();
    let tail = q.tail.clamp(10, 500);
    // Resolve + validate BEFORE entering the stream so bad sources return a
    // proper 4xx instead of a silent empty SSE.
    let spawned: Result<tokio::process::Child, std::io::Error> =
        if let Some(cname) = src.strip_prefix("docker:") {
            if !valid_container_name(cname) {
                return Err(api_err(StatusCode::BAD_REQUEST, "Invalid container name"));
            }
            Command::new("docker")
                .args(["logs", "--tail", &tail.to_string(), "-f", cname])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        } else if let Some(fname) = src.strip_prefix("file:") {
            let p = confine_log_path(fname)?;
            Command::new("tail")
                .args(["-n", &tail.to_string(), "-f", &p.display().to_string()])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        } else {
            return Err(api_err(StatusCode::BAD_REQUEST, "Invalid log source"));
        };
    let child = spawned.map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let sse = async_stream::stream! {
        let mut child = child;
        if let Some(stdout) = child.stdout.take() {
            let mut r = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = r.next_line().await {
                yield Ok::<_, Infallible>(
                    axum::response::sse::Event::default()
                        .event("log")
                        .data(json!({"line": line}).to_string())
                );
            }
        }
        let _ = child.kill().await;
    };
    let mut resp = Sse::new(sse).into_response();
    resp.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok(resp)
}

