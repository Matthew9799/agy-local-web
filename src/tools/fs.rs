//! Synchronous workspace filesystem tool handlers and tool execution dispatcher.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::Value;
use walkdir::WalkDir;

use super::diff::apply_edits_to_text;
use super::path::{
    canonicalize_partial_strict, expand_tilde, extract_raw_path, resolve_workspace_path,
};
use super::shell::ShellPool;
use super::truncate_chars;

fn open_nofollow_opts() -> std::fs::OpenOptions {
    let mut opts = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts
}

fn open_nofollow_read(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = open_nofollow_opts();
    opts.read(true).open(path)
}

const MAX_READ_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_WALK_ENTRIES: usize = 25_000;

fn walk_workspace_filtered(root: &Path) -> impl Iterator<Item = walkdir::DirEntry> {
    WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let n = e.file_name().to_string_lossy();
            !matches!(
                n.as_ref(),
                ".git" | "node_modules" | "target" | "__pycache__"
            )
        })
        .flatten()
        .take(MAX_WALK_ENTRIES)
}

fn parse_pos_line(args: &Value, keys: &[&str], default: usize) -> usize {
    for k in keys {
        if let Some(v) = args.get(*k) {
            if let Some(n) = v.as_i64() {
                return if n >= 1 { n as usize } else { 1 };
            }
            if let Some(s) = v.as_str() {
                if let Ok(n) = s.trim().parse::<i64>() {
                    return if n >= 1 { n as usize } else { 1 };
                }
            }
        }
    }
    default
}

