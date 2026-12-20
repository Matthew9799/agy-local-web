//! Conversation CRUD, chat turn SSE streaming, queue control, resume notes, and approvals routes.

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::stream;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::agent::{LiveTurn, COMPACT_MARKER};
use crate::backups;
use crate::config::get_default_workspace;
use crate::util::lock_unpoison;
use crate::AppState;

use super::common::{api_err, auth_is_root, ensure_conv_access, sse_response, ApiErr, AuthSession};

fn validate_conv_workspace(raw: &str, is_root: bool) -> Result<String, ApiErr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(get_default_workspace());
    }
    if is_root {
        return Ok(trimmed.to_string());
    }
    let Ok(cand) = crate::tools::canonicalize_partial_strict(std::path::Path::new(trimmed)) else {
        return Err(api_err(
            StatusCode::FORBIDDEN,
            "Refusing unresolvable workspace path",
        ));
    };
    let allowed = crate::config::get_default_workspaces();
    let ok = allowed.iter().any(|root| {
        crate::tools::canonicalize_partial_strict(std::path::Path::new(root))
            .is_ok_and(|root_c| cand.starts_with(&root_c))
    });
    if !ok {
        return Err(api_err(
            StatusCode::FORBIDDEN,
            "Workspace must be inside configured workspace roots",
        ));
    }
    Ok(cand.display().to_string())
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/conversations",
            get(list_convs_handler).post(create_conv_handler),
        )
        .route(
            "/api/conversations/:cid",
            get(get_conv_handler)
                .patch(patch_conv_handler)
                .delete(delete_conv_handler),
        )
        .route(
            "/api/messages/:mid/tool/:tool_id",
            get(get_tool_output_handler),
        )
        .route(
            "/api/conversations/:cid/summary",
            post(refresh_summary_handler),
        )
        .route("/api/conversations/:cid/export", get(export_conv_handler))
        .route("/api/conversations/:cid/fork", post(fork_conv_handler))
        .route(
            "/api/conversations/:cid/regenerate",
            post(regen_conv_handler),
        )
        .route(
            "/api/conversations/:cid/context-snippet",
            get(conv_context_snippet_handler),
        )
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
        .route(
            "/api/conversations/:cid/approvals",
            get(list_approvals_handler),
        )
        .route(
            "/api/approvals/:approval_id",
            post(resolve_approval_handler),
        )
        .route(
            "/api/conversations/:cid/questions",
            get(list_questions_handler),
        )
        .route(
            "/api/questions/:question_id",
            post(resolve_question_handler),
        )
}

#[derive(Deserialize)]
struct ConvListQuery {
    #[serde(default)]
    q: String,
}

async fn list_convs_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    Query(q): Query<ConvListQuery>,
) -> Result<Json<Value>, ApiErr> {
    let (user, is_root) = auth_is_root(&st.db, &sess);
    let mut convs = st.db.list_conversations_for_user(&q.q, &user, is_root);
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
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiErr> {
    let (owner, is_root) = auth_is_root(&st.db, &sess);
    let b = body.map(|j| j.0).unwrap_or_else(|| json!({}));
    let title = b["title"].as_str().unwrap_or("New Chat");
    let raw_ws = b["workspace"].as_str().unwrap_or("");
    let ws = validate_conv_workspace(raw_ws, is_root)?;
    let proxy_mode = b["proxy_mode"].as_str().unwrap_or("auto");
    let backend = b["backend"].as_str().unwrap_or("auto");
    let model = b["model"].as_str().unwrap_or("");
    let persona_id = b["persona_id"].as_str().unwrap_or("");
    let lightweight = b["lightweight"].as_bool().unwrap_or(false);
    let req_allow_all = b["allow_all_tools"].as_bool().unwrap_or(false);
    let req_allow_outside = b["allow_outside_reads"].as_bool().unwrap_or(false);
    let req_mcp: Vec<String> = b["mcp_servers"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if !is_root && (req_allow_all || req_allow_outside || !req_mcp.is_empty()) {
        return Err(api_err(
            StatusCode::FORBIDDEN,
            "Root privileges required for elevated tool or MCP settings",
        ));
    }
    let allow_all_tools = req_allow_all;
    let allow_outside_reads = req_allow_outside;
    let review_file_edits = b["review_file_edits"].as_bool().unwrap_or(false);
    let mcp_servers = req_mcp;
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
    let cid_owned = conv["id"].as_str().unwrap_or("").to_string();
    if !cid_owned.is_empty() && !owner.is_empty() {
        if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            st.db.set_conversation_owner(&cid_owned, &owner)
        })) {
            tracing::warn!(cid = %cid_owned, "panic setting conversation owner: {e:?}");
        }
    }
    let conv = if !cid_owned.is_empty() {
        st.db.get_conversation(&cid_owned).unwrap_or(conv)
    } else {
        conv
    };
    Ok(Json(json!({"conversation": conv})))
}

