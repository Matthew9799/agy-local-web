//! Agent-to-user chat file sharing (`share_file` tool) with workspace
//! confinement, filename sanitization, size/count caps, and immutable snapshots.

use std::io::Read;
use std::path::Path;

use base64::Engine as _;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::config::{get_share_max_bytes, get_shared_files_dir};

use super::path::resolve_workspace_path;
use super::truncate_chars;

pub const MAX_SHARED_FILES_PER_TURN: usize = 12;

/// Sanitize a user/model-supplied display filename into a safe single-segment
/// basename (no path separators, no `..`, ASCII-safe, max 120 chars preserving
/// extension).
pub fn sanitize_shared_filename(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Error: filename is required.".to_string());
    }
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if base.is_empty() || base == "." || base == ".." {
        return Err("Error: invalid filename.".to_string());
    }
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('.');
    if cleaned.is_empty() || cleaned.contains("..") {
        return Err("Error: invalid filename.".to_string());
    }
    if cleaned.len() <= 120 {
        return Ok(cleaned.to_string());
    }
    // Preserve extension when clamping long filenames.
    if let Some(dot) = cleaned.rfind('.') {
        let ext = &cleaned[dot..];
        if ext.len() <= 16 && dot > 0 {
            let stem_max = 120usize.saturating_sub(ext.len());
            let stem = cleaned[..stem_max.min(dot)].trim_end_matches('.');
            if !stem.is_empty() {
                let out = format!("{stem}{ext}");
                if !out.contains("..") {
                    return Ok(out);
                }
            }
        }
    }
    let clamped = cleaned[..120].trim_matches('.');
    if clamped.is_empty() || clamped.contains("..") {
        return Err("Error: invalid filename.".to_string());
    }
    Ok(clamped.to_string())
}

