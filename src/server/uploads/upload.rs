//! Upload intake, spooling, and preview routes. Split 1:1 from `uploads.rs` (v5.22.0).

use std::io::Read;
use std::path::{Path, PathBuf};

use axum::extract::{Multipart, Path as AxumPath, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::config::get_upload_dir;
use crate::db::hex10;
use crate::extract::extract_document_text;
use crate::AppState;

use super::super::common::{api_err, auth_is_root, ApiErr, AuthSession};
use super::download::safe_upload_path;

fn sanitize_upload_filename(orig_name: &str) -> String {
    let base_name = orig_name.rsplit(['/', '\\']).next().unwrap_or("upload.bin");
    let mut cleaned: String = base_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || ".-_".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", ".");
    }
    cleaned = cleaned.trim_matches('.').to_string();
    if cleaned.is_empty() {
        return "upload.bin".to_string();
    }
    if cleaned.len() > 160 {
        if let Some(dot) = cleaned.rfind('.') {
            let ext = &cleaned[dot..];
            if ext.len() > 1 && ext.len() <= 16 {
                let stem_max = 160 - ext.len();
                let stem = cleaned[..dot.min(stem_max)].trim_end_matches('.');
                let res = if stem.is_empty() {
                    format!("upload{ext}")
                } else {
                    format!("{stem}{ext}")
                };
                return res;
            }
        }
        cleaned.truncate(160);
        cleaned = cleaned.trim_end_matches('.').to_string();
        if cleaned.is_empty() {
            return "upload.bin".to_string();
        }
    }
    cleaned
}

struct SpoolGuard {
    path: Option<PathBuf>,
}

impl SpoolGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for SpoolGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

pub(super) fn sanitize_disposition_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if (' '..='~').contains(&c) && !matches!(c, '"' | '\\' | ';') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "download".to_string()
    } else {
        cleaned
    }
}

pub(super) async fn upload_file_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    mut multipart: Multipart,
) -> Result<Json<Value>, ApiErr> {
    let (owner, _is_root) = auth_is_root(&st.db, &sess);
    let upload_dir = get_upload_dir();
    tokio::fs::create_dir_all(&upload_dir)
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;
    const MAX_TOTAL_UPLOAD_BYTES: usize = 64 * 1024 * 1024;
    const MAX_UPLOAD_FILES: usize = 32;
    let mut total_bytes: usize = 0;
    let mut uploaded = Vec::new();
    loop {
        let next = multipart.next_field().await.map_err(|e| {
            api_err(
                StatusCode::BAD_REQUEST,
                format!("Invalid multipart payload: {e}"),
            )
        })?;
        let Some(mut field) = next else {
            break;
        };
        if uploaded.len() >= MAX_UPLOAD_FILES {
            return Err(api_err(
                StatusCode::BAD_REQUEST,
                format!("Too many files in upload request (max {MAX_UPLOAD_FILES})"),
            ));
        }
        let orig_name = field.file_name().unwrap_or("upload.bin").to_string();
        let safe_name = sanitize_upload_filename(&orig_name);
        let stored_name = format!(
            "{}_{}",
            // Review fix v5.5.9 (P3-3): 10 hex chars (40 bits) instead of 8
            // (32 bits), matching every other entity-ID prefix in the codebase.
            hex10(),
            safe_name
        );
        // Review fix v5.5.9 (P1): spool each part to disk while streaming
        // instead of accumulating whole parts in RAM (32 MB/file and 64 MB/request
        // previously piled up on the heap for every in-flight upload). Limits are
        // enforced on the fly; the spool file is removed on any error or abort path.
        let spool_path = upload_dir.join(format!("{}.part", Uuid::new_v4().simple()));
        let mut spool_guard = SpoolGuard::new(spool_path.clone());
        let mut written: usize = 0;
        let spool_result = async {
            use tokio::io::AsyncWriteExt;
            let mut spool = tokio::fs::File::create(&spool_path).await.map_err(|e| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to create upload spool: {e}"),
                )
            })?;
            while let Some(chunk) = field
                .chunk()
                .await
                .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?
            {
                written = written.saturating_add(chunk.len());
                if written > MAX_UPLOAD_BYTES {
                    return Err(api_err(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "Upload exceeds 32MB",
                    ));
                }
                if total_bytes.saturating_add(written) > MAX_TOTAL_UPLOAD_BYTES {
                    return Err(api_err(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "Total upload request exceeds 64MB",
                    ));
                }
                spool
                    .write_all(&chunk)
                    .await
                    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            }
            spool.flush().await.map_err(|e| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to flush upload spool: {e}"),
                )
            })?;
            Ok(())
        }
        .await;
        spool_result?;
        let size = written;
        total_bytes = total_bytes.saturating_add(size);
        let dest = upload_dir.join(&stored_name);
        if let Err(e) = tokio::fs::rename(&spool_path, &dest).await {
            return Err(api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to finalize upload: {e}"),
            ));
        }
        spool_guard.disarm();
        let _ = st.db.set_file_owner("upload", &stored_name, &owner, "");
        let ext = dest
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let dest_c = dest.clone();
        let ext_c = ext.clone();
        let extracted = tokio::task::spawn_blocking(move || -> Result<String, String> {
            Ok(extract_document_text(&dest_c, &ext_c, 120_000))
        })
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        let is_image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp");
        uploaded.push(json!({
            "filename": stored_name,
            "original_name": orig_name,
            "path": dest.display().to_string(),
            "size": size,
            "is_image": is_image,
            "extracted_text": extracted,
            "preview_url": format!("/api/uploads/{stored_name}/preview"),
            "url": format!("/api/uploads/{stored_name}"),
        }));
    }
    Ok(Json(json!({"ok": true, "files": uploaded})))
}

