//! Conversation CRUD, chat turn SSE streaming, queue control, resume notes, and approvals routes.
//! Split 1:1 into `crud`, `chat`, `notes`, and `approvals` (v5.22.0).

pub mod approvals;
pub mod chat;
pub mod crud;
pub mod notes;

use crate::AppState;
use axum::routing::{delete, get, post};
use axum::Router;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/conversations",
            get(crud::list_convs_handler).post(crud::create_conv_handler),
        )
        .route(
            "/api/conversations/:cid",
            get(crud::get_conv_handler)
                .patch(crud::patch_conv_handler)
                .delete(crud::delete_conv_handler),
        )
        .route(
            "/api/messages/:mid/tool/:tool_id",
            get(crud::get_tool_output_handler),
        )
        .route(
            "/api/conversations/:cid/summary",
            post(crud::refresh_summary_handler),
        )
        .route(
            "/api/conversations/:cid/export",
            get(crud::export_conv_handler),
        )
        .route(
            "/api/conversations/:cid/fork",
            post(crud::fork_conv_handler),
        )
        .route(
            "/api/conversations/:cid/regenerate",
            post(crud::regen_conv_handler),
        )
        .route(
            "/api/conversations/:cid/context-snippet",
            get(crud::conv_context_snippet_handler),
        )
        .route("/api/conversations/:cid/chat", post(chat::chat_handler))
        .route(
            "/api/conversations/:cid/stream",
            get(chat::stream_conv_handler),
        )
        .route(
            "/api/conversations/:cid/context",
            get(chat::conv_context_handler),
        )
        .route(
            "/api/conversations/:cid/queue",
            delete(chat::clear_queue_handler),
        )
        .route(
            "/api/conversations/:cid/cancel",
            post(chat::cancel_turn_handler),
        )
        .route(
            "/api/conversations/:cid/resume-note",
            get(notes::get_resume_note_handler)
                .put(notes::put_resume_note_handler)
                .delete(notes::delete_resume_note_handler),
        )
        .route(
            "/api/conversations/:cid/approvals",
            get(approvals::list_approvals_handler),
        )
        .route(
            "/api/approvals/:approval_id",
            post(approvals::resolve_approval_handler),
        )
        .route(
            "/api/conversations/:cid/questions",
            get(approvals::list_questions_handler),
        )
        .route(
            "/api/questions/:question_id",
            post(approvals::resolve_question_handler),
        )
}
