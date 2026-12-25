//! `read_file` / `view_file` tool handler. Split 1:1 from `fs.rs` (v5.23.0).

use std::io::Read;
use std::path::Path;

use serde_json::Value;

use super::super::path::{extract_raw_path, resolve_workspace_path};
use super::super::truncate_chars;
use super::common::{open_nofollow_read, parse_pos_line, MAX_READ_FILE_BYTES};

pub fn read_file_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
) -> String {
    let raw = extract_raw_path(args).unwrap_or("");
    let rp = match resolve_workspace_path(raw, workspace, allow_outside_reads, false, db_dir) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let Ok(sym_meta) = std::fs::symlink_metadata(&rp) else {
        return format!("Error: file not found: {}", rp.display());
    };
    if !sym_meta.is_file() {
        return format!("Error: not a regular file: {}", rp.display());
    }
    let Ok(f) = open_nofollow_read(&rp) else {
        return format!("Error: file not found: {}", rp.display());
    };
    let Ok(meta) = f.metadata() else {
        return format!("Error reading {}", rp.display());
    };
    if !meta.is_file() {
        return format!("Error: not a regular file: {}", rp.display());
    }
    if meta.len() > MAX_READ_FILE_BYTES {
        return format!(
            "Error: {} exceeds maximum readable file size ({} bytes).",
            rp.display(),
            MAX_READ_FILE_BYTES
        );
    }
    let s_line = parse_pos_line(args, &["StartLine", "start_line"], 1);
    let mut e_line = parse_pos_line(args, &["EndLine", "end_line"], s_line.saturating_add(399));
    if e_line < s_line {
        e_line = s_line.saturating_add(399);
    }
    e_line = e_line.min(s_line.saturating_add(799));

    let mut bytes = Vec::new();
    if f.take(MAX_READ_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return format!("Error reading {}", rp.display());
    }
    if bytes.len() as u64 > MAX_READ_FILE_BYTES {
        return format!(
            "Error: {} exceeds maximum readable file size ({} bytes).",
            rp.display(),
            MAX_READ_FILE_BYTES
        );
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut total = 0usize;
    let mut out = String::new();
    let mut truncated = false;
    for (idx, line) in text.lines().enumerate() {
        let lineno = idx + 1;
        total = lineno;
        if !truncated && lineno >= s_line && lineno <= e_line {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("{lineno}: {line}"));
            if out.len() > 45_000 {
                out = truncate_chars(&out, 45_000);
                out.push_str("\n...[truncated]...");
                truncated = true;
            }
        }
    }
    let last_shown = e_line.min(total);
    let trunc_note = if truncated {
        "\n[Truncated at 45,000 bytes; call read_file with a narrower StartLine/EndLine range to continue.]"
            .to_string()
    } else if last_shown < total {
        format!(
            "\n[More lines remain ({last_shown}/{total}); call read_file with StartLine={} to continue.]",
            last_shown + 1
        )
    } else {
        String::new()
    };
    format!(
        "Showing lines {}-{} of {total} ({})\n{out}{trunc_note}",
        s_line,
        last_shown,
        rp.display()
    )
}
