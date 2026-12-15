//! File uploads, SVG attachment hardening, and conversation artifacts CRUD routes.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use axum::extract::{DefaultBodyLimit, Multipart, Path as AxumPath, Query, State};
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
        .route(
            "/api/artifacts",
            get(list_artifacts_handler).post(create_artifact_handler),
        )
        .route("/api/artifacts/:aid", delete(delete_artifact_handler))
        .route(
            "/api/uploads",
            post(upload_file_handler).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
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
    Ok(Json(
        json!({"artifacts": st.db.list_artifacts(q.conversation_id.as_deref())}),
    ))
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
        .create_artifact(
            &body.conversation_id,
            &body.title,
            &body.content,
            &body.kind,
        )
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

async fn upload_file_handler(
    _auth: AuthSession,
    mut multipart: Multipart,
) -> Result<Json<Value>, ApiErr> {
    let upload_dir = get_upload_dir();
    std::fs::create_dir_all(&upload_dir)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;
    const MAX_TOTAL_UPLOAD_BYTES: usize = 64 * 1024 * 1024;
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
        let orig_name = field.file_name().unwrap_or("upload.bin").to_string();
        let safe_name = sanitize_upload_filename(&orig_name);
        let stored_name = format!(
            "{}_{}",
            &Uuid::new_v4().simple().to_string()[..8],
            safe_name
        );
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_UPLOAD_BYTES {
                return Err(api_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Upload exceeds 32MB",
                ));
            }
            if total_bytes.saturating_add(bytes.len() + chunk.len()) > MAX_TOTAL_UPLOAD_BYTES {
                return Err(api_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Total upload request exceeds 64MB",
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        total_bytes = total_bytes.saturating_add(bytes.len());
        let size = bytes.len();
        let dest = upload_dir.join(&stored_name);
        let ext = dest
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let dest_c = dest.clone();
        let ext_c = ext.clone();
        let extracted = tokio::task::spawn_blocking(move || -> Result<String, String> {
            std::fs::write(&dest_c, &bytes).map_err(|e| e.to_string())?;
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

fn read_bounded_prefix(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let f = std::fs::File::open(path)?;
    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
    f.take(max_bytes as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

fn svg_attachment_response(fname: &str, bytes: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", fname.replace('"', "_")),
            ),
            // v5.5.0 hardening: sandboxed CSP + nosniff so a future inline
            // reuse of this response can never execute active SVG content.
            (
                header::CONTENT_SECURITY_POLICY,
                "sandbox; default-src 'none'".to_string(),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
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
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") {
        let p_c = p.clone();
        let bytes = tokio::task::spawn_blocking(move || std::fs::read(&p_c))
            .await
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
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
    if ext == "svg" {
        let p_c = p.clone();
        let bytes = tokio::task::spawn_blocking(move || std::fs::read(&p_c))
            .await
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        return Ok(svg_attachment_response(&fname, bytes));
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
        // Review fix (P2): never block async workers on file reads; bound the
        // buffered image size so a huge file cannot be read whole into memory.
        const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
        let p_c = p.clone();
        let bytes = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
            let md = std::fs::metadata(&p_c)?;
            if md.len() > MAX_IMAGE_BYTES {
                return Err(std::io::Error::other("image exceeds 32MB preview limit"));
            }
            std::fs::read(&p_c)
        })
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, e.to_string()))?;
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

async fn download_shared_handler(
    _auth: AuthSession,
    AxumPath(fname): AxumPath<String>,
    Query(q): Query<SharedDownloadQuery>,
) -> Result<Response, ApiErr> {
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
    let clean_name = display_name_from_stored(&fname).replace('"', "_");
    // Only PDFs and safe raster images may ever be served inline (when ?inline=1);
    // everything else (including SVG and HTML) is strictly `attachment` + `nosniff`.
    let want_inline = matches!(q.inline.as_deref(), Some("1" | "true"));
    let allow_inline = want_inline
        && matches!(
            ext.as_str(),
            "pdf" | "png" | "jpg" | "jpeg" | "gif" | "webp"
        );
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
            (header::CONTENT_LENGTH, len.to_string()),
        ],
        body,
    )
        .into_response())
}

fn confine_dir_filename(base: &Path, fname: &str) -> Result<PathBuf, ApiErr> {
    if fname.is_empty() || fname.contains('/') || fname.contains('\\') || fname.contains("..") {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid filename"));
    }
    let mut comps = Path::new(fname).components();
    if !matches!(comps.next(), Some(Component::Normal(_))) || comps.next().is_some() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid filename"));
    }
    let candidate = base.join(fname);
    if let (Ok(base_canon), Ok(cand_canon)) = (
        std::fs::canonicalize(base),
        std::fs::canonicalize(&candidate),
    ) {
        if !cand_canon.starts_with(&base_canon) {
            return Err(api_err(StatusCode::FORBIDDEN, "Refusing symlink escape"));
        }
        return Ok(cand_canon);
    }
    Ok(candidate)
}

fn safe_shared_path(fname: &str) -> Result<PathBuf, ApiErr> {
    confine_dir_filename(&get_shared_files_dir(), fname)
}

async fn download_upload_handler(
    _auth: AuthSession,
    AxumPath(fname): AxumPath<String>,
) -> Result<Response, ApiErr> {
    let p = safe_upload_path(&fname)?;
    if !p.is_file() {
        return Err(api_err(StatusCode::NOT_FOUND, "File not found"));
    }
    let p_c = p.clone();
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(&p_c))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mime = mime_guess::from_path(&p).first_or_octet_stream();
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "svg" {
        return Ok(svg_attachment_response(&fname, bytes));
    }
    // Only safe raster images and PDFs may render inline; active documents
    // (HTML, XHTML, JS, XML, etc.) are forced to download as attachments with
    // sandbox CSP so uploaded files cannot execute scripts under 'self'.
    let clean_name = display_name_from_stored(&fname).replace('"', "_");
    let allow_inline = matches!(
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
            ],
            bytes,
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
                (header::CONTENT_SECURITY_POLICY, "sandbox".to_string()),
            ],
            bytes,
        )
            .into_response())
    }
}

fn safe_upload_path(fname: &str) -> Result<PathBuf, ApiErr> {
    confine_dir_filename(&get_upload_dir(), fname)
}