#[derive(Deserialize)]
struct ConvGetQuery {
    #[serde(default)]
    limit: Option<usize>,
    // The UI ("Load earlier messages") sends `before`; accept both spellings.
    // Serde silently ignores unknown fields, so without the alias the older-page
    // request fell through to the latest page and the button looped forever.
    #[serde(default, alias = "before")]
    before_id: Option<String>,
}

async fn get_conv_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Query(q): Query<ConvGetQuery>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    let Some(conv) = st.db.get_conversation(&cid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    };
    let mut page = st.db.get_messages_page(
        &cid,
        q.limit.unwrap_or(100).clamp(1, 500),
        q.before_id.as_deref(),
    );
    let is_latest_page = q.before_id.as_deref().unwrap_or("").is_empty();
    if is_latest_page {
        if let Some((amid, live_c, live_t, live_tools, live_segs)) =
            st.manager.live_turn_msg_overlay(&cid)
        {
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
        "pending_questions": st.manager.list_pending_questions(&cid),
        "resume_note": st.db.agent_note_get(&cid),
    })))
}

async fn get_tool_output_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath((mid, tool_id)): AxumPath<(String, String)>,
) -> Result<Json<Value>, ApiErr> {
    let Some(cid) = st.db.get_message_conversation_id(&mid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Tool call not found"));
    };
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    let Some(t) = st.db.get_tool_output(&mid, &tool_id) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Tool call not found"));
    };
    Ok(Json(json!({"tool": t})))
}

const MUTABLE_CONV_KEYS: &[&str] = &[
    "title",
    "pinned",
    "workspace",
    "proxy_mode",
    "backend",
    "model",
    "persona_id",
    "lightweight",
    "allow_all_tools",
    "allow_outside_reads",
    "review_file_edits",
    "mcp_servers",
    "reasoning_level",
];

async fn patch_conv_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let (_, is_root) = ensure_conv_access(&st.db, &sess, &cid)?;
    let Some(raw) = body.as_object() else {
        return Err(api_err(StatusCode::BAD_REQUEST, "JSON object expected"));
    };
    let mut map = serde_json::Map::new();
    for (k, v) in raw {
        if !MUTABLE_CONV_KEYS.contains(&k.as_str()) {
            continue;
        }
        if k == "workspace" {
            let Some(ws_raw) = v.as_str() else {
                return Err(api_err(
                    StatusCode::BAD_REQUEST,
                    "workspace must be a string",
                ));
            };
            let validated = validate_conv_workspace(ws_raw, is_root)?;
            map.insert(k.clone(), json!(validated));
            continue;
        }
        if !is_root && matches!(k.as_str(), "allow_all_tools" | "allow_outside_reads") {
            if v.as_bool() == Some(true) {
                return Err(api_err(
                    StatusCode::FORBIDDEN,
                    "Root privileges required for elevated tool settings",
                ));
            }
            map.insert(k.clone(), json!(false));
            continue;
        }
        if k == "mcp_servers" {
            let Some(arr) = v.as_array() else {
                return Err(api_err(
                    StatusCode::BAD_REQUEST,
                    "mcp_servers must be an array of strings",
                ));
            };
            if !arr.iter().all(|item| item.is_string()) {
                return Err(api_err(
                    StatusCode::BAD_REQUEST,
                    "mcp_servers must contain only strings",
                ));
            }
            if !is_root && !arr.is_empty() {
                return Err(api_err(
                    StatusCode::FORBIDDEN,
                    "Root privileges required to attach MCP servers",
                ));
            }
        }
        map.insert(k.clone(), v.clone());
    }
    let Some(conv) = st.db.update_conversation_fields(&cid, &map) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    };
    Ok(Json(json!({"ok": true, "conversation": conv})))
}