fn glob_match_ci(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().map(|c| c.to_ascii_lowercase()).collect();
    let t: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
    let (mut pi, mut ti, mut star, mut match_ti) = (0usize, 0usize, None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            match_ti = ti;
        } else if let Some(sp) = star {
            pi = sp + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn read_file_tool(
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
    format!(
        "Showing lines {}-{} of {total} ({})\n{out}",
        s_line,
        e_line.min(total),
        rp.display()
    )
}

fn list_directory_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
) -> String {
    let raw = ["DirectoryPath", "path", "dir_path"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .unwrap_or(workspace);
    let rp = match resolve_workspace_path(raw, workspace, allow_outside_reads, false, db_dir) {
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

fn find_file_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
) -> String {
    let raw_dir = ["SearchDirectory", "DirectoryPath", "path"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .unwrap_or(workspace);
    let pat = args
        .get("Pattern")
        .or_else(|| args.get("pattern"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let has_glob = pat.contains('*') || pat.contains('?');
    let pat_low = pat.to_ascii_lowercase();
    let rp = match resolve_workspace_path(raw_dir, workspace, allow_outside_reads, false, db_dir) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let mut found = Vec::new();
    for entry in walk_workspace_filtered(&rp) {
        let name = entry.file_name().to_string_lossy();
        let matched = if pat_low.is_empty() {
            true
        } else if has_glob {
            glob_match_ci(&pat_low, &name)
        } else {
            name.to_ascii_lowercase().contains(&pat_low)
        };
        if matched {
            found.push(entry.path().display().to_string());
            if found.len() >= 200 {
                break;
            }
        }
    }
    if found.is_empty() {
        "No matching files found.".to_string()
    } else {
        found.join("\n")
    }
}

fn search_directory_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
) -> String {
    let raw_dir = ["SearchPath", "path", "DirectoryPath"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .unwrap_or(workspace);
    let query = args
        .get("Query")
        .or_else(|| args.get("query"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if query.is_empty() {
        return "Error: Query is required.".to_string();
    }
    let rp = match resolve_workspace_path(raw_dir, workspace, allow_outside_reads, false, db_dir) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let regex = Regex::new(query).ok();
    let mut matches = Vec::new();
    for entry in walk_workspace_filtered(&rp) {
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(f) = open_nofollow_read(entry.path()) else {
            continue;
        };
        let Ok(meta) = f.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > 1_000_000 {
            continue;
        }
        let mut bytes = Vec::new();
        if f.take(1_000_001).read_to_end(&mut bytes).is_err() || bytes.len() > 1_000_000 {
            continue;
        }
        if bytes.contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (idx, line) in text.lines().enumerate() {
            let hit = regex
                .as_ref()
                .map(|r| r.is_match(line))
                .unwrap_or_else(|| line.contains(query));
            if hit {
                matches.push(format!(
                    "{}:{}:{}",
                    entry.path().display(),
                    idx + 1,
                    truncate_chars(line, 240)
                ));
                if matches.len() >= 150 {
                    break;
                }
            }
        }
        if matches.len() >= 150 {
            break;
        }
    }
    if matches.is_empty() {
        "No matches found.".to_string()
    } else {
        matches.join("\n")
    }
}

fn edit_file_tool(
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
    let text = match apply_edits_to_text(&old, args, true) {
        Ok(t) => t,
        Err(msg) => return msg.to_string(),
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
    format!("Updated {}", rp.display())
}

fn create_file_tool(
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
        open_nofollow_opts()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&rp)
            .and_then(|mut f| f.write_all(content.as_bytes()))
    };
    match res {
        Ok(()) => format!("Wrote {} ({} bytes)", rp.display(), content.len()),
        Err(e) => format!("Error writing {}: {e}", rp.display()),
    }
}

fn delete_file_tool(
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

#[allow(clippy::too_many_arguments)]
pub fn execute_sync_fs_tool(
    name: &str,
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    read_only: bool,
    shell_pool: &ShellPool,
    default_persistent_tid: Option<&str>,
    db_dir: Option<&Path>,
) -> (String, Option<String>) {
    execute_sync_fs_tool_inner(
        name,
        args,
        workspace,
        allow_outside_reads,
        read_only,
        shell_pool,
        default_persistent_tid,
        db_dir,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn execute_sync_fs_tool_with_turn_scope(
    name: &str,
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    read_only: bool,
    shell_pool: &ShellPool,
    default_persistent_tid: Option<&str>,
    db_dir: Option<&Path>,
    turn_scope: Option<&mut crate::tools::TurnShellScope>,
) -> (String, Option<String>) {
    execute_sync_fs_tool_inner(
        name,
        args,
        workspace,
        allow_outside_reads,
        read_only,
        shell_pool,
        default_persistent_tid,
        db_dir,
        turn_scope,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_sync_fs_tool_inner(
    name: &str,
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    read_only: bool,
    shell_pool: &ShellPool,
    default_persistent_tid: Option<&str>,
    db_dir: Option<&Path>,
    turn_scope: Option<&mut crate::tools::TurnShellScope>,
) -> (String, Option<String>) {
    let norm = name.to_ascii_lowercase();
    match norm.as_str() {
        "view_file" | "read_file" => (
            read_file_tool(args, workspace, allow_outside_reads, db_dir),
            None,
        ),
        "list_dir" | "list_directory" => (
            list_directory_tool(args, workspace, allow_outside_reads, db_dir),
            None,
        ),
        "find_by_name" | "find_file" => (
            find_file_tool(args, workspace, allow_outside_reads, db_dir),
            None,
        ),
        "grep_search" | "search_directory" => (
            search_directory_tool(args, workspace, allow_outside_reads, db_dir),
            None,
        ),
        "update_steps" => ("Steps updated.".to_string(), None),
        "edit_file" | "replace_file_content" | "patch_file" => {
            if read_only {
                (
                    "Error: read-only mode prevents editing files.".to_string(),
                    None,
                )
            } else {
                (
                    edit_file_tool(args, workspace, allow_outside_reads, db_dir),
                    None,
                )
            }
        }
        "write_to_file" | "create_file" => {
            if read_only {
                (
                    "Error: read-only mode prevents writing files.".to_string(),
                    None,
                )
            } else {
                (
                    create_file_tool(args, workspace, allow_outside_reads, db_dir),
                    None,
                )
            }
        }
        "delete_file" | "remove_file" => {
            if read_only {
                (
                    "Error: read-only mode prevents deleting files.".to_string(),
                    None,
                )
            } else {
                (
                    delete_file_tool(args, workspace, allow_outside_reads, db_dir),
                    None,
                )
            }
        }
        "run_command" => {
            if read_only {
                (
                    "Error: read-only mode disables run_command.".to_string(),
                    None,
                )
            } else {
                shell_pool.run_command_with_turn_scope(
                    args,
                    workspace,
                    default_persistent_tid,
                    turn_scope,
                )
            }
        }
        "command_status" => {
            let scope = turn_scope.as_deref().map(|s| s.owner_scope()).unwrap_or("");
            (shell_pool.command_status_scoped(args, scope), None)
        }
        "send_command_input" => {
            if read_only {
                (
                    "Error: read-only mode disables send_command_input.".to_string(),
                    None,
                )
            } else {
                let scope = turn_scope.as_deref().map(|s| s.owner_scope()).unwrap_or("");
                (shell_pool.send_command_input_scoped(args, scope), None)
            }
        }
        _ => (format!("Unknown tool '{name}'"), None),
    }
}
