//! `find_file` / `find_by_name` and `search_directory` / `grep_search` tool handlers.
//! `.gitignore`-aware, streaming binary-safe line scanning, relative-path globs,
//! mtime-sorted file lookup, and `files_with_matches` / `count` / `content` modes.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use regex::RegexBuilder;
use serde_json::Value;

use super::super::truncate_chars;
use super::common::{
    glob_match_ci, open_nofollow_read, path_glob_match, walk_workspace_filtered_tracked,
    MAX_WALK_ENTRIES,
};

const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;
const BINARY_SNIFF_BYTES: usize = 8192;

fn file_mtime_secs(entry: &walkdir::DirEntry) -> u64 {
    entry
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn find_file_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
) -> String {
    find_file_tool_for_conv(args, workspace, allow_outside_reads, db_dir, None)
}

pub fn find_file_tool_for_conv(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
    current_cid: Option<&str>,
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
    let max_results = args
        .get("MaxResults")
        .or_else(|| args.get("max_results"))
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).clamp(1, 500))
        .unwrap_or(200);
    let is_path_glob = pat.contains('/') || pat.contains("**");
    let has_glob = pat.contains('*') || pat.contains('?');
    let pat_low = pat.to_ascii_lowercase();
    let rp = match crate::tools::resolve_workspace_path_for_conv(
        raw_dir,
        workspace,
        allow_outside_reads,
        false,
        db_dir,
        current_cid,
    ) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let hit_walk_limit = Arc::new(AtomicBool::new(false));
    let mut found: Vec<(u64, String)> = Vec::new();
    const MAX_CANDIDATES: usize = 2_000;
    let mut candidate_capped = false;
    for entry in walk_workspace_filtered_tracked(&rp, hit_walk_limit.clone(), db_dir, current_cid) {
        if entry.depth() == 0 {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        let matched = if pat_low.is_empty() {
            true
        } else if is_path_glob {
            let rel = entry
                .path()
                .strip_prefix(&rp)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| name.to_string());
            path_glob_match(pat, &rel, true)
        } else if has_glob {
            glob_match_ci(&pat_low, &name)
        } else {
            name.to_ascii_lowercase().contains(&pat_low)
        };
        if matched {
            if found.len() >= MAX_CANDIDATES {
                candidate_capped = true;
                break;
            }
            found.push((file_mtime_secs(&entry), entry.path().display().to_string()));
        }
    }
    if found.is_empty() {
        let mut msg = "No matching files found.".to_string();
        if hit_walk_limit.load(Ordering::Relaxed) {
            msg.push_str(&format!(
                "\n[Walk stopped after {MAX_WALK_ENTRIES} entries; narrow SearchDirectory.]"
            ));
        }
        return msg;
    }
    // Sort most-recently-modified first (tie-break lexicographically).
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let total_matched = found.len();
    let shown: Vec<String> = found
        .into_iter()
        .take(max_results)
        .map(|(_, p)| p)
        .collect();
    let mut out = shown.join("\n");
    if candidate_capped || total_matched > max_results {
        let more_label = if candidate_capped {
            format!(">{MAX_CANDIDATES}")
        } else {
            total_matched.to_string()
        };
        out.push_str(&format!(
            "\n[Truncated: showing {max_results} of {more_label} matching paths (sorted by mtime); narrow SearchDirectory or Pattern.]"
        ));
    } else if hit_walk_limit.load(Ordering::Relaxed) {
        out.push_str(&format!(
            "\n[Walk stopped after {MAX_WALK_ENTRIES} entries; narrow SearchDirectory to ensure complete results.]"
        ));
    }
    out
}

fn matches_file_glob(path: &Path, root: &Path, glob_pat: &str) -> bool {
    let g = glob_pat.trim();
    if g.is_empty() {
        return true;
    }
    if g.contains('/') || g.contains("**") {
        let rel = path
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"));
        path_glob_match(g, &rel, true)
    } else {
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        glob_match_ci(g, name)
    }
}

pub fn search_directory_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
) -> String {
    search_directory_tool_for_conv(args, workspace, allow_outside_reads, db_dir, None)
}

