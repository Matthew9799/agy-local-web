//! `create_file` / `write_to_file` and `delete_file` / `remove_file` tool handlers.
//! Split 1:1 from `fs.rs` (v5.23.0).

use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::super::path::{
    canonicalize_partial_strict, expand_tilde, extract_raw_path, resolve_workspace_path,
};
use super::common::open_nofollow_opts;

pub fn create_file_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
) -> String {
    let raw = extract_raw_path(args).unwrap_or("");
    let rp = match resolve_workspace_path(raw, workspace, allow_outside_reads, true, db_dir) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let content = args
        .get("Content")
        .or_else(|| args.get("content"))
        .or_else(|| args.get("CodeContent"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let append = args
        .get("Append")
        .or_else(|| args.get("append"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let overwrite = args
        .get("Overwrite")
        .or_else(|| args.get("overwrite"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if rp.is_dir() {
        return format!(
            "Error: {} is a directory — `create_file` writes files only.",
            rp.display()
        );
    }
    if let Some(parent) = rp.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let res = if append {
        open_nofollow_opts()
            .create(true)
            .append(true)
            .open(&rp)
            .and_then(|mut f| f.write_all(content.as_bytes()))
    } else if !overwrite {
        match open_nofollow_opts().write(true).create_new(true).open(&rp) {
            Ok(mut f) => f.write_all(content.as_bytes()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return format!(
                    "Error: {} already exists and Overwrite is false.",
                    rp.display()
                );
            }
            Err(e) => Err(e),
        }
    } else {
        // Atomic write via sibling temp file + rename (rejecting symlink target).
        let existing_meta = std::fs::symlink_metadata(&rp).ok();
        if let Some(ref md) = existing_meta {
            if md.file_type().is_symlink() {
                return format!(
                    "Error writing {}: refusing to overwrite symlink.",
                    rp.display()
                );
            }
        }
        let tmp_path = rp.with_file_name(format!(
            ".{}.agy_tmp_{}",
            rp.file_name().and_then(|n| n.to_str()).unwrap_or("create"),
            uuid::Uuid::new_v4().simple()
        ));
        let mut tmp_opts = open_nofollow_opts();
        tmp_opts.write(true).create_new(true);
        let write_res = tmp_opts.open(&tmp_path).and_then(|mut tf| {
            tf.write_all(content.as_bytes())?;
            tf.flush()?;
            if let Some(ref md) = existing_meta {
                let _ = tf.set_permissions(md.permissions());
            }
            drop(tf);
            std::fs::rename(&tmp_path, &rp)
        });
        if write_res.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        write_res
    };
    match res {
        Ok(()) => format!("Wrote {} ({} bytes)", rp.display(), content.len()),
        Err(e) => format!("Error writing {}: {e}", rp.display()),
    }
}

pub fn delete_file_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
) -> String {
    let raw = extract_raw_path(args).unwrap_or("");
    let trimmed_raw = raw.trim();
    if trimmed_raw.is_empty() {
        return "Error: path is required.".to_string();
    }
    let stripped_raw = {
        let s = trimmed_raw.trim_end_matches('/');
        if s.is_empty() {
            trimmed_raw
        } else {
            s
        }
    };
    let expanded = expand_tilde(stripped_raw);
    let candidate = if expanded.is_absolute() {
        expanded
    } else {
        PathBuf::from(workspace).join(expanded)
    };
    // If deleting a symlink in the workspace, unlink ONLY the symlink after checking parent confinement.
    if let Ok(md) = std::fs::symlink_metadata(&candidate) {
        if md.file_type().is_symlink() {
            let Some(parent) = candidate.parent() else {
                return "Error: invalid delete path.".to_string();
            };
            let Some(fname) = candidate.file_name() else {
                return "Error: invalid delete path.".to_string();
            };
            let parent_str = parent.to_string_lossy();
            let resolved_parent = match resolve_workspace_path(
                &parent_str,
                workspace,
                allow_outside_reads,
                true,
                db_dir,
            ) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let link_path = resolved_parent.join(fname);
            return match std::fs::remove_file(&link_path) {
                Ok(()) => format!("Deleted {}", link_path.display()),
                Err(e) => format!("Error deleting {}: {e}", link_path.display()),
            };
        }
    }
    let rp = match resolve_workspace_path(trimmed_raw, workspace, allow_outside_reads, true, db_dir)
    {
        Ok(p) => p,
        Err(e) => return e,
    };
    if let Ok(ws_root) = canonicalize_partial_strict(Path::new(workspace)) {
        if rp == ws_root {
            return format!(
                "Error: refusing to delete workspace root {}.",
                ws_root.display()
            );
        }
    }
    if rp.is_dir() {
        let recursive = args
            .get("Recursive")
            .or_else(|| args.get("recursive"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !recursive {
            return format!(
                "Error: {} is a directory. Pass Recursive: true to delete it and all contents, or use `run_command` with `rm -rf` for bulk tree removal.",
                rp.display()
            );
        }
        return match std::fs::remove_dir_all(&rp) {
            Ok(()) => format!("Deleted directory {} and all contents", rp.display()),
            Err(e) => format!("Error deleting directory {}: {e}", rp.display()),
        };
    }
    match std::fs::remove_file(&rp) {
        Ok(()) => format!("Deleted {}", rp.display()),
        Err(e) => format!("Error deleting {}: {e}", rp.display()),
    }
}
