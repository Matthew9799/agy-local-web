//! Native agent filesystem/command tools, diff computation, step checklists, and persistent shells.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};
use similar::{ChangeTag, TextDiff};
use uuid::Uuid;
use walkdir::WalkDir;

use crate::config::{get_default_workspace, get_host_user, host_exec_available};
use crate::skills::get_shared_skills_dir;

/// Canonical read-only tool names + aliases.
pub fn is_read_only_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "view_file"
            | "read_file"
            | "list_dir"
            | "list_directory"
            | "find_by_name"
            | "find_file"
            | "grep_search"
            | "search_directory"
            | "command_status"
            | "update_steps"
            | "get_steps"
            | "invoke_subagent"
    )
}

pub fn is_file_modify_tool(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["write", "edit", "replace", "delete", "patch", "create_file", "remove_file"]
        .iter()
        .any(|k| n.contains(k))
}

/// v5.1.4: classify a file-modifying tool call for backup recording.
/// Returns Some(op) for operations that can destroy or replace existing
/// content, None for read-only/unknown tools. `op` is one of
/// "delete" | "create" | "overwrite" | "append" | "edit".
pub fn file_modify_op(name: &str, args: &Value) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    if n == "delete_file" || n == "remove_file" {
        return Some("delete");
    }
    if n == "create_file" || n == "write_to_file" {
        let append = args
            .get("Append")
            .or_else(|| args.get("append"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if append {
            return Some("append");
        }
        let overwrite = args
            .get("Overwrite")
            .or_else(|| args.get("overwrite"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if overwrite {
            return Some("overwrite");
        }
        return Some("create");
    }
    if n == "edit_file" || n == "replace_file_content" {
        return Some("edit");
    }
    // Generic fallbacks for exotic aliases that still mutate files.
    if is_file_modify_tool(name) {
        return Some("edit");
    }
    None
}

pub fn needs_approval(approval_mode: &str, tool_name: &str) -> bool {
    if approval_mode.eq_ignore_ascii_case("yolo") {
        return false;
    }
    if is_file_modify_tool(tool_name) {
        return true;
    }
    matches!(tool_name.to_ascii_lowercase().as_str(), "run_command" | "send_command_input")
}

pub fn extract_file_path_from_args(args: &Value, workspace: &str) -> Option<PathBuf> {
    let raw = ["path", "Path", "TargetFile", "file_path", "AbsolutePath", "FilePath"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()).map(str::trim))
        .filter(|s| !s.is_empty())?;
    let p = expand_tilde(raw);
    let full = if p.is_absolute() {
        p
    } else {
        PathBuf::from(workspace).join(p)
    };
    Some(std::fs::canonicalize(&full).unwrap_or(full))
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" || raw.starts_with("~/") {
        if let Ok(home) = std::env::var("HOME") {
            let rest = raw.strip_prefix("~/").unwrap_or("");
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

pub fn read_text_snapshot(path: &Path, max_bytes: usize) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() as usize > max_bytes {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn build_file_diff_entry(
    path: &Path,
    workspace: &str,
    before_text: Option<&str>,
    after_text: Option<&str>,
) -> Option<Value> {
    if before_text == after_text || (before_text.is_none() && after_text.is_none()) {
        return None;
    }
    let status = match (before_text, after_text) {
        (None, Some(_)) => "added",
        (Some(_), None) => "deleted",
        _ => "modified",
    };
    let old_lines: Vec<&str> = before_text.unwrap_or("").lines().collect();
    let new_lines: Vec<&str> = after_text.unwrap_or("").lines().collect();
    let diff = TextDiff::from_slices(&old_lines, &new_lines);
    let groups = diff.grouped_ops(3);

    let max_stored_lines = 350usize;
    let mut hunks = Vec::new();
    let mut total_added = 0usize;
    let mut total_removed = 0usize;
    let mut stored_lines = 0usize;
    let mut truncated = false;
    let mut prev_new_end = 0usize;

    for group in groups {
        let first_old = group.first().map(|op| op.old_range().start).unwrap_or(0);
        let first_new = group.first().map(|op| op.new_range().start).unwrap_or(0);
        let last_old = group.last().map(|op| op.old_range().end).unwrap_or(0);
        let last_new = group.last().map(|op| op.new_range().end).unwrap_or(0);
        let gap_before = first_new.saturating_sub(prev_new_end);
        prev_new_end = last_new;

        let mut hunk_lines = Vec::new();
        for op in &group {
            for ch in diff.iter_changes(op) {
                match ch.tag() {
                    ChangeTag::Equal => {
                        if stored_lines < max_stored_lines {
                            hunk_lines.push(json!({
                                "type": "ctx",
                                "old": ch.old_index().map(|i| i + 1),
                                "new": ch.new_index().map(|i| i + 1),
                                "text": ch.value(),
                            }));
                            stored_lines += 1;
                        } else {
                            truncated = true;
                        }
                    }
                    ChangeTag::Delete => {
                        total_removed += 1;
                        if stored_lines < max_stored_lines {
                            hunk_lines.push(json!({
                                "type": "del",
                                "old": ch.old_index().map(|i| i + 1),
                                "new": Value::Null,
                                "text": ch.value(),
                            }));
                            stored_lines += 1;
                        } else {
                            truncated = true;
                        }
                    }
                    ChangeTag::Insert => {
                        total_added += 1;
                        if stored_lines < max_stored_lines {
                            hunk_lines.push(json!({
                                "type": "add",
                                "old": Value::Null,
                                "new": ch.new_index().map(|i| i + 1),
                                "text": ch.value(),
                            }));
                            stored_lines += 1;
                        } else {
                            truncated = true;
                        }
                    }
                }
            }
            let _ = op;
        }
        if !hunk_lines.is_empty() {
            hunks.push(json!({
                "old_start": first_old + 1,
                "old_count": last_old.saturating_sub(first_old),
                "new_start": first_new + 1,
                "new_count": last_new.saturating_sub(first_new),
                "gap_before": gap_before,
                "lines": hunk_lines,
            }));
        }
    }

    if total_added == 0 && total_removed == 0 {
        return None;
    }

    let ws_canon = std::fs::canonicalize(workspace).unwrap_or_else(|_| PathBuf::from(workspace));
    let rel_path = path
        .strip_prefix(&ws_canon)
        .map(|r| r.display().to_string())
        .unwrap_or_else(|_| path.display().to_string());
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
    let dir = path.parent().map(|p| p.display().to_string()).unwrap_or_default();
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    Some(json!({
        "path": path.display().to_string(),
        "rel_path": rel_path,
        "name": name,
        "dir": dir,
        "ext": ext,
        "status": status,
        "added": total_added,
        "removed": total_removed,
        "truncated": truncated,
        "hunks": hunks,
    }))
}

fn extract_edits_list(args: &Value) -> Option<Vec<Value>> {
    let raw = args.get("Edits").or_else(|| args.get("ReplacementChunks"))?;
    match raw {
        Value::Array(a) => Some(a.clone()),
        Value::String(s) => serde_json::from_str::<Vec<Value>>(s.trim()).ok(),
        _ => None,
    }
}

pub fn compute_approval_diff(tool_name: &str, args: &Value, workspace: &str) -> String {
    let raw_path = ["path", "Path", "TargetFile", "file_path"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .unwrap_or("");
    if raw_path.trim().is_empty() {
        return String::new();
    }
    let p = {
        let b = expand_tilde(raw_path.trim());
        if b.is_absolute() { b } else { PathBuf::from(workspace).join(b) }
    };
    let (old_text, existed) = if p.is_file() {
        (read_text_snapshot(&p, 512_000).unwrap_or_default(), true)
    } else {
        (String::new(), false)
    };

    let mut new_text: Option<String> = None;
    if let Some(content) = args
        .get("Content")
        .and_then(|v| v.as_str())
        .or_else(|| args.get("content").and_then(|v| v.as_str()))
        .or_else(|| args.get("CodeContent").and_then(|v| v.as_str()))
    {
        let append = args
            .get("Append")
            .and_then(|v| v.as_bool())
            .or_else(|| args.get("append").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        new_text = Some(if append { format!("{old_text}{content}") } else { content.to_string() });
    } else if let (Some(tgt), Some(rep)) = (
        args.get("Target").and_then(|v| v.as_str()),
        args.get("Replacement").and_then(|v| v.as_str()),
    ) {
        if old_text.contains(tgt) {
            new_text = Some(old_text.replace(tgt, rep));
        }
    } else if let (Some(tgt), Some(rep)) = (
        args.get("TargetContent").and_then(|v| v.as_str()),
        args.get("ReplacementContent").and_then(|v| v.as_str()),
    ) {
        if old_text.contains(tgt) {
            new_text = Some(old_text.replacen(tgt, rep, 1));
        }
    } else if let Some(chunks) = extract_edits_list(args) {
        let mut candidate = old_text.clone();
        let mut changed = false;
        for ch in &chunks {
            let tgt = ch
                .get("Target")
                .and_then(|v| v.as_str())
                .or_else(|| ch.get("TargetContent").and_then(|v| v.as_str()));
            let rep = ch
                .get("Replacement")
                .and_then(|v| v.as_str())
                .or_else(|| ch.get("ReplacementContent").and_then(|v| v.as_str()));
            if let (Some(t), Some(r)) = (tgt, rep) {
                if candidate.contains(t) {
                    candidate = candidate.replacen(t, r, 1);
                    changed = true;
                }
            }
        }
        if changed {
            new_text = Some(candidate);
        }
    } else if tool_name.to_ascii_lowercase().contains("delete")
        || tool_name.to_ascii_lowercase().contains("remove")
    {
        new_text = Some(String::new());
    }

    let Some(new_str) = new_text else {
        return String::new();
    };
    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let from_hdr = if existed {
        format!("a/{name}")
    } else {
        "/dev/null".to_string()
    };
    let to_hdr = format!("b/{name}");
    let out = TextDiff::from_lines(&old_text, &new_str)
        .unified_diff()
        .context_radius(3)
        .header(&from_hdr, &to_hdr)
        .to_string();
    out.chars().take(20_000).collect()
}

/// Parse complete leaked `<tool_call>...</tool_call>` blocks (both Qwen/Hermes XML
/// `<function=name><parameter=k>v</parameter>...</function>` and JSON `{"name": ..., "arguments": ...}`)
/// when an upstream server's XML parser choked on large/nested arguments and leaked them into `text`.
/// Returns `(cleaned_text, recovered_openai_tool_calls)`.
pub fn extract_leaked_tool_calls(text: &str) -> (String, Vec<Value>) {
    let low_all = text.to_ascii_lowercase();
    let has_tc = low_all.contains("<tool_call>");
    let has_bare_fn = low_all.contains("<function=") && low_all.contains("<parameter=");
    if !has_tc && !has_bare_fn {
        return (text.to_string(), Vec::new());
    }

    let mut recovered: Vec<Value> = Vec::new();
    let mut remove_ranges: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;
    let fn_re = Regex::new(r"(?is)^<function=([^>\s]+)>").unwrap();
    let param_open_re = Regex::new(r"(?is)^\s*<parameter=([^>\s]+)>").unwrap();
    let param_close_re = Regex::new(r"(?is)^\s*</parameter>").unwrap();
    let fn_close_re = Regex::new(r"(?is)^\s*</function>").unwrap();
    let tc_close_re = Regex::new(r"(?is)^\s*</tool_call>").unwrap();
    let boundary_close_re =
        Regex::new(r"(?is)(</parameter>)\s*(?:<parameter=|</function>|</tool_call>|$)").unwrap();

    loop {
        let rem_low = text[cursor..].to_ascii_lowercase();
        let next_match = match (rem_low.find("<tool_call>"), rem_low.find("<function=")) {
            (Some(tc), Some(f)) => {
                if tc <= f {
                    Some((cursor + tc, true))
                } else {
                    Some((cursor + f, false))
                }
            }
            (Some(tc), None) => Some((cursor + tc, true)),
            (None, Some(f)) => Some((cursor + f, false)),
            (None, None) => None,
        };
        let Some((blk_start, is_tc_wrapped)) = next_match else {
            break;
        };
        let after_open = blk_start + if is_tc_wrapped { "<tool_call>".len() } else { 0 };
        let fallback_advance = blk_start + if is_tc_wrapped { "<tool_call>".len() } else { "<function=".len() };
        let tail = &text[after_open..];
        let tail_trim = tail.trim_start();
        let trim_offset = tail.len() - tail_trim.len();

        // Format B: JSON object <tool_call>{...}</tool_call>
        if is_tc_wrapped && tail_trim.starts_with('{') {
            if let Some(Ok(val)) = serde_json::Deserializer::from_str(tail_trim)
                .into_iter::<Value>()
                .next()
            {
                let rest_after_ws = after_open + trim_offset;
                if let Some(rel_end) = text[rest_after_ws..].to_ascii_lowercase().find("</tool_call>") {
                    let blk_end = rest_after_ws + rel_end + "</tool_call>".len();
                    if let Some(name) = val.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                        let args_val = val.get("arguments").cloned().unwrap_or_else(|| json!({}));
                        let args_str = match args_val {
                            Value::String(s) => s,
                            other => other.to_string(),
                        };
                        let id = format!("call_rec_{}", recovered.len() + 1);
                        recovered.push(json!({
                            "id": id,
                            "type": "function",
                            "function": {"name": name, "arguments": args_str},
                        }));
                        remove_ranges.push((blk_start, blk_end));
                        cursor = blk_end;
                        continue;
                    }
                }
            }
            cursor = fallback_advance;
            continue;
        }

        // Format A: XML <function=NAME> ... <parameter=KEY>VAL</parameter> ... </function> [</tool_call>]
        let Some(fn_cap) = fn_re.captures(tail_trim) else {
            cursor = fallback_advance;
            continue;
        };
        let fn_name = fn_cap.get(1).map(|m| m.as_str().trim()).unwrap_or("").to_string();
        if fn_name.is_empty() {
            cursor = fallback_advance;
            continue;
        }

        let mut p_cursor = after_open + trim_offset + fn_cap.get(0).unwrap().end();
        let mut args_map = serde_json::Map::new();
        let mut parsed_fn_end: Option<usize> = None;

        loop {
            let rem = &text[p_cursor..];
            if let Some(fc) = fn_close_re.captures(rem) {
                parsed_fn_end = Some(p_cursor + fc.get(0).unwrap().end());
                break;
            }
            let Some(po) = param_open_re.captures(rem) else {
                break;
            };
            let key = po.get(1).unwrap().as_str().trim().to_string();
            let val_start = p_cursor + po.get(0).unwrap().end();
            let after_key = &text[val_start..];
            let after_trim = after_key.trim_start();
            let ws_before = after_key.len() - after_trim.len();

            let is_structured_key = matches!(
                key.as_str(),
                "Edits"
                    | "ReplacementChunks"
                    | "steps"
                    | "tasks"
                    | "Overwrite"
                    | "Append"
                    | "StartLine"
                    | "EndLine"
                    | "RunPersistent"
                    | "WaitMsBeforeAsync"
                    | "ReadOnly"
                    | "Terminate"
                    | "WaitDurationSeconds"
                    | "MatchPerLine"
                    | "mcp_servers"
            );

            let mut val_parsed_opt: Option<(Value, usize)> = None;
            if is_structured_key && (after_trim.starts_with('[') || after_trim.starts_with('{')) {
                let mut de = serde_json::Deserializer::from_str(after_trim).into_iter::<Value>();
                if let Some(Ok(v)) = de.next() {
                    let json_end_rel = val_start + ws_before + de.byte_offset();
                    if let Some(close_m) = param_close_re.find(&text[json_end_rel..]) {
                        val_parsed_opt = Some((v, json_end_rel + close_m.end()));
                    }
                }
            }
            if let Some((v, next_pos)) = val_parsed_opt {
                args_map.insert(key, v);
                p_cursor = next_pos;
                continue;
            }

            let Some(cm_cap) = boundary_close_re.captures(after_key) else {
                break;
            };
            let close_tag = cm_cap.get(1).unwrap();
            let raw_slice = &after_key[..close_tag.start()];
            let clean_str = raw_slice
                .strip_prefix("\r\n")
                .or_else(|| raw_slice.strip_prefix('\n'))
                .unwrap_or(raw_slice);
            let clean_str = clean_str
                .strip_suffix("\r\n")
                .or_else(|| clean_str.strip_suffix('\n'))
                .unwrap_or(clean_str);
            let final_val = if is_structured_key {
                serde_json::from_str::<Value>(clean_str.trim())
                    .unwrap_or_else(|_| Value::String(clean_str.to_string()))
            } else {
                Value::String(clean_str.to_string())
            };
            args_map.insert(key, final_val);
            p_cursor = val_start + close_tag.end();
        }

        if let Some(mut blk_end) = parsed_fn_end {
            if is_tc_wrapped {
                if let Some(tc_m) = tc_close_re.find(&text[blk_end..]) {
                    blk_end += tc_m.end();
                }
            }
            let id = format!("call_rec_{}", recovered.len() + 1);
            recovered.push(json!({
                "id": id,
                "type": "function",
                "function": {
                    "name": fn_name,
                    "arguments": Value::Object(args_map).to_string(),
                }
            }));
            remove_ranges.push((blk_start, blk_end));
            cursor = blk_end;
        } else {
            cursor = fallback_advance;
        }
    }

    if recovered.is_empty() {
        return (text.to_string(), Vec::new());
    }

    let mut cleaned = String::with_capacity(text.len());
    let mut prev = 0usize;
    for (s, e) in remove_ranges {
        if s > prev {
            cleaned.push_str(&text[prev..s]);
        }
        prev = e;
    }
    if prev < text.len() {
        cleaned.push_str(&text[prev..]);
    }
    (cleaned.trim().to_string(), recovered)
}

pub fn detect_leaked_tool_call(text: &str) -> Option<String> {
    let low = text.to_ascii_lowercase();
    let has_tc = low.contains("<tool_call>");
    let has_fn_param = low.contains("<function=") && low.contains("<parameter=");
    if !has_tc && !has_fn_param {
        return None;
    }
    if let Ok(re) = Regex::new(r"(?is)<function=([^>\s]+)>") {
        if let Some(m) = re.captures_iter(text).last() {
            return Some(m.get(1).map(|g| g.as_str().trim()).unwrap_or("tool").to_string());
        }
    }
    if let Ok(re_json) = Regex::new(r#"(?is)<tool_call>\s*\{[^}]*"name"\s*:\s*"([^"]+)""#) {
        if let Some(m) = re_json.captures_iter(text).last() {
            return Some(m.get(1).map(|g| g.as_str().trim()).unwrap_or("tool").to_string());
        }
    }
    Some("tool".to_string())
}

pub fn normalize_steps(raw: &Value, max_in_progress: usize) -> Vec<Value> {
    let parsed: Option<Value>;
    let arr = match raw {
        Value::String(s) => {
            parsed = serde_json::from_str::<Value>(s).ok();
            parsed.as_ref().and_then(|v| v.as_array())
        }
        Value::Array(a) => Some(a),
        _ => None,
    };
    let Some(items) = arr else {
        return Vec::new();
    };
    let cap = max_in_progress.max(1);
    let mut active_seen = 0usize;
    let mut out = Vec::new();
    for item in items.iter().take(12) {
        if let Some(s) = item.as_str() {
            let title: String = s.trim().chars().take(160).collect();
            if !title.is_empty() {
                out.push(json!({"title": title, "status": "pending"}));
            }
            continue;
        }
        let Some(obj) = item.as_object() else {
            continue;
        };
        let title_raw = obj
            .get("title")
            .or_else(|| obj.get("step"))
            .or_else(|| obj.get("label"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let title: String = title_raw.chars().take(160).collect();
        if title.is_empty() {
            continue;
        }
        let st_raw = obj
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("pending")
            .trim()
            .to_ascii_lowercase()
            .replace(['-', ' '], "_");
        let mut st = match st_raw.as_str() {
            "completed" | "complete" | "finished" | "ok" => "done",
            "running" | "active" | "working" | "current" => "in_progress",
            "error" | "errored" => "failed",
            "pending" | "in_progress" | "done" | "skipped" | "failed" => st_raw.as_str(),
            _ => "pending",
        };
        if st == "in_progress" {
            if active_seen >= cap {
                st = "pending";
            } else {
                active_seen += 1;
            }
        }
        out.push(json!({"title": title, "status": st}));
    }
    out
}

/// v5.1.7: normalized title key — whitespace-collapsed, case-folded.
fn norm_title_key(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

/// Same matching rules the plan card has always used: exact, substring, or
/// >=50% CONTENT-WORD overlap (kept from the old `merge_steps` so reworded
/// titles still resolve to the same locked row).
///
/// v5.2.3: the overlap rule counts significant words only (stopwords and
/// generic stage verbs filtered, same list `closest_step_index` uses). The
/// raw-word version matched two DIFFERENT locked rows whenever they shared
/// filler ("Implement Web Detection And Restart" vs "Add Web Banner And
/// Hidden Restart" -> 50% overlap via and/web/restart), so a full-card
/// payload folded row N+1 into row N and clobbered its status — the card
/// oscillated done -> in_progress -> pending across turns and the guard
/// rejected legitimate writes against the corrupted state.
fn titles_match(a: &str, b: &str) -> bool {
    let (ka, kb) = (norm_title_key(a), norm_title_key(b));
    if ka.is_empty() || kb.is_empty() {
        return false;
    }
    if ka == kb {
        return true;
    }
    if ka.len() >= 6 && kb.len() >= 6 && (ka.contains(&kb) || kb.contains(&ka)) {
        return true;
    }
    let aw: Vec<String> = significant_words(a);
    let bw: Vec<String> = significant_words(b);
    if aw.is_empty() || bw.is_empty() {
        return false;
    }
    let shared = aw.iter().filter(|w| bw.contains(w)).count();
    shared * 2 > aw.len().max(bw.len())
}

const TITLE_STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "then", "into", "onto", "that", "this", "from", "are", "was", "has",
    "add", "new", "fix", "run", "check", "verify", "update", "use", "via", "all", "also", "step",
];

/// Content words of a title, minus filler — used to decide which locked step a
/// late discovery belongs to.
fn significant_words(title: &str) -> Vec<String> {
    norm_title_key(title)
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_ascii_lowercase())
        .filter(|w| w.len() >= 3 && !TITLE_STOPWORDS.contains(&w.as_str()))
        .collect()
}

/// Index of the locked row whose goal a title is closest to, or `None` when it
/// shares no meaningful vocabulary with the plan.
fn closest_step_index(title: &str, rows: &[Value]) -> Option<usize> {
    let words = significant_words(title);
    if words.is_empty() {
        return None;
    }
    let mut best: Option<(usize, usize)> = None;
    for (idx, row) in rows.iter().enumerate() {
        let other = significant_words(row["title"].as_str().unwrap_or(""));
        if other.is_empty() {
            continue;
        }
        let shared = words.iter().filter(|w| other.contains(w)).count();
        if shared == 0 {
            continue;
        }
        let denom = words.len().max(other.len());
        if denom == 0 || shared * 100 / denom < 34 {
            continue;
        }
        let better = match best {
            Some((_, b)) => shared > b,
            None => true,
        };
        if better {
            best = Some((idx, shared));
        }
    }
    best.map(|(idx, _)| idx)
}

pub fn is_terminal_status(status: &str) -> bool {
    matches!(status, "done" | "skipped" | "failed")
}

/// v5.2.0: a plan row counts as complete once the turn settles, even if the
/// settle status was "cancelled" (the UI renders cancelled rows distinctly).
pub fn is_complete_step_status(status: &str) -> bool {
    matches!(status, "done" | "skipped" | "failed" | "cancelled")
}

/// v5.1.7 — enforce the task-card contract the prompt asks for, deterministically.
///
/// Once the model has declared a plan the card is **locked**: its rows never
/// change again, only their statuses. Three observed failure modes are repaired
/// here, and each one is reported back through the tool result so the model
/// learns the rule instead of repeating it:
///
/// 1. **Re-planning** (row count changing mid-task) — incoming rows that do not
///    match a locked row are never appended. They are folded into the step whose
///    goal they are closest to; genuinely unrelated wording is still folded
///    (reported) rather than growing the card.
/// 2. **Silent row loss** — a payload that mentions only part of the plan can
///    never delete the unmentioned rows; they keep their existing status.
/// 3. **Bulk close-out** ("forgetting to update, then marking them all done") —
///    a single call may not close out two or more still-open rows. The card has
///    to track what is actually happening, so the call is rejected and the open
///    rows stay open.
///
/// Returns the reconciled plan plus an optional note for the tool result.
pub fn reconcile_plan(existing: &[Value], incoming: &[Value]) -> (Vec<Value>, Option<String>) {
    if existing.is_empty() {
        return (incoming.to_vec(), None);
    }
    if incoming.is_empty() {
        return (existing.to_vec(), None);
    }

    let open_titles: Vec<String> = existing
        .iter()
        .filter(|s| !is_terminal_status(s["status"].as_str().unwrap_or("pending")))
        .filter_map(|s| s["title"].as_str().map(str::to_string))
        .collect();

    // (3) Bulk close-out guard — the "forgot to update all session, then marked
    // everything done at the end" pattern. When the card still has several open
    // rows AND this single call would close two or more of them, the card was
    // clearly not tracking the work: reject the call so those rows stay open and
    // the completion guard keeps the turn honest.
    let closing_open = incoming
        .iter()
        .filter(|inc| is_terminal_status(inc["status"].as_str().unwrap_or("")))
        .filter(|inc| {
            let title = inc["title"].as_str().unwrap_or("");
            existing
                .iter()
                .position(|ex| titles_match(ex["title"].as_str().unwrap_or(""), title))
                .or_else(|| closest_step_index(title, existing))
                .map(|idx| !is_terminal_status(existing[idx]["status"].as_str().unwrap_or("pending")))
                .unwrap_or(false)
        })
        .count();
    if open_titles.len() >= 2 && closing_open >= 2 {
        return (
            existing.to_vec(),
            Some(format!(
                "Bulk close-out rejected: {} steps are still open ({}) and one call may not mark {} of them finished. Update the card as each stage actually completes — flip one row `done` and the next `in_progress` per call — so the table stays in sync with what you are doing.",
                open_titles.len(),
                open_titles.join(", "),
                closing_open
            )),
        );
    }

    let mut rows = existing.to_vec();
    let mut folded: Vec<String> = Vec::new();
    let mut changed = false;
    // Rows this payload explicitly (re)declared `in_progress` — an explicit flip
    // beats a row that was merely left active from a previous call.
    let mut explicitly_active: Vec<usize> = Vec::new();
    // v5.2.3: first claim wins. If two incoming rows resolve to the same
    // locked row (legitimately similar wording, or a fuzzy-match collision),
    // only the FIRST payload row may write it — a second write would clobber
    // the first row's status and make the card oscillate between turns.
    let mut claimed: Vec<usize> = Vec::new();

    for inc in incoming {
        let title = inc["title"].as_str().unwrap_or("");
        let st = inc["status"].as_str().unwrap_or("pending");
        // (2) A row the plan does not contain is never appended: it is folded into
        // the locked row whose goal it is closest to, and that row's status is
        // updated. Genuinely unrelated wording (no shared vocabulary) is reported
        // and otherwise ignored — the card stays the size it was declared at.
        let idx = match rows.iter().position(|ex| {
            titles_match(ex["title"].as_str().unwrap_or(""), title)
        }) {
            Some(i) => Some(i),
            None => closest_step_index(title, &rows).or_else(|| {
                folded.push(title.to_string());
                None
            }),
        };
        if let Some(i) = idx {
            if claimed.contains(&i) {
                continue; // row already written by an earlier payload row
            }
            claimed.push(i);
            // v5.2.3: terminal statuses are MONOTONIC. A stale full-card
            // payload (the model resends the whole plan from memory and can
            // carry an outdated status for an already-finished row) must
            // never demote a done/failed/skipped row back to pending or
            // in_progress — that backwards flip is what made the visible
            // card oscillate across turns. Non-terminal updates still apply
            // freely (pending <-> in_progress), and skipped -> done is the
            // one permitted promotion.
            let existing_st = rows[i]["status"].as_str().unwrap_or("pending");
            if is_terminal_status(existing_st) && !is_terminal_status(st) && !(existing_st == "skipped" && st == "done") {
                continue;
            }
            // Titles are locked: a reworded label updates the status only.
            if rows[i]["status"].as_str() != Some(st) {
                changed = true;
            }
            rows[i]["status"] = json!(st);
            if st == "in_progress" {
                explicitly_active.push(i);
            }
        }
    }

    // Exactly one active row. An explicitly declared `in_progress` in this
    // payload wins over rows that were already active; otherwise the most
    // recently declared row wins (plan order tracks work order).
    let active: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, s)| s["status"].as_str() == Some("in_progress"))
        .map(|(i, _)| i)
        .collect();
    if let Some(&keep) = explicitly_active.iter().rev().find(|i| active.contains(i)) {
        for idx in active.iter().copied().filter(|i| *i != keep) {
            rows[idx]["status"] = json!(if idx < keep { "done" } else { "pending" });
        }
    } else if let Some(&last) = active.last() {
        for idx in active.iter().take(active.len().saturating_sub(1)) {
            rows[*idx]["status"] = json!(if *idx < last { "done" } else { "pending" });
        }
    }

    let mut notes: Vec<String> = Vec::new();
    if !folded.is_empty() {
        notes.push(format!(
            "Plan is locked at {} rows — the row set never changes. Unfamiliar work was folded into the closest existing step; report anything that fits no step in prose instead: {}.",
            rows.len(),
            folded.join("; ")
        ));
    }
    if !changed && !open_titles.is_empty() {
        notes.push(format!(
            "No status changed and {} step(s) are still open ({}). Mark the stage you just finished `done` and the one you are starting `in_progress`.",
            open_titles.len(),
            open_titles.join(", ")
        ));
    }

    let note = if notes.is_empty() { None } else { Some(notes.join(" ")) };
    (rows, note)
}

pub fn finalize_steps(steps: &[Value], final_status: &str) -> Vec<Value> {
    if steps.is_empty() {
        return Vec::new();
    }
    let replacement = match final_status {
        "cancelled" => "cancelled",
        "error" => "failed",
        _ => "done",
    };
    steps
        .iter()
        .map(|s| {
            let title = s.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let mut st = s.get("status").and_then(|v| v.as_str()).unwrap_or("pending");
            if st == "in_progress" {
                st = replacement;
            }
            json!({"title": title, "status": st})
        })
        .collect()
}

/// Human-readable rendering of the persisted plan for the `get_steps` tool
/// result. Includes a summary line the model can quote verbatim.
pub fn format_plan_status(steps: &[Value]) -> String {
    if steps.is_empty() {
        return "No plan has been declared for this conversation yet. Call `update_steps` first when starting multi-stage work.".to_string();
    }
    let total = steps.len();
    let done = steps.iter().filter(|s| s["status"].as_str() == Some("done")).count();
    let open = steps
        .iter()
        .filter(|s| !is_complete_step_status(s["status"].as_str().unwrap_or("")))
        .count();
    let mut lines = vec![format!(
        "Persisted plan for this conversation — {done}/{total} steps done, {open} still open (authoritative state from the database):"
    )];
    for (i, s) in steps.iter().enumerate() {
        let title = s["title"].as_str().unwrap_or("");
        let st = s["status"].as_str().unwrap_or("pending");
        let icon = match st {
            "done" => "[x]",
            "in_progress" => "[>]",
            "failed" => "[!]",
            "skipped" | "cancelled" => "[-]",
            _ => "[ ]",
        };
        lines.push(format!("{}. {} {icon} {st}", i + 1, title));
    }
    lines.push("This card is persisted and locked: only `status` values may change via `update_steps`; rows are never added, removed, renamed, or reordered.".to_string());
    lines.join("\n")
}

/// Shell-quote a single argument safely for `/bin/bash`.
pub fn sh_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    if s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

pub fn wrap_host_command(cmd: &str, workdir: &str) -> String {
    if !host_exec_available() {
        return cmd.to_string();
    }
    let default_ws = get_default_workspace();
    let cwd = if workdir.trim().is_empty() {
        default_ws.as_str()
    } else {
        workdir.trim()
    };
    let inner = format!(
        "cd {} 2>/dev/null || cd {}; {cmd}",
        sh_quote(cwd),
        sh_quote(&default_ws)
    );
    let host_user = get_host_user();
    let ns_exec = if !host_user.is_empty() {
        format!(
            "nsenter --target 1 --mount --uts --ipc --net --pid -- su -s /bin/bash {} -c {}",
            sh_quote(&host_user),
            sh_quote(&inner)
        )
    } else {
        format!(
            "nsenter --target 1 --mount --uts --ipc --net --pid -- /bin/bash -c {}",
            sh_quote(&inner)
        )
    };
    format!(
        "if nsenter --target 1 --mount --uts --ipc --net --pid -- true 2>/dev/null; then {ns_exec}; else /bin/bash -c {}; fi",
        sh_quote(&inner)
    )
}

pub struct PersistentTerm {
    pub child: Child,
    pub stdin: ChildStdin,
    pub output_buf: Arc<Mutex<String>>,
    pub last_cwd: String,
    pub created_at: Instant,
}

#[derive(Clone, Default)]
pub struct ShellPool {
    terms: Arc<Mutex<HashMap<String, PersistentTerm>>>,
    bg_tasks: Arc<Mutex<HashMap<String, Arc<Mutex<BgCmdState>>>>>,
}

pub struct BgCmdState {
    pub command: String,
    pub done: bool,
    pub exit_code: Option<i32>,
    pub output: String,
    pub stdin: Option<ChildStdin>,
    pub pid: Option<u32>,
}

impl ShellPool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn kill_term(&self, tid: &str) {
        if let Some(mut t) = self.terms.lock().unwrap().remove(tid) {
            let _ = t.child.kill();
            let _ = t.child.wait();
        }
    }

    pub fn run_command(
        &self,
        args: &Value,
        workspace: &str,
        default_persistent_id: Option<&str>,
    ) -> (String, Option<String>) {
        let cmd = args
            .get("CommandLine")
            .or_else(|| args.get("command"))
            .or_else(|| args.get("cmd"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if cmd.is_empty() {
            return ("Error: CommandLine is required.".to_string(), None);
        }
        let cwd = args
            .get("Cwd")
            .or_else(|| args.get("cwd"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(workspace);
        let wait_ms = args
            .get("WaitMsBeforeAsync")
            .or_else(|| args.get("wait_ms"))
            .and_then(|v| v.as_u64())
            .unwrap_or(45_000)
            .clamp(200, 180_000);
        let req_tid = args
            .get("RequestedTerminalID")
            .or_else(|| args.get("terminal_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let run_persistent = args
            .get("RunPersistent")
            .or_else(|| args.get("run_persistent"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || req_tid.is_some();

        if run_persistent {
            let tid = req_tid
                .or(default_persistent_id)
                .map(|s| s.to_string())
                .unwrap_or_else(|| Uuid::new_v4().simple().to_string()[..10].to_string());
            let out = self.exec_persistent(&tid, cmd, cwd, wait_ms);
            return (out, Some(tid));
        }

        let wrapped = wrap_host_command(cmd, cwd);
        let mut child = match Command::new("/bin/bash")
            .arg("-lc")
            .arg(&wrapped)
            .current_dir(Path::new(cwd))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => return (format!("Error starting command: {e}"), None),
        };

        let bg_id = Uuid::new_v4().simple().to_string()[..10].to_string();
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let state = Arc::new(Mutex::new(BgCmdState {
            command: cmd.to_string(),
            done: false,
            exit_code: None,
            output: String::new(),
            stdin,
            pid: Some(pid),
        }));
        self.bg_tasks.lock().unwrap().insert(bg_id.clone(), state.clone());

        if let Some(out) = stdout {
            let st = state.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::new(out);
                let mut line = String::new();
                while let Ok(n) = r.read_line(&mut line) {
                    if n == 0 {
                        break;
                    }
                    let mut guard = st.lock().unwrap();
                    if guard.output.len() < 120_000 {
                        guard.output.push_str(&line);
                    }
                    line.clear();
                }
            });
        }
        if let Some(err) = stderr {
            let st = state.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::new(err);
                let mut line = String::new();
                while let Ok(n) = r.read_line(&mut line) {
                    if n == 0 {
                        break;
                    }
                    let mut guard = st.lock().unwrap();
                    if guard.output.len() < 120_000 {
                        guard.output.push_str(&line);
                    }
                    line.clear();
                }
            });
        }

        let st_wait = state.clone();
        std::thread::spawn(move || {
            let exit = child.wait().ok().and_then(|s| s.code());
            std::thread::sleep(Duration::from_millis(30));
            let mut guard = st_wait.lock().unwrap();
            guard.done = true;
            guard.exit_code = exit;
            guard.stdin = None;
        });

        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            {
                let guard = state.lock().unwrap();
                if guard.done {
                    let code = guard.exit_code.unwrap_or(-1);
                    let mut text = format!("Command exited with status {code}.\n");
                    if !guard.output.is_empty() {
                        text.push_str(&truncate_chars(&guard.output, 32_000));
                    } else {
                        text.push_str("(no output)");
                    }
                    return (text, None);
                }
            }
            if Instant::now() >= deadline {
                let guard = state.lock().unwrap();
                let preview = truncate_chars(&guard.output, 16_000);
                return (
                    format!(
                        "Command still running in background (CommandId: {bg_id}). Use `command_status` to check progress.\nOutput so far:\n{preview}"
                    ),
                    None,
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn exec_persistent(&self, tid: &str, cmd: &str, cwd: &str, wait_ms: u64) -> String {
        {
            let mut pool = self.terms.lock().unwrap();
            let needs_spawn = pool
                .get_mut(tid)
                .map(|t| t.child.try_wait().ok().flatten().is_some())
                .unwrap_or(true);
            if needs_spawn {
                let shell_cmd = wrap_host_command("exec /bin/bash -i", cwd);
                if let Ok(mut child) = Command::new("/bin/bash")
                    .arg("-c")
                    .arg(&shell_cmd)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                {
                    if let (Some(stdin), Some(stdout), Some(stderr)) =
                        (child.stdin.take(), child.stdout.take(), child.stderr.take())
                    {
                        let buf = Arc::new(Mutex::new(String::new()));
                        for reader_src in [Box::new(stdout) as Box<dyn std::io::Read + Send>, Box::new(stderr)] {
                            let b = buf.clone();
                            std::thread::spawn(move || {
                                let mut r = BufReader::new(reader_src);
                                let mut line = String::new();
                                while let Ok(n) = r.read_line(&mut line) {
                                    if n == 0 {
                                        break;
                                    }
                                    let mut g = b.lock().unwrap();
                                    if g.len() < 120_000 {
                                        g.push_str(&line);
                                    }
                                    line.clear();
                                }
                            });
                        }
                        pool.insert(
                            tid.to_string(),
                            PersistentTerm {
                                child,
                                stdin,
                                output_buf: buf,
                                last_cwd: cwd.to_string(),
                                created_at: Instant::now(),
                            },
                        );
                    }
                }
            }
        }

        let marker = format!("__AGY_DONE_{}__", Uuid::new_v4().simple());
        let output_buf = {
            let mut pool = self.terms.lock().unwrap();
            let Some(term) = pool.get_mut(tid) else {
                return format!("Error: failed to start persistent terminal {tid}");
            };
            term.output_buf.lock().unwrap().clear();
            let script = format!("{cmd}\necho {marker}:$?\n");
            if let Err(e) = term.stdin.write_all(script.as_bytes()).and_then(|_| term.stdin.flush()) {
                return format!("Error writing to persistent terminal {tid}: {e}");
            }
            term.output_buf.clone()
        };

        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            {
                let text = output_buf.lock().unwrap();
                if let Some(pos) = text.find(&marker) {
                    let body = text[..pos].trim_end();
                    let after = &text[pos + marker.len()..];
                    let code = after
                        .trim_start_matches(':')
                        .lines()
                        .next()
                        .and_then(|s| s.trim().parse::<i32>().ok())
                        .unwrap_or(0);
                    return format!(
                        "TerminalID: {tid}\nExit code: {code}\n{}",
                        truncate_chars(body, 32_000)
                    );
                }
            }
            if Instant::now() >= deadline {
                let text = output_buf.lock().unwrap();
                return format!(
                    "TerminalID: {tid} (still running after {wait_ms}ms)\n{}",
                    truncate_chars(&text, 16_000)
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn command_status(&self, args: &Value) -> String {
        let id = args
            .get("CommandId")
            .or_else(|| args.get("command_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let Some(state) = self.bg_tasks.lock().unwrap().get(id).cloned() else {
            return format!("Error: unknown CommandId '{id}'");
        };
        let wait_secs = args
            .get("WaitDurationSeconds")
            .and_then(|v| v.as_u64())
            .unwrap_or(15)
            .min(120);
        if wait_secs > 0 {
            let deadline = Instant::now() + Duration::from_secs(wait_secs);
            while Instant::now() < deadline {
                if state.lock().unwrap().done {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let g = state.lock().unwrap();
        let st = if g.done { "done" } else { "running" };
        let tail = truncate_chars(&g.output, 24_000);
        format!(
            "CommandId: {id}\nStatus: {st}\nExitCode: {}\nOutput:\n{tail}",
            g.exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "running".to_string())
        )
    }

    pub fn send_command_input(&self, args: &Value) -> String {
        let id = args
            .get("CommandId")
            .or_else(|| args.get("command_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let Some(state) = self.bg_tasks.lock().unwrap().get(id).cloned() else {
            return format!("Error: unknown CommandId '{id}'");
        };
        let terminate = args
            .get("Terminate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let mut g = state.lock().unwrap();
        if terminate {
            if let Some(pid) = g.pid {
                let _ = Command::new("kill").arg("-TERM").arg(pid.to_string()).status();
            }
            return format!("Sent SIGTERM to command {id}.");
        }
        let input = args.get("Input").and_then(|v| v.as_str()).unwrap_or("");
        if let Some(stdin) = g.stdin.as_mut() {
            if let Err(e) = stdin.write_all(input.as_bytes()).and_then(|_| stdin.flush()) {
                return format!("Error sending input: {e}");
            }
            return format!("Sent {} bytes to command {id}.", input.len());
        }
        format!(
            "Command {id} stdin is closed."
        )
    }

    pub fn bg_status_snapshot(&self, id: &str) -> Option<(bool, Option<i32>, String)> {
        let state = self.bg_tasks.lock().unwrap().get(id).cloned()?;
        let g = state.lock().unwrap();
        Some((g.done, g.exit_code, truncate_chars(&g.output, 24_000)))
    }

    pub fn terminate_bg(&self, id: &str) {
        if let Some(state) = self.bg_tasks.lock().unwrap().get(id).cloned() {
            let g = state.lock().unwrap();
            if !g.done {
                if let Some(pid) = g.pid {
                    let _ = Command::new("kill").arg("-TERM").arg(pid.to_string()).status();
                }
            }
        }
    }
}

pub fn builtin_tool_schemas(
    read_only: bool,
    enable_subagents: bool,
    mcp_tools: &[crate::mcp::McpToolSpec],
) -> Vec<Value> {
    let mut tools = vec![
        fn_schema(
            "read_file",
            "Read a slice of lines from a file (up to 800 lines per read). Also accepts alias view_file.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path to read (workspace-relative or absolute)"},
                    "StartLine": {"type": "integer", "description": "1-based start line (default 1)"},
                    "EndLine": {"type": "integer", "description": "1-based inclusive end line (default 400)"}
                },
                "required": ["path"]
            }),
        ),
        fn_schema(
            "list_directory",
            "List immediate entries in a directory sorted with subdirectories first.",
            json!({
                "type": "object",
                "properties": {
                    "DirectoryPath": {"type": "string", "description": "Directory path to list (defaults to workspace root)"}
                }
            }),
        ),
        fn_schema(
            "find_file",
            "Search for files/directories by substring or filename glob under a root path.",
            json!({
                "type": "object",
                "properties": {
                    "SearchDirectory": {"type": "string", "description": "Root directory to search"},
                    "Pattern": {"type": "string", "description": "Filename pattern / substring"}
                },
                "required": ["Pattern"]
            }),
        ),
        fn_schema(
            "search_directory",
            "Grep text or regex across files under a directory.",
            json!({
                "type": "object",
                "properties": {
                    "SearchPath": {"type": "string", "description": "Directory or file path to search"},
                    "Query": {"type": "string", "description": "Search pattern or regex"},
                    "MatchPerLine": {"type": "boolean"}
                },
                "required": ["Query"]
            }),
        ),
        fn_schema(
            "update_steps",
            "Show or update the live task card for all stages of your plan. The plan is PERSISTED to the conversation database and locked once declared: the first call fixes the row set, and every later call may only change `status` values. ALWAYS pass the complete ordered list of ALL rows with their ORIGINAL titles and CURRENT statuses (already `done`, current `in_progress`, remaining `pending`) — never omit, add, rename, reorder, or renumber rows. New discoveries fold into the closest existing row; they never become new rows. Never mark several open rows `done` in one call.",
            json!({
                "type": "object",
                "properties": {
                    "steps": {
                        "type": "array",
                        "description": "The COMPLETE ordered plan array, identical in rows and order to the plan you declared on your first `update_steps` call (every done, in_progress, and upcoming pending step).",
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": {
                                    "type": "string",
                                    "description": "Confident, succinct 3-6 word Title-Case task label naming the exact stage (e.g. 'Run Docker FFmpeg Version', 'Web Server Access Troubleshooting', 'Install Sportarr Docker Container'). Preserve acronyms; no filler or trailing periods. Once declared, a title never changes."
                                },
                                "status": {"type": "string", "enum": ["pending", "in_progress", "done", "skipped", "failed"]}
                            },
                            "required": ["title", "status"]
                        }
                    }
                },
                "required": ["steps"]
            }),
        ),
        fn_schema(
            "get_steps",
            "Read the persisted task-card plan for this conversation from the database: every step, its current status, and the overall progress. Use it whenever you need to recall the authoritative plan state (e.g. after a compaction, resume, or when unsure which stages remain). It never modifies anything.",
            json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        ),
    ];

    if !read_only {
        tools.extend([
            fn_schema(
                "edit_file",
                "Edit an existing file using exact Target -> Replacement text replacement. Prefer small focused edits (1-3 chunks per call) or single Target/Replacement for reliability.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "Target": {"type": "string"},
                        "Replacement": {"type": "string"},
                        "Edits": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "Target": {"type": "string"},
                                    "Replacement": {"type": "string"}
                                },
                                "required": ["Target", "Replacement"]
                            }
                        }
                    },
                    "required": ["path"]
                }),
            ),
            fn_schema(
                "create_file",
                "Create or overwrite a file with Content (creates parent directories automatically).",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "Content": {"type": "string"},
                        "Overwrite": {"type": "boolean"},
                        "Append": {"type": "boolean"}
                    },
                    "required": ["path", "Content"]
                }),
            ),
            fn_schema(
                "delete_file",
                "Delete a file on disk.",
                json!({
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }),
            ),
            fn_schema(
                "run_command",
                "Execute a bash shell command in the workspace or host. Defaults to waiting up to 45s before returning a background CommandId. For long builds/tests, poll `command_status` until Status is `done` before finishing.",
                json!({
                    "type": "object",
                    "properties": {
                        "CommandLine": {"type": "string"},
                        "Cwd": {"type": "string"},
                        "toolSummary": {"type": "string", "description": "Optional brief 2-5 word summary of this command"},
                        "WaitMsBeforeAsync": {"type": "integer", "description": "Milliseconds to wait synchronously (200-180000, default 45000)"},
                        "RunPersistent": {"type": "boolean"},
                        "RequestedTerminalID": {"type": "string"}
                    },
                    "required": ["CommandLine"]
                }),
            ),
            fn_schema(
                "command_status",
                "Check status and wait for output of a background run_command by CommandId. Always wait until Status is `done` for test/build commands.",
                json!({
                    "type": "object",
                    "properties": {
                        "CommandId": {"type": "string"},
                        "WaitDurationSeconds": {"type": "integer", "description": "Seconds to wait for completion (default 15, max 120)"}
                    },
                    "required": ["CommandId"]
                }),
            ),
            fn_schema(
                "send_command_input",
                "Send stdin input or terminate a running background command.",
                json!({
                    "type": "object",
                    "properties": {
                        "CommandId": {"type": "string"},
                        "Input": {"type": "string"},
                        "Terminate": {"type": "boolean"}
                    },
                    "required": ["CommandId"]
                }),
            ),
        ]);
    }

    if enable_subagents {
        tools.push(fn_schema(
            "invoke_subagent",
            "Delegate a self-contained subtask to an autonomous subagent and receive its findings.",
            json!({
                "type": "object",
                "properties": {
                    "Prompt": {"type": "string", "description": "Clear task prompt and what to return"},
                    "Role": {"type": "string", "description": "Confident, succinct 2-5 word Title-Case job role (e.g. 'Docker Config Auditor', 'Server Log Troubleshooter')"},
                    "Model": {"type": "string", "description": "Optional model override"},
                    "Workspace": {"type": "string", "description": "Optional workspace override"},
                    "ReadOnly": {"type": "boolean"}
                },
                "required": ["Prompt", "Role"]
            }),
        ));
    }

    for mt in mcp_tools {
        tools.push(mt.openai_schema.clone());
    }

    tools
}

fn fn_schema(name: &str, desc: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": desc,
            "parameters": parameters
        }
    })
}