pub fn search_directory_tool_for_conv(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
    current_cid: Option<&str>,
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
    let file_glob = args
        .get("Glob")
        .or_else(|| args.get("glob"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let case_insensitive = args
        .get("CaseInsensitive")
        .or_else(|| args.get("case_insensitive"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let output_mode = args
        .get("OutputMode")
        .or_else(|| args.get("output_mode"))
        .and_then(|v| v.as_str())
        .unwrap_or("content")
        .trim()
        .to_ascii_lowercase();
    let context_lines = args
        .get("ContextLines")
        .or_else(|| args.get("context_lines"))
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).min(5))
        .unwrap_or(0);
    let max_results = args
        .get("MaxResults")
        .or_else(|| args.get("max_results"))
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).clamp(1, 500))
        .unwrap_or(150);

    let rp = match crate::tools::resolve_workspace_path_for_conv(
        raw_dir,
        workspace,
        allow_outside_reads,
        false,
        db_dir,
        current_cid,
    ) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let regex = RegexBuilder::new(query)
        .case_insensitive(case_insensitive)
        .build()
        .ok();
    let query_low = if case_insensitive {
        Some(query.to_ascii_lowercase())
    } else {
        None
    };

    let line_matches = |line: &str| -> bool {
        if let Some(ref r) = regex {
            r.is_match(line)
        } else if let Some(ref ql) = query_low {
            line.to_ascii_lowercase().contains(ql)
        } else {
            line.contains(query)
        }
    };

    let hit_walk_limit = Arc::new(AtomicBool::new(false));
    let mut results = Vec::new();
    let mut truncated = false;

    for entry in walk_workspace_filtered_tracked(&rp, hit_walk_limit.clone(), db_dir, current_cid) {
        if !entry.file_type().is_file() {
            continue;
        }
        if !file_glob.is_empty() && !matches_file_glob(entry.path(), &rp, file_glob) {
            continue;
        }
        let Ok(mut f) = open_nofollow_read(entry.path()) else {
            continue;
        };
        let Ok(meta) = f.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_SEARCH_FILE_BYTES {
            continue;
        }
        // Sniff first 8 KiB for NUL bytes to skip binary files immediately without reading the full file.
        let mut sniff = [0u8; BINARY_SNIFF_BYTES];
        let Ok(n) = f.read(&mut sniff) else {
            continue;
        };
        if n == 0 || sniff[..n].contains(&0) {
            continue;
        }
        let chained = std::io::Cursor::new(sniff[..n].to_vec()).chain(f);
        let mut reader = BufReader::new(chained);
        let mut buf = Vec::new();
        let mut lineno = 0usize;
        let mut file_hit_count = 0usize;
        let mut before_ring: VecDeque<(usize, String)> = VecDeque::with_capacity(context_lines + 1);
        let mut after_remaining = 0usize;
        let mut last_emitted_line = 0usize;
        let path_disp = entry.path().display().to_string();

        loop {
            buf.clear();
            let Ok(read_n) = reader.read_until(b'\n', &mut buf) else {
                break;
            };
            if read_n == 0 {
                break;
            }
            lineno += 1;
            if buf.ends_with(b"\n") {
                buf.pop();
            }
            if buf.ends_with(b"\r") {
                buf.pop();
            }
            let line = String::from_utf8_lossy(&buf);
            let hit = line_matches(&line);

            if output_mode == "files_with_matches" {
                if hit {
                    results.push(path_disp.clone());
                    if results.len() >= max_results {
                        truncated = true;
                    }
                    break;
                }
                continue;
            }
            if output_mode == "count" {
                if hit {
                    file_hit_count += 1;
                }
                continue;
            }

            // Default: content mode (with optional ContextLines).
            if hit {
                if context_lines > 0 {
                    for (bln, btxt) in before_ring.drain(..) {
                        if bln > last_emitted_line && results.len() < max_results {
                            results.push(format!("{path_disp}:{bln}-{btxt}"));
                            last_emitted_line = bln;
                        }
                    }
                }
                if results.len() >= max_results {
                    truncated = true;
                    break;
                }
                results.push(format!(
                    "{path_disp}:{lineno}:{}",
                    truncate_chars(&line, 240)
                ));
                last_emitted_line = lineno;
                after_remaining = context_lines;
                if results.len() >= max_results {
                    truncated = true;
                    break;
                }
            } else if after_remaining > 0 {
                if results.len() < max_results {
                    results.push(format!(
                        "{path_disp}:{lineno}-{}",
                        truncate_chars(&line, 240)
                    ));
                    last_emitted_line = lineno;
                }
                after_remaining -= 1;
            } else if context_lines > 0 {
                if before_ring.len() == context_lines {
                    before_ring.pop_front();
                }
                before_ring.push_back((lineno, truncate_chars(&line, 240)));
            }
        }

        if output_mode == "count" && file_hit_count > 0 {
            results.push(format!("{path_disp}:{file_hit_count}"));
            if results.len() >= max_results {
                truncated = true;
            }
        }
        if truncated {
            break;
        }
    }

    if results.is_empty() {
        let mut msg = "No matches found.".to_string();
        if hit_walk_limit.load(Ordering::Relaxed) {
            msg.push_str(&format!(
                "\n[Walk stopped after {MAX_WALK_ENTRIES} entries; narrow SearchPath.]"
            ));
        }
        msg
    } else if truncated {
        format!(
            "{}\n[Truncated at {max_results} matches; narrow SearchPath, add Glob, or make Query more specific.]",
            results.join("\n")
        )
    } else if hit_walk_limit.load(Ordering::Relaxed) {
        format!(
            "{}\n[Walk stopped after {MAX_WALK_ENTRIES} entries; narrow SearchPath for complete coverage.]",
            results.join("\n")
        )
    } else {
        results.join("\n")
    }
}