/// Execute the `share_file` tool, returning structured file metadata on success.
pub fn execute_share_file(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
    already_shared_count: usize,
) -> Result<Value, String> {
    if already_shared_count >= MAX_SHARED_FILES_PER_TURN {
        return Err(format!(
            "Error: maximum of {MAX_SHARED_FILES_PER_TURN} shared files per turn reached."
        ));
    }

    let max_bytes = get_share_max_bytes();
    let raw_path = args
        .get("path")
        .or_else(|| args.get("Path"))
        .or_else(|| args.get("file_path"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_content = args
        .get("content")
        .or_else(|| args.get("Content"))
        .and_then(|v| v.as_str());
    let raw_filename = args
        .get("filename")
        .or_else(|| args.get("name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let encoding = args
        .get("encoding")
        .and_then(|v| v.as_str())
        .unwrap_or("utf8")
        .trim()
        .to_ascii_lowercase();
    let description = args
        .get("description")
        .or_else(|| args.get("caption"))
        .and_then(|v| v.as_str())
        .map(|s| truncate_chars(s.trim(), 240))
        .unwrap_or_default();

    let create_dest = |display_name: &str| -> Result<(String, String, std::path::PathBuf, std::fs::File), String> {
        let shared_dir = get_shared_files_dir();
        std::fs::create_dir_all(&shared_dir)
            .map_err(|e| format!("Error: failed creating shared files directory: {e}"))?;
        let id = Uuid::new_v4().simple().to_string();
        let stored_name = format!("{id}_{display_name}");
        let dest = shared_dir.join(&stored_name);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let f = opts
            .open(&dest)
            .map_err(|e| format!("Error: failed creating shared file: {e}"))?;
        Ok((id, stored_name, dest, f))
    };

    let (id, display_name, stored_name, dest, size_bytes): (
        String,
        String,
        String,
        std::path::PathBuf,
        u64,
    ) =
        if let Some(path_str) = raw_path {
            let resolved =
                resolve_workspace_path(path_str, workspace, allow_outside_reads, false, db_dir)?;
            if let Some(fname) = resolved.file_name().and_then(|s| s.to_str()) {
                let low = fname.to_ascii_lowercase();
                if matches!(
                    low.as_str(),
                    ".env" | ".env.local" | ".env.production" | "id_rsa" | "id_ed25519" | "id_ecdsa"
                ) || resolved
                    .components()
                    .collect::<Vec<_>>()
                    .windows(2)
                    .any(|w| w[0].as_os_str() == ".git" && w[1].as_os_str() == "hooks")
                {
                    return Err(format!(
                        "Error: sharing sensitive file '{}' is forbidden.",
                        fname
                    ));
                }
            }
            let sym_meta = std::fs::symlink_metadata(&resolved)
                .map_err(|e| format!("Error: cannot read {}: {e}", resolved.display()))?;
            if !sym_meta.is_file() {
                return Err(format!(
                    "Error: {} is not a regular file.",
                    resolved.display()
                ));
            }
            let mut open_opts = std::fs::OpenOptions::new();
            open_opts.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                open_opts.custom_flags(libc::O_NOFOLLOW);
            }
            let f = open_opts
                .open(&resolved)
                .map_err(|e| format!("Error: cannot read {}: {e}", resolved.display()))?;
            let meta = f
                .metadata()
                .map_err(|e| format!("Error: cannot read {}: {e}", resolved.display()))?;
            if !meta.is_file() {
                return Err(format!(
                    "Error: {} is not a regular file.",
                    resolved.display()
                ));
            }
            if meta.len() as usize > max_bytes {
                return Err(format!(
                    "Error: file exceeds the {} MB sharing limit.",
                    max_bytes / (1024 * 1024)
                ));
            }
            let fallback_name = resolved
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("shared_file");
            let name = sanitize_shared_filename(raw_filename.unwrap_or(fallback_name))?;
            let (id, stored_name, dest, mut out_f) = create_dest(&name)?;
            let mut limited = f.take((max_bytes + 1) as u64);
            let copied = match std::io::copy(&mut limited, &mut out_f) {
                Ok(n) => n,
                Err(e) => {
                    drop(out_f);
                    let _ = std::fs::remove_file(&dest);
                    return Err(format!("Error: failed copying {}: {e}", resolved.display()));
                }
            };
            if copied as usize > max_bytes {
                drop(out_f);
                let _ = std::fs::remove_file(&dest);
                return Err(format!(
                    "Error: file exceeds the {} MB sharing limit.",
                    max_bytes / (1024 * 1024)
                ));
            }
            (id, name, stored_name, dest, copied)
        } else if let Some(content_str) = raw_content {
            let fname = raw_filename.ok_or_else(|| {
                "Error: `filename` is required when creating a shared file from `content`.".to_string()
            })?;
            let name = sanitize_shared_filename(fname)?;
            let data = match encoding.as_str() {
                "base64" => {
                    let max_b64_chars = (max_bytes / 3 + 2) * 4;
                    let non_ws_count = content_str
                        .bytes()
                        .filter(|b| !b.is_ascii_whitespace())
                        .count();
                    if non_ws_count > max_b64_chars {
                        return Err(format!(
                            "Error: base64 content exceeds the {} MB sharing limit.",
                            max_bytes / (1024 * 1024)
                        ));
                    }
                    let compact: String = content_str
                        .chars()
                        .filter(|c| !c.is_ascii_whitespace())
                        .collect();
                    base64::engine::general_purpose::STANDARD
                        .decode(compact)
                        .map_err(|e| format!("Error: invalid base64 content: {e}"))?
                }
                "" | "utf8" | "utf-8" | "text" => content_str.as_bytes().to_vec(),
                other => {
                    return Err(format!(
                        "Error: unsupported encoding '{other}' (expected utf8 or base64)."
                    ));
                }
            };
            if data.len() > max_bytes {
                return Err(format!(
                    "Error: content exceeds the {} MB sharing limit.",
                    max_bytes / (1024 * 1024)
                ));
            }
            let (id, stored_name, dest, mut out_f) = create_dest(&name)?;
            if let Err(e) = std::io::Write::write_all(&mut out_f, &data) {
                drop(out_f);
                let _ = std::fs::remove_file(&dest);
                return Err(format!("Error: failed writing shared file: {e}"));
            }
            let sz = data.len() as u64;
            (id, name, stored_name, dest, sz)
        } else {
            return Err(
                "Error: provide either `path` (existing file in workspace) or `filename` + `content`."
                    .to_string(),
            );
        };

    let ext = dest
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mime = mime_guess::from_path(&dest)
        .first_or_octet_stream()
        .as_ref()
        .to_string();
    // Raster images can be previewed inline; SVG is intentionally false for XSS safety.
    let is_image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp");
    let is_pdf = ext == "pdf";

    Ok(json!({
        "id": id,
        "stored_name": stored_name,
        "name": display_name,
        "size": size_bytes,
        "ext": ext,
        "mime": mime,
        "is_image": is_image,
        "is_pdf": is_pdf,
        "description": description,
        "url": format!("/api/shared/{stored_name}"),
        "preview_url": format!("/api/shared/{stored_name}/preview"),
    }))
}

#[cfg(test)]
mod tests {
    use super::execute_share_file;
    use serde_json::json;

    #[test]
    fn share_file_blocks_secrets_and_uses_32_hex_id() {
        let base = std::env::temp_dir().join(format!("agy_sf_test_{}", uuid::Uuid::new_v4().simple()));
        let ws = base.join("ws");
        let data = base.join("data");
        let hooks = ws.join(".git").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(ws.join(".env"), "SECRET=1").unwrap();
        std::fs::write(ws.join("id_rsa"), "PRIVATE").unwrap();
        std::fs::write(hooks.join("pre-commit"), "#!/bin/sh\n").unwrap();

        for secret in [".env", "id_rsa", ".git/hooks/pre-commit"] {
            let err = execute_share_file(
                &json!({"path": secret}),
                ws.to_str().unwrap(),
                false,
                None,
                0,
            )
            .expect_err(&format!("expected {secret} to be blocked"));
            assert!(err.contains("forbidden"), "got {err}");
        }

        let prev_shared = std::env::var_os("AGY_WEB_SHARED_DIR");
        std::env::set_var("AGY_WEB_SHARED_DIR", &data);
        let ok = execute_share_file(
            &json!({"filename": "note.txt", "content": "hello"}),
            ws.to_str().unwrap(),
            false,
            None,
            0,
        )
        .unwrap();
        match prev_shared {
            Some(v) => std::env::set_var("AGY_WEB_SHARED_DIR", v),
            None => std::env::remove_var("AGY_WEB_SHARED_DIR"),
        }
        let id = ok["id"].as_str().unwrap();
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        let _ = std::fs::remove_dir_all(&base);
    }
}
