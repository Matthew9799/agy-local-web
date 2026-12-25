//! `edit_file` / `replace_file_content` / `patch_file` tool handler. Split 1:1 from `fs.rs` (v5.23.0).

use std::io::{Read, Write};
use std::path::Path;

use serde_json::Value;

use super::super::diff::apply_edits_with_meta;
use super::super::path::{extract_raw_path, resolve_workspace_path};
use super::common::{open_nofollow_opts, open_nofollow_read, MAX_READ_FILE_BYTES};

pub fn edit_file_tool(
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
    let Ok(sym_meta) = std::fs::symlink_metadata(&rp) else {
        return format!("Error reading {}", rp.display());
    };
    if !sym_meta.is_file() {
        return format!("Error: not a regular file: {}", rp.display());
    }
    let Ok(f) = open_nofollow_read(&rp) else {
        return format!("Error reading {}", rp.display());
    };
    let Ok(meta) = f.metadata() else {
        return format!("Error reading {}", rp.display());
    };
    if !meta.is_file() {
        return format!("Error: not a regular file: {}", rp.display());
    }
    if meta.len() > MAX_READ_FILE_BYTES {
        return format!(
            "Error: {} exceeds maximum editable file size ({} bytes).",
            rp.display(),
            MAX_READ_FILE_BYTES
        );
    }
    let mut old_bytes = Vec::new();
    if f.take(MAX_READ_FILE_BYTES + 1)
        .read_to_end(&mut old_bytes)
        .is_err()
        || old_bytes.len() as u64 > MAX_READ_FILE_BYTES
    {
        return format!(
            "Error: {} exceeds maximum editable file size ({} bytes).",
            rp.display(),
            MAX_READ_FILE_BYTES
        );
    }
    let Ok(old) = String::from_utf8(old_bytes) else {
        return format!("Error: {} is not valid UTF-8 text.", rp.display());
    };
    let (text, replaced_count, used_fuzzy) = match apply_edits_with_meta(&old, args, true) {
        Ok(res) => res,
        Err(msg) => return msg,
    };
    if text == old {
        return format!(
            "No changes: file already matches the requested edit state: {}",
            rp.display()
        );
    }
    let tmp_path = rp.with_file_name(format!(
        ".{}.agy_tmp_{}",
        rp.file_name().and_then(|n| n.to_str()).unwrap_or("edit"),
        uuid::Uuid::new_v4().simple()
    ));
    let mut tmp_opts = open_nofollow_opts();
    tmp_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        tmp_opts.mode(0o600);
    }
    let mut tmp_file = match tmp_opts.open(&tmp_path) {
        Ok(tf) => tf,
        Err(e) => {
            return format!("Error writing {}: {e}", rp.display());
        }
    };
    #[cfg(unix)]
    {
        let _ = std::fs::set_permissions(&tmp_path, sym_meta.permissions());
    }
    if let Err(e) = tmp_file
        .write_all(text.as_bytes())
        .and_then(|_| tmp_file.flush())
    {
        drop(tmp_file);
        let _ = std::fs::remove_file(&tmp_path);
        return format!("Error writing {}: {e}", rp.display());
    }
    if let Err(e) = tmp_file.set_permissions(meta.permissions()) {
        drop(tmp_file);
        let _ = std::fs::remove_file(&tmp_path);
        return format!("Error writing {}: {e}", rp.display());
    }
    drop(tmp_file);
    if let Err(e) = std::fs::rename(&tmp_path, &rp) {
        let _ = std::fs::remove_file(&tmp_path);
        return format!("Error writing {}: {e}", rp.display());
    }
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = text.lines().collect();
    let diff = similar::TextDiff::from_slices(&old_lines, &new_lines);
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut first_line: Option<usize> = None;
    for ch in diff.iter_all_changes() {
        match ch.tag() {
            similar::ChangeTag::Insert => {
                added += 1;
                if first_line.is_none() {
                    first_line = ch.new_index().map(|i| i + 1);
                }
            }
            similar::ChangeTag::Delete => {
                removed += 1;
                if first_line.is_none() {
                    first_line = ch.old_index().map(|i| i + 1);
                }
            }
            similar::ChangeTag::Equal => {}
        }
    }
    let mut notes = Vec::new();
    notes.push(format!("+{added}/-{removed} lines"));
    if let Some(ln) = first_line {
        notes.push(format!("first at line {ln}"));
    }
    if replaced_count > 1 {
        notes.push(format!("{replaced_count} occurrences replaced"));
    }
    if used_fuzzy {
        notes.push("matched via whitespace-tolerant fallback".to_string());
    }
    format!("Updated {} ({})", rp.display(), notes.join(", "))
}
