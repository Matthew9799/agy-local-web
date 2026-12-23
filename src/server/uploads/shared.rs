//! Shared-file preview and download routes. Split 1:1 from `uploads.rs` (v5.22.0).

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::AppState;

use crate::extract::extract_document_text;

use super::super::common::{api_err, auth_is_root, ApiErr, AuthSession};
use super::download::safe_shared_path;
use super::upload::{read_bounded_prefix, sanitize_disposition_filename};

#[derive(Deserialize)]
pub(super) struct SharedDownloadQuery {
    #[serde(default)]
    inline: Option<String>,
}

pub(super) fn display_name_from_stored(fname: &str) -> &str {
    // Strip the `<hex>_` UUID prefix (8, 10, or 32 hex chars) so downloads use the clean display name.
    if let Some((prefix, rest)) = fname.split_once('_') {
        if matches!(prefix.len(), 8 | 10 | 32)
            && prefix.chars().all(|c| c.is_ascii_hexdigit())
            && !rest.is_empty()
        {
            return rest;
        }
    }
    fname
}

pub(super) async fn preview_shared_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(fname): AxumPath<String>,
) -> Result<Response, ApiErr> {
    let (user, is_root) = auth_is_root(&st.db, &sess);
    if !st.db.user_owns_file("shared", &fname, &user, is_root) {
        return Err(api_err(StatusCode::NOT_FOUND, "Shared file not found"));
    }
    let p = safe_shared_path(&fname)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "Shared file not found"));
    }
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let size = tokio::task::spawn_blocking({
        let p = p.clone();
        move || std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0)
    })
    .await
    .unwrap_or(0);
    if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") {
        const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
        let file = tokio::fs::File::open(&p)
            .await
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let len = file
            .metadata()
            .await
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .len();
        if len > MAX_IMAGE_BYTES {
            return Err(api_err(
                StatusCode::BAD_REQUEST,
                "image exceeds 32MB preview limit",
            ));
        }
        let mime = mime_guess::from_path(&p).first_or_octet_stream();
        let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(file));
        return Ok((
            [
                (header::CONTENT_TYPE, mime.as_ref().to_string()),
                (header::CONTENT_DISPOSITION, "inline".to_string()),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
                (header::CONTENT_LENGTH, len.to_string()),
            ],
            body,
        )
            .into_response());
    }
    let is_pdf = ext == "pdf";
    let p_c = p.clone();
    let ext_c = ext.clone();
    // For SVG, HTML, code, text, JSON, CSV, Markdown, etc.: return safe JSON
    // text preview (never render active HTML/SVG inline!).
    let text = tokio::task::spawn_blocking(move || {
        let extracted = extract_document_text(&p_c, &ext_c, 60_000);
        if !extracted.is_empty() {
            extracted
        } else if !is_pdf {
            let raw = read_bounded_prefix(&p_c, 256 * 1024).unwrap_or_default();
            let sample_len = raw.len().min(4096);
            if raw[..sample_len].contains(&0) {
                String::new()
            } else {
                String::from_utf8_lossy(&raw).chars().take(60_000).collect()
            }
        } else {
            String::new()
        }
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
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

pub(super) async fn download_shared_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(fname): AxumPath<String>,
    Query(q): Query<SharedDownloadQuery>,
) -> Result<Response, ApiErr> {
    let (user, is_root) = auth_is_root(&st.db, &sess);
    if !st.db.user_owns_file("shared", &fname, &user, is_root) {
        return Err(api_err(StatusCode::NOT_FOUND, "Shared file not found"));
    }
    let p = safe_shared_path(&fname)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "Shared file not found"));
    }
    // Review fix (P2): stream the file from disk instead of reading it whole
    // into memory on an async worker.
    let file = tokio::fs::File::open(&p)
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let stream = tokio_util::io::ReaderStream::new(file);
    let body = axum::body::Body::from_stream(stream);
    let mime = mime_guess::from_path(&p).first_or_octet_stream();
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let clean_name = sanitize_disposition_filename(display_name_from_stored(&fname));
    // Only PDFs and safe raster images may ever be served inline (when ?inline=1);
    // everything else (including SVG and HTML) is strictly `attachment` + `nosniff` + sandbox CSP.
    let want_inline = matches!(q.inline.as_deref(), Some("1" | "true"));
    let allow_inline = want_inline
        && matches!(
            ext.as_str(),
            "pdf" | "png" | "jpg" | "jpeg" | "gif" | "webp"
        );
    if allow_inline {
        Ok((
            [
                (header::CONTENT_TYPE, mime.as_ref().to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("inline; filename=\"{clean_name}\""),
                ),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
                (header::CONTENT_LENGTH, len.to_string()),
            ],
            body,
        )
            .into_response())
    } else {
        Ok((
            [
                (header::CONTENT_TYPE, mime.as_ref().to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{clean_name}\""),
                ),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
                (
                    header::CONTENT_SECURITY_POLICY,
                    "sandbox; default-src 'none'".to_string(),
                ),
                (header::CONTENT_LENGTH, len.to_string()),
            ],
            body,
        )
            .into_response())
    }
}
