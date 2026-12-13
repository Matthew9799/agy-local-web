//! File uploads, SVG attachment hardening, and conversation artifacts CRUD routes.

use std::path::PathBuf;

use axum::extract::{Multipart, Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::config::{get_shared_files_dir, get_upload_dir};
use crate::extract::extract_document_text;
use crate::AppState;

use super::common::{api_err, ApiErr, AuthSession};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/artifacts", get(list_artifacts_handler).post(create_artifact_handler))
        .route("/api/artifacts/:aid", delete(delete_artifact_handler))
        .route("/api/uploads", post(upload_file_handler))
        .route("/api/uploads/:fname/preview", get(preview_upload_handler))
        .route("/api/uploads/:fname", get(download_upload_handler))
        .route("/api/shared/:fname/preview", get(preview_shared_handler))
        .route("/api/shared/:fname", get(download_shared_handler))
}

#[derive(Deserialize)]
struct ArtifactQuery {
    #[serde(default)]
    conversation_id: Option<String>,
}

async fn list_artifacts_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    Query(q): Query<ArtifactQuery>,
) -> Result<Json<Value>, ApiErr> {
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
    _auth: AuthSession,
    State(st): State<AppState>,
    Json(body): Json<ArtifactCreateReq>,
) -> Result<Json<Value>, ApiErr> {
    let a = st
        .db
        .create_artifact(&body.conversation_id, &body.title, &body.content, &body.kind)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({"ok": true, "artifact": a})))
}

async fn delete_artifact_handler(
    _auth: AuthSession,
    State(st): State<AppState>,
    AxumPath(aid): AxumPath<String>,
) -> Result<Json<Value>, ApiErr> {
    if !st.db.delete_artifact(&aid) {
        return Err(api_err(StatusCode::NOT_FOUND, "Artifact not found"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn upload_file_handler(
    _auth: AuthSession,
    mut multipart: Multipart,
) -> Result<Json<Value>, ApiErr> {
    let upload_dir = get_upload_dir();
    let _ = std::fs::create_dir_all(&upload_dir);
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

fn svg_attachment_response(fname: &str, bytes: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", fname.replace('"', "_")),
            ),
        ],
        bytes,
    )
        .into_response()
}

async fn preview_upload_handler(
    _auth: AuthSession,
    AxumPath(fname): AxumPath<String>,
) -> Result<Response, ApiErr> {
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
                (header::CONTENT_DISPOSITION, "inline".to_string()),
            ],
            bytes,
        )
            .into_response());
    }
    if ext == "svg" {
        let bytes = std::fs::read(&p).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        return Ok(svg_attachment_response(&fname, bytes));
    }
    let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    let is_pdf = ext == "pdf";
    let extracted = extract_document_text(&p, &ext, 60_000);
    let text = if extracted.is_empty() && !is_pdf {
        String::from_utf8_lossy(&std::fs::read(&p).unwrap_or_default())
            .chars()
            .take(60_000)
            .collect()
    } else {
        extracted
    };
    Ok(Json(json!({
        "filename": fname,
        "size": size,
        "is_pdf": is_pdf,
        "is_image": false,
        "url": format!("/api/uploads/{fname}"),
        "content": text,
        "text": text,
    }))
    .into_response())
}

#[derive(Deserialize)]
struct SharedDownloadQuery {
    #[serde(default)]
    inline: Option<String>,
}

fn display_name_from_stored(fname: &str) -> &str {
    // Strip the `<hex10>_` UUID prefix so downloads use the clean display name.
    if let Some((prefix, rest)) = fname.split_once('_') {
        if (prefix.len() == 8 || prefix.len() == 10)
            && prefix.chars().all(|c| c.is_ascii_hexdigit())
            && !rest.is_empty()
        {
            return rest;
        }
    }
    fname
}

async fn preview_shared_handler(
    _auth: AuthSession,
    AxumPath(fname): AxumPath<String>,
) -> Result<Response, ApiErr> {
    let p = safe_shared_path(&fname)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "Shared file not found"));
    }
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") {
        let bytes = std::fs::read(&p).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mime = mime_guess::from_path(&p).first_or_octet_stream();
        return Ok((
            [
                (header::CONTENT_TYPE, mime.as_ref().to_string()),
                (header::CONTENT_DISPOSITION, "inline".to_string()),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            ],
            bytes,
        )
            .into_response());
    }
    let is_pdf = ext == "pdf";
    let extracted = extract_document_text(&p, &ext, 60_000);
    // For SVG, HTML, code, text, JSON, CSV, Markdown, etc.: return safe JSON
    // text preview (never render active HTML/SVG inline!).
    let text = if !extracted.is_empty() {
        extracted
    } else if !is_pdf {
        let raw = std::fs::read(&p).unwrap_or_default();
        // Avoid dumping binary garbage into the text viewer.
        let sample_len = raw.len().min(4096);
        let has_nul = raw[..sample_len].contains(&0);
        if has_nul {
            String::new()
        } else {
            String::from_utf8_lossy(&raw).chars().take(60_000).collect()
        }
    } else {
        String::new()
    };
    let dl_url = format!("/api/shared/{fname}");
    let inline_url = if is_pdf {
        format!("/api/shared/{fname}?inline=1")
    } else {
        dl_url.clone()
    };
    Ok(Json(json!({
        "filename": display_name_from_stored(&fname),
        "stored_name": fname,
        "size": size,
        "is_pdf": is_pdf,
        "is_image": false,
        "url": dl_url,
        "inline_url": inline_url,
        "content": text,
        "text": text,
    }))
    .into_response())
}

async fn download_shared_handler(
    _auth: AuthSession,
    AxumPath(fname): AxumPath<String>,
    Query(q): Query<SharedDownloadQuery>,
) -> Result<Response, ApiErr> {
    let p = safe_shared_path(&fname)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "Shared file not found"));
    }
    let bytes = std::fs::read(&p).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mime = mime_guess::from_path(&p).first_or_octet_stream();
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    let clean_name = display_name_from_stored(&fname).replace('"', "_");
    // Only PDFs and safe raster images may ever be served inline (when ?inline=1);
    // everything else (including SVG and HTML) is strictly `attachment` + `nosniff`.
    let want_inline = matches!(q.inline.as_deref(), Some("1" | "true"));
    let allow_inline = want_inline
        && matches!(ext.as_str(), "pdf" | "png" | "jpg" | "jpeg" | "gif" | "webp");
    let disposition = if allow_inline {
        format!("inline; filename=\"{clean_name}\"")
    } else {
        format!("attachment; filename=\"{clean_name}\"")
    };
    Ok((
        [
            (header::CONTENT_TYPE, mime.as_ref().to_string()),
            (header::CONTENT_DISPOSITION, disposition),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
        ],
        bytes,
    )
        .into_response())
}

fn safe_shared_path(fname: &str) -> Result<PathBuf, ApiErr> {
    let base = get_shared_files_dir();
    if fname.is_empty() || fname.contains('/') || fname.contains('\\') || fname.contains("..") {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid filename"));
    }
    Ok(base.join(fname))
}

async fn download_upload_handler(
    _auth: AuthSession,
    AxumPath(fname): AxumPath<String>,
) -> Result<Response, ApiErr> {
    let p = safe_upload_path(&fname)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "File not found"));
    }
    let bytes = std::fs::read(&p).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mime = mime_guess::from_path(&p).first_or_octet_stream();
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    if ext == "svg" {
        return Ok(svg_attachment_response(&fname, bytes));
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