pub(super) fn read_bounded_prefix(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let f = std::fs::File::open(path)?;
    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
    f.take(max_bytes as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Build the hardened SVG attachment response (sandboxed CSP + nosniff so
/// active SVG content can never execute, even if reused inline later).
pub(super) fn svg_attachment_response(fname: &str, len: u64, body: axum::body::Body) -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!(
                    "attachment; filename=\"{}\"",
                    sanitize_disposition_filename(fname)
                ),
            ),
            // v5.5.0 hardening: sandboxed CSP + nosniff so a future inline
            // reuse of this response can never execute active SVG content.
            (
                header::CONTENT_SECURITY_POLICY,
                "sandbox; default-src 'none'".to_string(),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (header::CONTENT_LENGTH, len.to_string()),
        ],
        body,
    )
        .into_response()
}

pub(super) async fn preview_upload_handler(
    AuthSession(sess): AuthSession,
    State(st): State<AppState>,
    AxumPath(fname): AxumPath<String>,
) -> Result<Response, ApiErr> {
    let (user, is_root) = auth_is_root(&st.db, &sess);
    if !st.db.user_owns_file("upload", &fname, &user, is_root) {
        return Err(api_err(StatusCode::NOT_FOUND, "File not found"));
    }
    let p = safe_upload_path(&fname)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "File not found"));
    }
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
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
    if ext == "svg" {
        let p_c = p.clone();
        let bytes = tokio::task::spawn_blocking(move || {
            // Preview is a forced attachment download: stream from disk
            // instead of buffering the whole file (review fix v5.5.9 P1).
            let file = std::fs::File::open(&p_c)?;
            let len = std::fs::metadata(&p_c).map(|m| m.len()).unwrap_or(0);
            Ok::<_, std::io::Error>((file, len))
        })
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(
            tokio::fs::File::from_std(bytes.0),
        ));
        return Ok(svg_attachment_response(&fname, bytes.1, body));
    }
    let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    let is_pdf = ext == "pdf";
    let p_c = p.clone();
    let ext_c = ext.clone();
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