async fn refresh_summary_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    let force = body.and_then(|b| b["force"].as_bool()).unwrap_or(true);
    let res = st.manager.refresh_conversation_summary(&cid, force).await;
    Ok(Json(res))
}

async fn delete_conv_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    st.manager.reset_conversation(&cid);
    if !st.db.delete_conversation(&cid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    }
    // v5.9.0: drop any persisted llama-server slot snapshot for this
    // conversation so stale KV state never lingers on disk.
    let db_c = st.db.clone();
    let cid_c = cid.clone();
    tokio::spawn(async move {
        crate::llama_slots::clear_conversation_slots(&db_c, &cid_c).await;
    });
    let db_bk = st.db.clone();
    let cid_bk = cid.clone();
    let _ = tokio::task::spawn_blocking(move || backups::purge_conversation(&db_bk, &cid_bk)).await;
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
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Query(q): Query<ExportQuery>,
) -> Result<Response, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    let Some(conv) = st.db.get_conversation(&cid) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    };
    let msgs = st.db.get_messages(&cid);
    let safe_cid = cid
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect::<String>();
    let fname = if safe_cid.is_empty() {
        "conversation".to_string()
    } else {
        format!("conversation-{safe_cid}")
    };
    if q.format == "json" {
        return Ok((
            [
                (
                    header::CONTENT_TYPE,
                    "application/json; charset=utf-8".to_string(),
                ),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{fname}.json\""),
                ),
            ],
            serde_json::to_string_pretty(&json!({"conversation": conv, "messages": msgs}))
                .unwrap_or_else(|_| "{}".to_string()),
        )
            .into_response());
    }
    let title = conv["title"].as_str().unwrap_or("Conversation");
    let mut md = format!("# {title}\n\n");
    for m in msgs {
        let role = m["role"].as_str().unwrap_or("assistant");
        let content = m["content"].as_str().unwrap_or("");
        md.push_str(&format!(
            "## {}\n\n{}\n\n",
            role.to_ascii_uppercase(),
            content
        ));
    }
    Ok((
        [
            (
                header::CONTENT_TYPE,
                "text/markdown; charset=utf-8".to_string(),
            ),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{fname}.md\""),
            ),
        ],
        md,
    )
        .into_response())
}

async fn fork_conv_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiErr> {
    let (owner, _) = ensure_conv_access(&st.db, &sess, &cid)?;
    let up_to = body
        .as_ref()
        .and_then(|b| b["message_id"].as_str().map(str::to_string));
    let Some(forked) = st.db.fork_conversation(&cid, up_to.as_deref()) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Conversation not found"));
    };
    let fid = forked["id"].as_str().unwrap_or("").to_string();
    if !fid.is_empty() && !owner.is_empty() {
        st.db.set_conversation_owner(&fid, &owner);
    }
    let forked = if !fid.is_empty() {
        st.db.get_conversation(&fid).unwrap_or(forked)
    } else {
        forked
    };
    Ok(Json(json!({"ok": true, "conversation": forked})))
}

async fn regen_conv_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    let conv_lock = st.manager.conv_lock(&cid);
    let Ok(_guard) = conv_lock.try_lock() else {
        return Err(api_err(
            StatusCode::CONFLICT,
            "Conversation is currently running",
        ));
    };
    if st.manager.is_running(&cid) {
        return Err(api_err(
            StatusCode::CONFLICT,
            "Conversation is currently running",
        ));
    }
    let Some(prompt) = st.db.delete_last_turn(&cid) else {
        return Err(api_err(StatusCode::BAD_REQUEST, "Nothing to regenerate"));
    };
    st.manager.invalidate_live_transcript(&cid);
    let (queued, _) = st.manager.start_or_queue(&cid, &prompt);
    Ok(Json(
        json!({"ok": true, "queued": queued, "prompt": prompt}),
    ))
}