pub fn resolve_workspace_path(
    raw: &str,
    workspace: &str,
    allow_outside_reads: bool,
    for_write: bool,
    skills_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Error: path is required.".to_string());
    }
    let p = expand_tilde(trimmed);
    let ws_root = std::fs::canonicalize(workspace).unwrap_or_else(|_| PathBuf::from(workspace));
    let target = if p.is_absolute() { p } else { ws_root.join(p) };
    let resolved = if target.exists() {
        std::fs::canonicalize(&target).map_err(|e| format!("Error resolving path: {e}"))?
    } else if let Some(parent) = target.parent() {
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            canon_parent.join(target.file_name().unwrap_or_default())
        } else {
            target
        }
    } else {
        target
    };

    if !for_write && !allow_outside_reads {
        let mut allowed = vec![ws_root.clone()];
        if let Some(sk_dir) = skills_dir {
            if let Ok(sk) = std::fs::canonicalize(get_shared_skills_dir(sk_dir)) {
                allowed.push(sk);
            }
        }
        if !allowed.iter().any(|root| resolved.starts_with(root)) {
            return Err(format!(
                "Error: path {} is outside the active workspace {}.",
                resolved.display(),
                ws_root.display()
            ));
        }
    }
    Ok(resolved)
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
    let norm = name.to_ascii_lowercase();
    match norm.as_str() {
        "view_file" | "read_file" => {
            let raw = ["path", "file_path", "AbsolutePath", "Path_"]
                .iter()
                .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
                .unwrap_or("");
            let rp = match resolve_workspace_path(raw, workspace, allow_outside_reads, false, db_dir) {
                Ok(p) => p,
                Err(e) => return (e, None),
            };
            if !rp.is_file() {
                return (format!("Error: file not found: {}", rp.display()), None);
            }
            let s_line = args
                .get("StartLine")
                .or_else(|| args.get("start_line"))
                .and_then(|v| v.as_i64())
                .unwrap_or(1)
                .max(1) as usize;
            let mut e_line = args
                .get("EndLine")
                .or_else(|| args.get("end_line"))
                .and_then(|v| v.as_i64())
                .unwrap_or((s_line + 399) as i64) as usize;
            if e_line < s_line {
                e_line = s_line + 399;
            }
            e_line = e_line.min(s_line + 799);

            let Ok(bytes) = std::fs::read(&rp) else {
                return (format!("Error reading {}", rp.display()), None);
            };
            let text = String::from_utf8_lossy(&bytes);
            let mut total = 0usize;
            let mut out = String::new();
            for (idx, line) in text.lines().enumerate() {
                let lineno = idx + 1;
                total = lineno;
                if lineno >= s_line && lineno <= e_line {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&format!("{lineno}: {line}"));
                    if out.len() > 45_000 {
                        out = truncate_chars(&out, 45_000);
                        out.push_str("\n...[truncated]...");
                        break;
                    }
                }
            }
            (
                format!(
                    "Showing lines {}-{} of {total} ({})\n{out}",
                    s_line,
                    e_line.min(total),
                    rp.display()
                ),
                None,
            )
        }
        "list_dir" | "list_directory" => {
            let raw = ["DirectoryPath", "path", "dir_path"]
                .iter()
                .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
                .unwrap_or(workspace);
            let rp = match resolve_workspace_path(raw, workspace, allow_outside_reads, false, db_dir) {
                Ok(p) => p,
                Err(e) => return (e, None),
            };
            if !rp.is_dir() {
                return (format!("Error: not a directory: {}", rp.display()), None);
            }
            let Ok(rd) = std::fs::read_dir(&rp) else {
                return (format!("Error reading directory {}", rp.display()), None);
            };
            let mut entries: Vec<(bool, String, u64)> = Vec::new();
            for entry in rd.flatten() {
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                let name = entry.file_name().to_string_lossy().into_owned();
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                entries.push((!is_dir, name, size));
            }
            entries.sort();
            let mut lines = Vec::new();
            for (is_file, name, size) in entries.iter().take(400) {
                if !is_file {
                    lines.push(format!("{name}/ [dir]"));
                } else {
                    lines.push(format!("{name} ({size} bytes)"));
                }
            }
            (format!("{}\n{}", rp.display(), lines.join("\n")), None)
        }
        "find_by_name" | "find_file" => {
            let raw_dir = ["SearchDirectory", "DirectoryPath", "path"]
                .iter()
                .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
                .unwrap_or(workspace);
            let pat = args
                .get("Pattern")
                .or_else(|| args.get("pattern"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .trim_start_matches('*')
                .trim_end_matches('*')
                .to_ascii_lowercase();
            let rp = match resolve_workspace_path(raw_dir, workspace, allow_outside_reads, false, db_dir) {
                Ok(p) => p,
                Err(e) => return (e, None),
            };
            let mut found = Vec::new();
            for entry in WalkDir::new(&rp)
                .into_iter()
                .filter_entry(|e| {
                    let n = e.file_name().to_string_lossy();
                    !matches!(n.as_ref(), ".git" | "node_modules" | "target" | "__pycache__")
                })
                .flatten()
            {
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if pat.is_empty() || name.contains(&pat) {
                    found.push(entry.path().display().to_string());
                    if found.len() >= 200 {
                        break;
                    }
                }
            }
            if found.is_empty() {
                ("No matching files found.".to_string(), None)
            } else {
                (found.join("\n"), None)
            }
        }
        "grep_search" | "search_directory" => {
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
                return ("Error: Query is required.".to_string(), None);
            }
            let rp = match resolve_workspace_path(raw_dir, workspace, allow_outside_reads, false, db_dir) {
                Ok(p) => p,
                Err(e) => return (e, None),
            };
            let regex = Regex::new(query).ok();
            let mut matches = Vec::new();
            for entry in WalkDir::new(&rp)
                .into_iter()
                .filter_entry(|e| {
                    let n = e.file_name().to_string_lossy();
                    !matches!(n.as_ref(), ".git" | "node_modules" | "target" | "__pycache__")
                })
                .flatten()
            {
                if !entry.file_type().is_file() {
                    continue;
                }
                if entry.metadata().map(|m| m.len()).unwrap_or(0) > 1_000_000 {
                    continue;
                }
                let Ok(bytes) = std::fs::read(entry.path()) else {
                    continue;
                };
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
                ("No matches found.".to_string(), None)
            } else {
                (matches.join("\n"), None)
            }
        }
        "update_steps" => ("Steps updated.".to_string(), None),
        "edit_file" | "replace_file_content" => {
            if read_only {
                return ("Error: read-only mode prevents editing files.".to_string(), None);
            }
            let raw = ["path", "TargetFile", "file_path", "Path", "AbsolutePath"]
                .iter()
                .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
                .unwrap_or("");
            let rp = match resolve_workspace_path(raw, workspace, true, true, db_dir) {
                Ok(p) => p,
                Err(e) => return (e, None),
            };
            let Ok(old) = std::fs::read_to_string(&rp) else {
                return (format!("Error reading {}", rp.display()), None);
            };
            let mut text = old.clone();
            if let (Some(tgt), Some(rep)) = (
                args.get("Target").and_then(|v| v.as_str()),
                args.get("Replacement").and_then(|v| v.as_str()),
            ) {
                if !text.contains(tgt) {
                    return ("Error: Target text not found in file.".to_string(), None);
                }
                text = text.replace(tgt, rep);
            } else if let (Some(tgt), Some(rep)) = (
                args.get("TargetContent").and_then(|v| v.as_str()),
                args.get("ReplacementContent").and_then(|v| v.as_str()),
            ) {
                if !text.contains(tgt) {
                    return ("Error: TargetContent not found in file.".to_string(), None);
                }
                text = text.replacen(tgt, rep, 1);
            } else if let Some(edits) = extract_edits_list(args) {
                for ch in &edits {
                    let tgt = ch
                        .get("Target")
                        .or_else(|| ch.get("TargetContent"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let rep = ch
                        .get("Replacement")
                        .or_else(|| ch.get("ReplacementContent"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if tgt.is_empty() || !text.contains(tgt) {
                        return ("Error: one or more Edit targets were not found.".to_string(), None);
                    }
                    text = text.replacen(tgt, rep, 1);
                }
            } else {
                return ("Error: Target/Replacement or Edits is required.".to_string(), None);
            }
            if let Err(e) = std::fs::write(&rp, &text) {
                return (format!("Error writing {}: {e}", rp.display()), None);
            }
            (format!("Updated {}", rp.display()), None)
        }
        "write_to_file" | "create_file" => {
            if read_only {
                return ("Error: read-only mode prevents writing files.".to_string(), None);
            }
            let raw = ["path", "TargetFile", "file_path", "Path"]
                .iter()
                .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
                .unwrap_or("");
            let rp = match resolve_workspace_path(raw, workspace, true, true, db_dir) {
                Ok(p) => p,
                Err(e) => return (e, None),
            };
            let content = args
                .get("Content")
                .or_else(|| args.get("content"))
                .or_else(|| args.get("CodeContent"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let append = args.get("Append").and_then(|v| v.as_bool()).unwrap_or(false);
            let overwrite = args.get("Overwrite").and_then(|v| v.as_bool()).unwrap_or(true);
            if rp.exists() && !overwrite && !append {
                return (format!("Error: {} already exists and Overwrite is false.", rp.display()), None);
            }
            if let Some(parent) = rp.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let res = if append {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&rp)
                    .and_then(|mut f| f.write_all(content.as_bytes()))
            } else {
                std::fs::write(&rp, content)
            };
            match res {
                Ok(()) => (format!("Wrote {} ({} bytes)", rp.display(), content.len()), None),
                Err(e) => (format!("Error writing {}: {e}", rp.display()), None),
            }
        }
        "delete_file" | "remove_file" => {
            if read_only {
                return ("Error: read-only mode prevents deleting files.".to_string(), None);
            }
            let raw = ["path", "TargetFile", "file_path", "Path"]
                .iter()
                .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
                .unwrap_or("");
            let rp = match resolve_workspace_path(raw, workspace, true, true, db_dir) {
                Ok(p) => p,
                Err(e) => return (e, None),
            };
            match std::fs::remove_file(&rp) {
                Ok(()) => (format!("Deleted {}", rp.display()), None),
                Err(e) => (format!("Error deleting {}: {e}", rp.display()), None),
            }
        }
        "run_command" => {
            if read_only {
                return ("Error: read-only mode disables run_command.".to_string(), None);
            }
            shell_pool.run_command(args, workspace, default_persistent_tid)
        }
        "command_status" => (shell_pool.command_status(args), None),
        "send_command_input" => {
            if read_only {
                return ("Error: read-only mode disables send_command_input.".to_string(), None);
            }
            (shell_pool.send_command_input(args), None)
        }
        _ => (format!("Unknown tool '{name}'"), None),
    }
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}
