//! Chat / SSE: build_turn_sse_response, chat, stream, context, queue, cancel. Split 1:1 from `conversations.rs` (v5.22.0).

use std::convert::Infallible;

use std::sync::{Arc, Mutex};

use std::time::Duration;

use axum::extract::{Path as AxumPath, Query, State};

use axum::http::StatusCode;

use axum::response::{IntoResponse, Response};

use axum::Json;

use futures_util::stream;

use serde::Deserialize;

use serde_json::{json, Value};

use crate::agent::{LiveTurn, COMPACT_MARKER};

use crate::util::lock_unpoison;

use crate::AppState;

use super::super::common::{api_err, ensure_conv_access, sse_response, ApiErr, AuthSession};

#[derive(Deserialize, Default)]
pub(super) struct StreamQuery {
    #[serde(default)]
    gen: Option<u64>,
}

pub(super) fn build_turn_sse_response(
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

pub(super) async fn chat_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
    Json(body): Json<crate::contracts::ChatReq>,
) -> Result<Response, ApiErr> {
    let (user, is_root) = ensure_conv_access(&st.db, &sess, &cid)?;
    let raw_prompt = body.prompt.or(body.message).unwrap_or_default();
    let force_compact = body.force_compact.or(body.compact).unwrap_or(false);
    let had_compact_prefix = force_compact || raw_prompt.starts_with(COMPACT_MARKER);
    let mut prompt_text = raw_prompt
        .strip_prefix(COMPACT_MARKER)
        .map(|s| s.to_string())
        .unwrap_or(raw_prompt);
    if let Some(ref ref_ids) = body.context_conversation_ids {
        let mut seen = std::collections::HashSet::new();
        let mut blocks = Vec::new();
        for rc_raw in ref_ids.iter().take(5) {
            let rc = rc_raw.trim();
            if rc.is_empty() || rc == cid || !seen.insert(rc.to_string()) {
                continue;
            }
            if !st.db.user_owns_conversation(rc, &user, is_root) {
                continue;
            }
            if let Some(snip) = st.db.build_conversation_context_snippet(rc, 6000) {
                if let Some(s) = snip["snippet"].as_str().filter(|x| !x.is_empty()) {
                    let title = snip["title"].as_str().unwrap_or("Chat");
                    let raw_block = format!(
                        "[REFERENCED CONVERSATION: {title}]\n{s}\n[/REFERENCED CONVERSATION]"
                    );
                    blocks.push(crate::agent::wrap_untrusted_output(
                        "referenced_conversation",
                        &raw_block,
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
    // Cap concurrent *new* conversations (queued steers on an already-running
    // conversation remain allowed so users can still interrupt/guide active work).
    let already_running = st.manager.is_running(&cid);
    let max_turns = crate::agent::AgentManager::max_concurrent_turns();
    if !already_running && st.manager.active_turns_count() >= max_turns {
        return Err(api_err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Server is at maximum concurrent chat turns ({max_turns}); try again shortly."),
        ));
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

pub(super) async fn stream_conv_handler(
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

pub(super) async fn conv_context_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    Ok(Json(st.manager.context_usage(&cid).await))
}

pub(super) async fn clear_queue_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    st.manager.clear_queue(&cid);
    Ok(Json(json!({"ok": true, "queue": []})))
}

pub(super) async fn cancel_turn_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(cid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    let _ = ensure_conv_access(&st.db, &sess, &cid)?;
    let cancelled = st.manager.cancel_turn(&cid);
    Ok(Json(json!({"ok": true, "cancelled": cancelled})))
}