async fn conv_context_snippet_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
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
    turn_opt: Option<Arc<Mutex<LiveTurn>>>,
    req_gen: Option<u64>,
) -> Response {
    let Some(turn) = turn_opt else {
        let s = stream::once(async {
            Ok::<_, Infallible>(
                axum::response::sse::Event::default()
                    .event("idle")
                    .data("{\"done\":true}"),
            )
        });
        return sse_response(s);
    };

    let (history, mut rx, already_done, turn_gen) = {
        let g = lock_unpoison(&turn);
        (g.history.clone(), g.tx.subscribe(), g.done, g.gen)
    };

    if let Some(qg) = req_gen {
        if qg > 0 && qg != turn_gen {
            let s = stream::once(async move {
                Ok::<_, Infallible>(
                    axum::response::sse::Event::default()
                        .event("stale")
                        .data(json!({"gen": turn_gen}).to_string()),
                )
            });
            return sse_response(s);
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
            if already_done && !saw_terminal {
                // History was trimmed (LiveTurn caps it at 2000 entries) and
                // the terminal event was evicted: synthesize one from a
                // snapshot so the client settles instead of reconnecting.
                let (content, thinking, tools, steps, file_changes, shared_files) = {
                    let g = lock_unpoison(&turn);
                    (
                        g.content.clone(),
                        g.thinking.clone(),
                        g.tools.clone(),
                        g.steps.clone(),
                        g.file_changes.clone(),
                        g.shared_files.clone(),
                    )
                };
                yield Ok::<_, Infallible>(
                    axum::response::sse::Event::default()
                        .event("done")
                        .data(json!({
                            "content": content,
                            "thinking": thinking,
                            "tools": tools,
                            "steps": steps,
                            "file_changes": file_changes,
                            "shared_files": shared_files,
                        }).to_string()),
                );
            }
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
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let terminal_opt = {
                                let g = lock_unpoison(&turn);
                                if g.done {
                                    g.history
                                        .iter()
                                        .rev()
                                        .find(|(ev, _)| matches!(ev.as_str(), "done" | "error" | "cancelled"))
                                        .cloned()
                                        .or_else(|| {
                                            Some((
                                                "done".to_string(),
                                                json!({
                                                    "content": g.content,
                                                    "thinking": g.thinking,
                                                    "tools": g.tools,
                                                    "steps": g.steps,
                                                    "file_changes": g.file_changes,
                                                    "shared_files": g.shared_files,
                                                }),
                                            ))
                                        })
                                } else {
                                    None
                                }
                            };
                            if let Some((ev, val)) = terminal_opt {
                                yield Ok(
                                    axum::response::sse::Event::default()
                                        .event(ev)
                                        .data(val.to_string()),
                                );
                                break;
                            }
                            // Close stream after signaling lag so the client reconnects
                            // and replays the authoritative history instead of silently missing deltas.
                            yield Ok(
                                axum::response::sse::Event::default()
                                    .event("resync")
                                    .data(json!({"lagged": true, "gen": turn_gen}).to_string()),
                            );
                            break;
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    };
    sse_response(sse_stream)
}

async fn chat_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiErr> {
    let (user, is_root) = ensure_conv_access(&st.db, &sess, &cid)?;
    let raw_prompt = body["prompt"]
        .as_str()
        .or_else(|| body["message"].as_str())
        .unwrap_or("")
        .to_string();
    let force_compact = body["force_compact"]
        .as_bool()
        .or_else(|| body["compact"].as_bool())
        .unwrap_or(false);
    let mut prompt_text = raw_prompt
        .strip_prefix(COMPACT_MARKER)
        .map(|s| s.to_string())
        .unwrap_or(raw_prompt);
    let had_compact_prefix = force_compact
        || body["prompt"]
            .as_str()
            .or_else(|| body["message"].as_str())
            .unwrap_or("")
            .starts_with(COMPACT_MARKER);
    if let Some(ref_ids) = body["context_conversation_ids"].as_array() {
        let mut seen = std::collections::HashSet::new();
        let mut blocks = Vec::new();
        for item in ref_ids.iter().take(5) {
            let rc = item.as_str().unwrap_or("").trim();
            if rc.is_empty() || rc == cid || !seen.insert(rc.to_string()) {
                continue;
            }
            if !st.db.user_owns_conversation(rc, &user, is_root) {
                continue;
            }
            if let Some(snip) = st.db.build_conversation_context_snippet(rc, 6000) {
                if let Some(s) = snip["snippet"].as_str().filter(|x| !x.is_empty()) {
                    let title = snip["title"].as_str().unwrap_or("Chat");
                    blocks.push(format!(
                        "[REFERENCED CONVERSATION: {title}]\n{s}\n[/REFERENCED CONVERSATION]"
                    ));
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
    if had_compact_prefix {
        prompt_text = format!("{COMPACT_MARKER}{prompt_text}");
    }
    let (queued, _) = st.manager.start_or_queue(&cid, &prompt_text);
    if queued {
        let gen = st
            .manager
            .get_live_turn(&cid)
            .map(|t| lock_unpoison(&t).gen)
            .unwrap_or(0);
        return Ok(Json(json!({
            "queued": true,
            "queue": st.manager.get_queue(&cid),
            "gen": gen,
        }))
        .into_response());
    }
    Ok(build_turn_sse_response(
        st.manager.get_live_turn(&cid),
        None,
    ))
}

async fn stream_conv_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Query(q): Query<StreamQuery>,
) -> Result<Response, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    Ok(build_turn_sse_response(
        st.manager.get_live_turn(&cid),
        q.gen,
    ))
}

async fn conv_context_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    Ok(Json(st.manager.context_usage(&cid).await))
}

async fn clear_queue_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    st.manager.clear_queue(&cid);
    Ok(Json(json!({"ok": true, "queue": []})))
}

async fn cancel_turn_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    let cancelled = st.manager.cancel_turn(&cid);
    Ok(Json(json!({"ok": true, "cancelled": cancelled})))
}

