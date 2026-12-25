//! `find_file` / `find_by_name` and `search_directory` / `grep_search` tool handlers.
//! Split 1:1 from `fs.rs` (v5.23.0).

use std::io::Read;
use std::path::Path;

use regex::Regex;
use serde_json::Value;

use super::super::path::resolve_workspace_path;
use super::super::truncate_chars;
use super::common::{glob_match_ci, open_nofollow_read, walk_workspace_filtered};

pub fn find_file_tool(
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

pub fn search_directory_tool(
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
    } else if matches.len() >= 150 {
        format!(
            "{}\n[Truncated at 150 matches; narrow SearchPath or make Query more specific.]",
            matches.join("\n")
        )
    } else {
        matches.join("\n")
    }
}
