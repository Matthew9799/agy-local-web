//! `list_directory` / `list_dir` tool handler. Split 1:1 from `fs.rs` (v5.23.0).

use std::path::Path;

use serde_json::Value;

pub fn list_directory_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
) -> String {
    list_directory_tool_for_conv(args, workspace, allow_outside_reads, db_dir, None)
}

pub fn list_directory_tool_for_conv(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
    current_cid: Option<&str>,
) -> String {
    let raw = ["DirectoryPath", "path", "dir_path"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .unwrap_or(workspace);
    let rp = match crate::tools::resolve_workspace_path_for_conv(
        raw,
        workspace,
        allow_outside_reads,
        false,
        db_dir,
        current_cid,
    ) {
        Ok(p) => p,
        Err(e) => return e,
    };
    if !rp.is_dir() {
        return format!("Error: not a directory: {}", rp.display());
    }
    let Ok(rd) = std::fs::read_dir(&rp) else {
        return format!("Error reading directory {}", rp.display());
    };
    let mut entries: Vec<(bool, String, u64)> = Vec::new();
    const MAX_LIST_SCAN: usize = 5_000;
    let mut scan_truncated = false;
    for entry in rd.flatten() {
        if entries.len() >= MAX_LIST_SCAN {
            scan_truncated = true;
            break;
        }
        let ft = entry.file_type().ok();
        let is_dir = ft.as_ref().map(|t| t.is_dir()).unwrap_or(false);
        let name = entry.file_name().to_string_lossy().into_owned();
        let size = std::fs::symlink_metadata(entry.path())
            .map(|m| m.len())
            .unwrap_or(0);
        entries.push((!is_dir, name, size));
    }
    entries.sort();
    let total_entries = entries.len();
    let mut lines = Vec::new();
    for (is_file, name, size) in entries.iter().take(400) {
        if !is_file {
            lines.push(format!("{name}/ [dir]"));
        } else {
            lines.push(format!("{name} ({size} bytes)"));
        }
    }
    let mut out = format!("{}\n{}", rp.display(), lines.join("\n"));
    if scan_truncated {
        out.push_str(&format!(
            "\n...[truncated: showing first 400 of >{MAX_LIST_SCAN} entries]"
        ));
    } else if total_entries > 400 {
        out.push_str(&format!(
            "\n...[truncated: showing first 400 of {total_entries} entries]"
        ));
    }
    out
}