async fn get_resume_note_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    Ok(Json(json!({"note": st.db.agent_note_get(&cid)})))
}

async fn put_resume_note_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    let Some(note) = body["note"].as_str() else {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "note field must be a string",
        ));
    };
    let saved = st
        .db
        .agent_note_set(&cid, note)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"ok": true, "note": saved})))
}

async fn delete_resume_note_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    Ok(Json(
        json!({"ok": true, "deleted": st.db.agent_note_delete(&cid)}),
    ))
}

async fn list_approvals_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    Ok(Json(json!({
        "pending": st.manager.list_pending_approvals(&cid),
        "pending_questions": st.manager.list_pending_questions(&cid),
        "running": st.manager.is_running(&cid),
    })))
}

async fn resolve_approval_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(approval_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let Some(cid) = st.manager.approval_conversation_id(&approval_id) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Approval not found"));
    };
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    let approved = body["approved"]
        .as_bool()
        .or_else(|| body["allow"].as_bool())
        .unwrap_or(false);
    let ok = st.manager.resolve_approval(&approval_id, approved);
    Ok(Json(json!({"ok": ok, "approved": approved})))
}

async fn list_questions_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    Ok(Json(json!({
        "pending": st.manager.list_pending_questions(&cid),
        "running": st.manager.is_running(&cid),
    })))
}

async fn resolve_question_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(question_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiErr> {
    let Some(cid) = st.manager.question_conversation_id(&question_id) else {
        return Err(api_err(StatusCode::NOT_FOUND, "Question not found"));
    };
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    let skipped = body["skipped"]
        .as_bool()
        .or_else(|| body["skip"].as_bool())
        .unwrap_or(false);
    let payload = if skipped { None } else { Some(body) };
    let ok = st.manager.resolve_question(&question_id, payload);
    Ok(Json(json!({"ok": ok, "skipped": skipped})))
}
