//! Shared path confinement helpers for server file routes.
//! Unifies the single-filename canonicalize-and-containment checks previously
//! hand-rolled in `workspace/logs.rs`, `uploads/download.rs`, and
//! `workspace/files.rs` (v5.23.0).

use std::path::{Component, Path, PathBuf};

use axum::http::StatusCode;

use super::{api_err, ApiErr};

/// Confine a single bare filename (no separators, no `..`) under `base`,
/// canonicalizing both and requiring containment. Returns the canonical
/// target path. Errors use the caller's `not_found`/`forbidden` messages.
pub fn confine_single_filename(
    base: &Path,
    fname: &str,
    invalid_msg: &str,
    not_found_msg: &str,
    forbidden_msg: &str,
) -> Result<PathBuf, ApiErr> {
    if fname.is_empty() || fname.contains('/') || fname.contains('\\') || fname.contains("..") {
        return Err(api_err(StatusCode::BAD_REQUEST, invalid_msg));
    }
    let mut comps = Path::new(fname).components();
    if !matches!(comps.next(), Some(Component::Normal(_))) || comps.next().is_some() {
        return Err(api_err(StatusCode::BAD_REQUEST, invalid_msg));
    }
    let candidate = base.join(fname);
    let base_canon =
        std::fs::canonicalize(base).map_err(|_| api_err(StatusCode::NOT_FOUND, not_found_msg))?;
    let cand_canon = std::fs::canonicalize(&candidate)
        .map_err(|_| api_err(StatusCode::NOT_FOUND, not_found_msg))?;
    if !cand_canon.starts_with(&base_canon) {
        return Err(api_err(StatusCode::FORBIDDEN, forbidden_msg));
    }
    Ok(cand_canon)
}

/// Confine a bare log filename under `log_dir` and require it to be a file.
/// Thin wrapper over `confine_single_filename` preserving the original
/// `workspace/logs.rs` error strings.
pub fn confine_log_path(log_dir: &Path, raw: &str) -> Result<PathBuf, ApiErr> {
    let resolved = confine_single_filename(
        log_dir,
        raw.trim(),
        "Invalid log file name",
        "Log file not found",
        "Refusing to tail outside the log directory",
    )?;
    if !resolved.is_file() {
        return Err(api_err(
            StatusCode::FORBIDDEN,
            "Refusing to tail outside the log directory",
        ));
    }
    Ok(resolved)
}
