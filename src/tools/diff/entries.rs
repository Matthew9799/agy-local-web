//! File snapshots, edit application, structured diff entries, and approval previews.
//! Split 1:1 from `diff.rs` (v5.22.0).

use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use similar::{ChangeTag, TextDiff};

use super::super::path::{extract_raw_path, resolve_workspace_path};

pub const DIFF_SNAPSHOT_MAX_BYTES: usize = 2_097_152;

pub fn read_text_snapshot(path: &Path, max_bytes: usize) -> Option<String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let f = opts.open(path).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    f.take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > max_bytes {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

pub(crate) fn extract_edits_list(args: &Value) -> Option<Vec<Value>> {
    let raw = args
        .get("Edits")
        .or_else(|| args.get("edits"))
        .or_else(|| args.get("ReplacementChunks"))
        .or_else(|| args.get("replacement_chunks"))?;
    match raw {
        Value::Array(a) => Some(a.clone()),
        Value::String(s) => serde_json::from_str::<Vec<Value>>(s.trim()).ok(),
        _ => None,
    }
}

/// Return byte ranges of every block in `haystack` matching `needle` using
/// line-trimmed-end equality (when `ignore_leading` is false) or full
/// trimmed-line equality (when `ignore_leading` is true).
fn find_relaxed_block_matches(
    haystack: &str,
    needle: &str,
    ignore_leading: bool,
) -> Vec<(usize, usize)> {
    let needle_lines: Vec<&str> = needle.split('\n').collect();
    let n_len = needle_lines.len();
    if n_len == 0 || needle_lines.iter().all(|l| l.trim().is_empty()) {
        return Vec::new();
    }
    let norm = |l: &str| -> String {
        let l = l.strip_suffix('\r').unwrap_or(l);
        if ignore_leading {
            l.trim().to_string()
        } else {
            l.trim_end().to_string()
        }
    };
    let want: Vec<String> = needle_lines.iter().map(|l| norm(l)).collect();
    // Collect (byte_start, byte_end_without_eol) for every line in haystack.
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0usize;
    for chunk in haystack.split_inclusive('\n') {
        let end = pos + chunk.len();
        let no_nl = if chunk.ends_with("\r\n") {
            end - 2
        } else if chunk.ends_with('\n') {
            end - 1
        } else {
            end
        };
        spans.push((pos, no_nl));
        pos = end;
    }
    if haystack.is_empty() || spans.len() < n_len {
        return Vec::new();
    }
    let mut out = Vec::new();
    for start_idx in 0..=spans.len() - n_len {
        let ok = (0..n_len).all(|k| {
            let (bs, be) = spans[start_idx + k];
            norm(&haystack[bs..be]) == want[k]
        });
        if ok {
            let bs = spans[start_idx].0;
            let be = spans[start_idx + n_len - 1].1;
            out.push((bs, be));
        }
    }
    out
}

/// Re-indent replacement lines when an indentation-agnostic block match hits,
/// shifting by the difference between the file block's leading whitespace and
/// the requested target's leading whitespace.
fn reindent_replacement(matched_src: &str, target: &str, replacement: &str) -> String {
    let lead = |s: &str| -> String {
        s.lines()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.chars().take_while(|c| c.is_whitespace()).collect())
            .unwrap_or_default()
    };
    let src_lead = lead(matched_src);
    let tgt_lead = lead(target);
    if src_lead == tgt_lead {
        return replacement.to_string();
    }
    replacement
        .split('\n')
        .map(|line| {
            if line.trim().is_empty() {
                line.to_string()
            } else if let Some(rest) = line.strip_prefix(&tgt_lead) {
                format!("{src_lead}{rest}")
            } else {
                format!("{src_lead}{}", line.trim_start())
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Find the closest 1-based line window in `haystack` to guide retry after a
/// missed `edit_file` target (replaces blind "Target text not found").
fn nearest_match_hint(haystack: &str, needle: &str) -> String {
    let hay_lines: Vec<&str> = haystack.lines().collect();
    let needle_tokens: Vec<String> = needle
        .lines()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty())
        .collect();
    if hay_lines.is_empty() || needle_tokens.is_empty() {
        return String::new();
    }
    let anchor_set: std::collections::HashSet<&str> =
        needle_tokens.iter().map(|s| s.as_str()).collect();
    let win = needle_tokens.len().clamp(1, 12);
    let mut best_score = 0usize;
    let mut best_start = 0usize;
    let max_start = hay_lines.len().saturating_sub(1);
    for i in 0..=max_start {
        let end = (i + win).min(hay_lines.len());
        let mut score = 0usize;
        for line in &hay_lines[i..end] {
            let low = line.trim().to_ascii_lowercase();
            if low.is_empty() {
                continue;
            }
            if anchor_set.contains(low.as_str()) {
                score += 4;
            } else if needle_tokens
                .iter()
                .any(|t| t.len() >= 8 && (low.contains(t) || t.contains(&low)))
            {
                score += 2;
            }
        }
        if score > best_score {
            best_score = score;
            best_start = i;
        }
    }
    if best_score < 2 {
        return String::new();
    }
    let show_start = best_start.saturating_sub(1);
    let show_end = (best_start + win + 1)
        .min(hay_lines.len())
        .min(show_start + 8);
    let mut snippet = String::new();
    for (idx, line) in hay_lines[show_start..show_end].iter().enumerate() {
        snippet.push_str(&format!("\n{}: {}", show_start + idx + 1, line));
    }
    format!(
        " Closest match near lines {}-{}:{snippet}",
        show_start + 1,
        show_end
    )
}

fn matching_line_numbers(text: &str, needle: &str) -> Vec<usize> {
    text.match_indices(needle)
        .map(|(byte_idx, _)| text[..byte_idx].bytes().filter(|&b| b == b'\n').count() + 1)
        .collect()
}

fn match_eol(rep: &str, target_uses_crlf: bool) -> String {
    if target_uses_crlf {
        rep.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        rep.to_string()
    }
}

/// Replace `tgt` with `rep` inside `text`. Tries exact match first (requiring a
/// unique match unless `replace_all` is true), then CRLF-normalized match, then
/// unique trailing-whitespace-trimmed match, then unique indentation-agnostic
/// match. Never silently applies an ambiguous match when `replace_all` is false.
fn replace_one_target(
    text: &str,
    tgt: &str,
    rep: &str,
    replace_all: bool,
    label: &str,
) -> Result<(String, usize, bool), String> {
    if tgt.is_empty() {
        return Err(format!("Error: {label} cannot be empty."));
    }
    let text_uses_crlf = text.contains("\r\n");
    if text.contains(tgt) {
        let lines = matching_line_numbers(text, tgt);
        let count = lines.len();
        if replace_all {
            return Ok((text.replace(tgt, rep), count, false));
        }
        if count > 1 {
            let line_list: String = lines
                .iter()
                .take(10)
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let extra = if count > 10 { ", ..." } else { "" };
            return Err(format!(
                "Error: {label} matched {count} occurrences (lines {line_list}{extra}). Include more surrounding context lines to match uniquely, or pass `replace_all: true`."
            ));
        }
        return Ok((text.replacen(tgt, rep, 1), 1, false));
    }
    // 1. CRLF <-> LF normalization.
    let norm_tgt = tgt.replace("\r\n", "\n");
    if text_uses_crlf && !norm_tgt.is_empty() {
        let crlf_tgt = norm_tgt.replace('\n', "\r\n");
        if text.contains(&crlf_tgt) {
            let crlf_rep = match_eol(rep, true);
            let lines = matching_line_numbers(text, &crlf_tgt);
            let count = lines.len();
            if replace_all {
                return Ok((text.replace(&crlf_tgt, &crlf_rep), count, true));
            }
            if count > 1 {
                let line_list: String = lines
                    .iter()
                    .take(10)
                    .map(|l| l.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                let extra = if count > 10 { ", ..." } else { "" };
                return Err(format!(
                    "Error: {label} matched {count} occurrences after CRLF normalization (lines {line_list}{extra}). Include more surrounding context lines to match uniquely, or pass `replace_all: true`."
                ));
            }
            return Ok((text.replacen(&crlf_tgt, &crlf_rep, 1), 1, true));
        }
    }
    // 2. Unique line-trailing-whitespace-trimmed match.
    let tw = find_relaxed_block_matches(text, &norm_tgt, false);
    if tw.len() == 1 {
        let (bs, be) = tw[0];
        let eff_rep = match_eol(rep, text_uses_crlf);
        let mut out = String::with_capacity(text.len() + eff_rep.len());
        out.push_str(&text[..bs]);
        out.push_str(&eff_rep);
        out.push_str(&text[be..]);
        return Ok((out, 1, true));
    }
    // 3. Unique indentation-agnostic match (re-indents replacement cleanly).
    let iw = find_relaxed_block_matches(text, &norm_tgt, true);
    if iw.len() == 1 {
        let (bs, be) = iw[0];
        let adjusted = match_eol(
            &reindent_replacement(&text[bs..be], &norm_tgt, rep),
            text_uses_crlf,
        );
        let mut out = String::with_capacity(text.len() + adjusted.len());
        out.push_str(&text[..bs]);
        out.push_str(&adjusted);
        out.push_str(&text[be..]);
        return Ok((out, 1, true));
    }
    if tw.len() > 1 || iw.len() > 1 {
        let n = if tw.len() > 1 { tw.len() } else { iw.len() };
        return Err(format!(
            "Error: {label} not found verbatim, and relaxed matching found {n} ambiguous matches. Include more surrounding context lines.{}",
            nearest_match_hint(text, &norm_tgt)
        ));
    }
    Err(format!(
        "Error: {label} text not found in file.{}",
        nearest_match_hint(text, &norm_tgt)
    ))
}

fn parse_replace_all(obj: &Value) -> bool {
    obj.get("replace_all")
        .or_else(|| obj.get("ReplaceAll"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Apply `Target`/`Replacement`, `TargetContent`/`ReplacementContent`, or `Edits`/`ReplacementChunks`
/// to `old_text`, returning `(new_text, replacement_count, used_fuzzy_match)`.
pub(crate) fn apply_edits_with_meta(
    old_text: &str,
    args: &Value,
    require_all_edits: bool,
) -> Result<(String, usize, bool), String> {
    let top_replace_all = parse_replace_all(args);
    if let (Some(tgt), Some(rep)) = (
        args.get("Target")
            .or_else(|| args.get("target"))
            .and_then(|v| v.as_str()),
        args.get("Replacement")
            .or_else(|| args.get("replacement"))
            .and_then(|v| v.as_str()),
    ) {
        return replace_one_target(old_text, tgt, rep, top_replace_all, "Target");
    }
    if let (Some(tgt), Some(rep)) = (
        args.get("TargetContent")
            .or_else(|| args.get("target_content"))
            .and_then(|v| v.as_str()),
        args.get("ReplacementContent")
            .or_else(|| args.get("replacement_content"))
            .and_then(|v| v.as_str()),
    ) {
        return replace_one_target(old_text, tgt, rep, top_replace_all, "TargetContent");
    }
    if let Some(chunks) = extract_edits_list(args) {
        let mut candidate = old_text.to_string();
        let mut changed = false;
        let mut total_count = 0usize;
        let mut any_fuzzy = false;
        for (idx, ch) in chunks.iter().enumerate() {
            let tgt = ch
                .get("Target")
                .or_else(|| ch.get("target"))
                .or_else(|| ch.get("TargetContent"))
                .or_else(|| ch.get("target_content"))
                .and_then(|v| v.as_str());
            let rep = ch
                .get("Replacement")
                .or_else(|| ch.get("replacement"))
                .or_else(|| ch.get("ReplacementContent"))
                .or_else(|| ch.get("replacement_content"))
                .and_then(|v| v.as_str());
            let chunk_replace_all = ch
                .get("replace_all")
                .or_else(|| ch.get("ReplaceAll"))
                .and_then(|v| v.as_bool())
                .unwrap_or(top_replace_all);
            if let (Some(t), Some(r)) = (tgt, rep) {
                match replace_one_target(
                    &candidate,
                    t,
                    r,
                    chunk_replace_all,
                    &format!("Edit[{}].Target", idx + 1),
                ) {
                    Ok((next, cnt, fuzzy)) => {
                        candidate = next;
                        total_count += cnt;
                        any_fuzzy |= fuzzy;
                        changed = true;
                    }
                    Err(e) => {
                        if require_all_edits {
                            return Err(e);
                        }
                    }
                }
            } else if require_all_edits {
                return Err(format!(
                    "Error: Edit[{}] is missing Target or Replacement string.",
                    idx + 1
                ));
            }
        }
        if changed {
            return Ok((candidate, total_count, any_fuzzy));
        }
        return Err("Error: one or more Edit targets were not found.".to_string());
    }
    Err("Error: Target/Replacement or Edits is required.".to_string())
}

/// Apply `Target`/`Replacement`, `TargetContent`/`ReplacementContent`, or `Edits`/`ReplacementChunks`
/// to `old_text`. Shared by both live file edits (`require_all_edits = true`) and approval diff
/// previews (`require_all_edits = false`).
pub(crate) fn apply_edits_to_text(
    old_text: &str,
    args: &Value,
    require_all_edits: bool,
) -> Result<String, String> {
    apply_edits_with_meta(old_text, args, require_all_edits).map(|(t, _, _)| t)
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

    if total_added == 0 && total_removed == 0 && status == "modified" {
        return None;
    }

    let ws_canon = std::fs::canonicalize(workspace).unwrap_or_else(|_| PathBuf::from(workspace));
    let rel_path = path
        .strip_prefix(&ws_canon)
        .map(|r| r.display().to_string())
        .unwrap_or_else(|_| path.display().to_string());
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let dir = path
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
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

pub fn compute_approval_diff(tool_name: &str, args: &Value, workspace: &str) -> String {
    compute_approval_diff_inner(tool_name, args, workspace, Some((false, None)))
}

pub fn compute_approval_diff_with_policy(
    tool_name: &str,
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
) -> String {
    compute_approval_diff_inner(
        tool_name,
        args,
        workspace,
        Some((allow_outside_reads, db_dir)),
    )
}

fn compute_approval_diff_inner(
    tool_name: &str,
    args: &Value,
    workspace: &str,
    policy: Option<(bool, Option<&Path>)>,
) -> String {
    let Some(raw_path) = extract_raw_path(args) else {
        return String::new();
    };
    let p = {
        let (allow_outside_reads, db_dir) = policy.unwrap_or((false, None));
        match resolve_workspace_path(raw_path, workspace, allow_outside_reads, true, db_dir) {
            Ok(rp) => rp,
            Err(_) => return String::new(),
        }
    };
    let (old_text, existed) = if std::fs::symlink_metadata(&p)
        .map(|m| m.is_file())
        .unwrap_or(false)
    {
        (read_text_snapshot(&p, 512_000).unwrap_or_default(), true)
    } else {
        (String::new(), false)
    };

    let new_text: Option<String> = if let Some(content) = args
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
        Some(if append {
            format!("{old_text}{content}")
        } else {
            content.to_string()
        })
    } else if let Ok(edited) = apply_edits_to_text(&old_text, args, false) {
        Some(edited)
    } else if tool_name.to_ascii_lowercase().contains("delete")
        || tool_name.to_ascii_lowercase().contains("remove")
    {
        Some(String::new())
    } else {
        None
    };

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_edit_fallbacks_preserve_indentation_and_refuse_ambiguity() {
        let src = "fn demo() {\n    let x = 1;\n    let y = 2;\n}\n";
        let args =
            json!({"Target": "let x = 1;\nlet y = 2;", "Replacement": "let x = 10;\nlet y = 20;"});
        let (out, cnt, fuzzy) = apply_edits_with_meta(src, &args, true).unwrap();
        assert_eq!(cnt, 1);
        assert!(fuzzy);
        assert!(out.contains("    let x = 10;\n    let y = 20;"));

        let crlf_src = "line1\r\nline2\r\nline3\r\n";
        let args_crlf = json!({"Target": "line1\nline2", "Replacement": "a\nb"});
        let (out_c, cnt_c, fuzzy_c) = apply_edits_with_meta(crlf_src, &args_crlf, true).unwrap();
        assert_eq!(cnt_c, 1);
        assert!(fuzzy_c);
        assert_eq!(out_c, "a\r\nb\r\nline3\r\n");

        let dup_src = "fn a() {\n    let z = 1;\n    let w = 2;\n}\nfn b() {\n        let z = 1;\n        let w = 2;\n}\n";
        let dup_args = json!({"Target": "\tlet z = 1;\n\tlet w = 2;", "Replacement": "\tlet z = 9;\n\tlet w = 9;"});
        let err = apply_edits_with_meta(dup_src, &dup_args, true).unwrap_err();
        assert!(err.contains("ambiguous"), "unexpected error: {err}");

        let miss_src = "alpha\nbeta\nfn compute_score(x: i32) -> i32 {\n    x + 1\n}\nomega\n";
        let miss_args = json!({"Target": "fn compute_score(x: i32) -> i32 {\n    x + 999\n}", "Replacement": "ok"});
        let miss_err = apply_edits_with_meta(miss_src, &miss_args, true).unwrap_err();
        assert!(
            miss_err.contains("Closest match near lines"),
            "missing hint: {miss_err}"
        );
        assert!(
            miss_err.contains("compute_score"),
            "missing snippet: {miss_err}"
        );
    }

    #[test]
    fn exact_edit_requires_unique_match_unless_replace_all_and_preserves_crlf() {
        let src = "let a = 1;\nlet b = 2;\nlet a = 1;\n";
        let err = apply_edits_with_meta(
            src,
            &json!({"Target": "let a = 1;", "Replacement": "let a = 9;"}),
            true,
        )
        .unwrap_err();
        assert!(err.contains("matched 2 occurrences"), "got: {err}");
        assert!(err.contains("lines 1, 3"), "got: {err}");

        let (all_out, all_cnt, _) = apply_edits_with_meta(
            src,
            &json!({"Target": "let a = 1;", "Replacement": "let a = 9;", "replace_all": true}),
            true,
        )
        .unwrap();
        assert_eq!(all_cnt, 2);
        assert_eq!(all_out, "let a = 9;\nlet b = 2;\nlet a = 9;\n");

        // Edits array also rejects ambiguous targets unless replace_all: true.
        let arr_err = apply_edits_with_meta(
            src,
            &json!({"Edits": [{"Target": "let a = 1;", "Replacement": "let a = 7;"}]}),
            true,
        )
        .unwrap_err();
        assert!(arr_err.contains("matched 2 occurrences"), "got: {arr_err}");

        // Fuzzy indentation fallback on CRLF file preserves CRLF line endings.
        let crlf_indent = "fn f() {\r\n    let x = 1;\r\n    let y = 2;\r\n}\r\n";
        let (out_crlf, _, used_fuzzy) = apply_edits_with_meta(
            crlf_indent,
            &json!({"Target": "let x = 1;\nlet y = 2;", "Replacement": "let x = 10;\nlet y = 20;"}),
            true,
        )
        .unwrap();
        assert!(used_fuzzy);
        assert_eq!(
            out_crlf,
            "fn f() {\r\n    let x = 10;\r\n    let y = 20;\r\n}\r\n"
        );
    }
}
