//! Download path confinement and upload download route. Split 1:1 from `uploads.rs` (v5.22.0).

use std::path::{Component, Path, PathBuf};

use axum::extract::{Path as AxumPath, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::config::{get_shared_files_dir, get_upload_dir};
use crate::AppState;

use super::super::common::{api_err, auth_is_root, ApiErr, AuthSession};
use super::shared::display_name_from_stored;
use super::upload::{sanitize_disposition_filename, svg_attachment_response};

pub(super) fn confine_dir_filename(base: &Path, fname: &str) -> Result<PathBuf, ApiErr> {
    if fname.is_empty() || fname.contains('/') || fname.contains('\\') || fname.contains("..") {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid filename"));
    }
    let mut comps = Path::new(fname).components();
    if !matches!(comps.next(), Some(Component::Normal(_))) || comps.next().is_some() {
        return Err(api_err(StatusCode::BAD_REQUEST, "Invalid filename"));
    }
    let candidate = base.join(fname);
    let base_canon = std::fs::canonicalize(base)
        .map_err(|_| api_err(StatusCode::NOT_FOUND, "File not found"))?;
    let cand_canon = std::fs::canonicalize(&candidate)
        .map_err(|_| api_err(StatusCode::NOT_FOUND, "File not found"))?;
    if !cand_canon.starts_with(&base_canon) {
        return Err(api_err(StatusCode::FORBIDDEN, "Refusing symlink escape"));
    }
    Ok(cand_canon)
}

pub(super) fn safe_shared_path(fname: &str) -> Result<PathBuf, ApiErr> {
    confine_dir_filename(&get_shared_files_dir(), fname)
}

pub(super) async fn download_upload_handler(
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
    let p_c = p.clone();
    // Review fix v5.5.9 (P1): stream the download from disk instead of
    // buffering whole files in memory — uploads are capped at 64 MB each and
    // concurrent downloads would multiply peak heap usage.
    let file = tokio::fs::File::open(&p_c)
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let mime = mime_guess::from_path(&p).first_or_octet_stream();
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "svg" {
        let stream = tokio_util::io::ReaderStream::new(file);
        let body = axum::body::Body::from_stream(stream);
        return Ok(svg_attachment_response(&fname, len, body));
    }
    // Only safe raster images and PDFs may render inline; active documents
    // (HTML, XHTML, JS, XML, etc.) are forced to download as attachments with
    // sandbox CSP so uploaded files cannot execute scripts under 'self'.
    let clean_name = sanitize_disposition_filename(display_name_from_stored(&fname));
    let allow_inline = matches!(
        ext.as_str(),
        "pdf" | "png" | "jpg" | "jpeg" | "gif" | "webp"
    );
    let stream = tokio_util::io::ReaderStream::new(file);
    let body = axum::body::Body::from_stream(stream);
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

pub(super) fn safe_upload_path(fname: &str) -> Result<PathBuf, ApiErr> {
    confine_dir_filename(&get_upload_dir(), fname)
}
