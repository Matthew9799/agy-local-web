//! File snapshots, shared edit text transformation, structured diff entries, and approval previews.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};
use similar::{ChangeTag, TextDiff};

use super::path::{
    canonicalize_partial_strict, expand_tilde, extract_raw_path, resolve_workspace_path,
};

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

/// Apply `Target`/`Replacement`, `TargetContent`/`ReplacementContent`, or `Edits`/`ReplacementChunks`
/// to `old_text`. Shared by both live file edits (`require_all_edits = true`) and approval diff
/// previews (`require_all_edits = false`).
pub(crate) fn apply_edits_to_text(
    old_text: &str,
    args: &Value,
    require_all_edits: bool,
) -> Result<String, &'static str> {
    if let (Some(tgt), Some(rep)) = (
        args.get("Target")
            .or_else(|| args.get("target"))
            .and_then(|v| v.as_str()),
        args.get("Replacement")
            .or_else(|| args.get("replacement"))
            .and_then(|v| v.as_str()),
    ) {
        if tgt.is_empty() {
            return Err("Error: Target cannot be empty.");
        }
        if !old_text.contains(tgt) {
            return Err("Error: Target text not found in file.");
        }
        return Ok(old_text.replace(tgt, rep));
    }
    if let (Some(tgt), Some(rep)) = (
        args.get("TargetContent")
            .or_else(|| args.get("target_content"))
            .and_then(|v| v.as_str()),
        args.get("ReplacementContent")
            .or_else(|| args.get("replacement_content"))
            .and_then(|v| v.as_str()),
    ) {
        if tgt.is_empty() {
            return Err("Error: TargetContent cannot be empty.");
        }
        if !old_text.contains(tgt) {
            return Err("Error: TargetContent not found in file.");
        }
        return Ok(old_text.replacen(tgt, rep, 1));
    }
    if let Some(chunks) = extract_edits_list(args) {
        let mut candidate = old_text.to_string();
        let mut changed = false;
        for ch in &chunks {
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
            if let (Some(t), Some(r)) = (tgt, rep) {
                if t.is_empty() || !candidate.contains(t) {
                    if require_all_edits {
                        return Err("Error: one or more Edit targets were not found.");
                    }
                    continue;
                }
                candidate = candidate.replacen(t, r, 1);
                changed = true;
            } else if require_all_edits {
                return Err("Error: one or more Edit targets were not found.");
            }
        }
        if changed {
            return Ok(candidate);
        }
        return Err("Error: one or more Edit targets were not found.");
    }
    Err("Error: Target/Replacement or Edits is required.")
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

#[derive(Clone, Default)]
pub struct PreShellRepoState {
    pub root: PathBuf,
    pub pre_dirty: HashMap<PathBuf, Option<String>>,
}

#[derive(Clone, Default)]
pub struct PreShellFileState {
    pub ws_root: PathBuf,
    pub repos: Vec<PreShellRepoState>,
    pub explicit_paths: HashMap<PathBuf, Option<String>>,
}

fn split_shell_tokens(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' {
                if let Some(nx) = chars.next() {
                    cur.push(nx);
                }
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '\\' => {
                if let Some(nx) = chars.next() {
                    cur.push(nx);
                }
            }
            c if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '>' | '<' | '(' | ')') => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn safe_git_command(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.env_clear();
    for var in ["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR", "TZ"] {
        if let Ok(val) = std::env::var(var) {
            c.env(var, val);
        }
    }
    c.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.pager=cat",
            "-c",
            "protocol.allow=never",
            "-c",
            "diff.external=",
            "--no-optional-locks",
            "-C",
        ])
        .arg(dir);
    c
}

fn run_git_stdout_capped(dir: &Path, args: &[&str], max_bytes: usize) -> Option<Vec<u8>> {
    let mut child = safe_git_command(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let mut bytes = Vec::new();
    let read_res = stdout.take((max_bytes + 1) as u64).read_to_end(&mut bytes);
    if read_res.is_err() || bytes.len() > max_bytes {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let status = child.wait().ok()?;
    if !status.success() {
        return None;
    }
    Some(bytes)
}

fn git_repo_root(dir: &Path) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    let stdout = run_git_stdout_capped(dir, &["rev-parse", "--show-toplevel"], 8192)?;
    let raw = String::from_utf8_lossy(&stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let root = canonicalize_partial_strict(Path::new(&raw)).unwrap_or_else(|_| PathBuf::from(&raw));
    let home = std::env::var("HOME").ok().map(PathBuf::from);
    if root == Path::new("/") || home.as_deref() == Some(root.as_path()) {
        return None;
    }
    Some(root)
}

fn git_porcelain_paths(repo_root: &Path) -> Vec<(String, String)> {
    const MAX_PORCELAIN_BYTES: usize = 2 * 1024 * 1024;
    let Some(stdout) = run_git_stdout_capped(
        repo_root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        MAX_PORCELAIN_BYTES,
    ) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    let mut parts = stdout.split(|&b| b == 0);
    while let Some(raw) = parts.next() {
        if raw.len() < 4 {
            continue;
        }
        let xy = String::from_utf8_lossy(&raw[..2]).into_owned();
        let rel = String::from_utf8_lossy(&raw[3..]).into_owned();
        let first_x = xy.as_bytes()[0];
        let second_y = xy.as_bytes()[1];
        if matches!(first_x, b'R' | b'C') || matches!(second_y, b'R' | b'C') {
            if let Some(orig) = parts.next() {
                let orig_rel = String::from_utf8_lossy(orig).into_owned();
                if !orig_rel.is_empty() {
                    entries.push((xy.clone(), orig_rel));
                }
            }
        }
        if !rel.is_empty() {
            entries.push((xy, rel));
        }
    }
    entries
}

fn git_show_head(repo_root: &Path, rel_path: &str) -> Option<String> {
    let spec = format!("HEAD:{rel_path}");
    let bytes = run_git_stdout_capped(
        repo_root,
        &["show", "--no-ext-diff", "--no-textconv", &spec],
        DIFF_SNAPSHOT_MAX_BYTES,
    )?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn resolve_cmd_token(raw: &str, base: &Path) -> PathBuf {
    let exp = expand_tilde(raw.trim());
    let joined = if exp.is_absolute() {
        exp
    } else {
        base.join(exp)
    };
    canonicalize_partial_strict(&joined).unwrap_or(joined)
}

/// Capture git repo dirty state and command-referenced file snapshots prior to executing `run_command`.
pub fn capture_pre_shell_state(
    cmd: &str,
    workspace: &str,
    raw_cwd: Option<&str>,
) -> PreShellFileState {
    if workspace.trim().is_empty() {
        return PreShellFileState::default();
    }
    let base_ws = expand_tilde(workspace.trim());
    let ws_root = canonicalize_partial_strict(&base_ws).unwrap_or_else(|_| base_ws.clone());
    let eff_cwd = raw_cwd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|c| resolve_cmd_token(c, &ws_root))
        .filter(|p| p.starts_with(&ws_root))
        .unwrap_or_else(|| ws_root.clone());

    let tokens = split_shell_tokens(cmd);
    let mut cur_dirs = vec![eff_cwd.clone()];
    let mut candidate_dirs = vec![eff_cwd.clone()];
    let mut explicit_candidates: HashSet<PathBuf> = HashSet::new();

    for (idx, tok) in tokens.iter().enumerate() {
        let t = tok.trim();
        if t.is_empty() || t.starts_with("http://") || t.starts_with("https://") {
            continue;
        }
        if (t == "cd" || t == "-C") && idx + 1 < tokens.len() {
            let next_dir = resolve_cmd_token(&tokens[idx + 1], &eff_cwd);
            if next_dir.starts_with(&ws_root) && next_dir.is_dir() {
                if !cur_dirs.contains(&next_dir) {
                    cur_dirs.push(next_dir.clone());
                }
                if !candidate_dirs.contains(&next_dir) {
                    candidate_dirs.push(next_dir);
                }
            }
            continue;
        }
        if t.starts_with('-') && !t.contains('/') {
            continue;
        }
        let looks_like_path = t.contains('/')
            || t.starts_with('~')
            || t.contains('.')
            || matches!(
                t,
                "Dockerfile"
                    | "Makefile"
                    | "Cargo.toml"
                    | "Cargo.lock"
                    | "package.json"
                    | ".gitignore"
            );
        if !looks_like_path {
            continue;
        }
        for base in &cur_dirs {
            let resolved = resolve_cmd_token(t, base);
            if !resolved.starts_with(&ws_root) {
                continue;
            }
            if resolved.is_dir() {
                if candidate_dirs.len() < 8 && !candidate_dirs.contains(&resolved) {
                    candidate_dirs.push(resolved);
                }
            } else {
                if let Some(parent) = resolved.parent() {
                    if parent.starts_with(&ws_root)
                        && parent.is_dir()
                        && candidate_dirs.len() < 8
                        && !candidate_dirs.contains(&parent.to_path_buf())
                    {
                        candidate_dirs.push(parent.to_path_buf());
                    }
                }
                if explicit_candidates.len() < 64 {
                    explicit_candidates.insert(resolved);
                }
            }
        }
    }

    let mut seen_roots = HashSet::new();
    let mut repos = Vec::new();
    const TOTAL_SNAPSHOT_BUDGET_BYTES: usize = 32 * 1024 * 1024;
    let mut total_bytes: usize = 0;
    for dir in candidate_dirs {
        if repos.len() >= 4 || total_bytes >= TOTAL_SNAPSHOT_BUDGET_BYTES {
            break;
        }
        if let Some(root) = git_repo_root(&dir) {
            if !root.starts_with(&ws_root) {
                continue;
            }
            if seen_roots.insert(root.clone()) {
                let mut pre_dirty = HashMap::new();
                for (_xy, rel) in git_porcelain_paths(&root).into_iter().take(200) {
                    if total_bytes >= TOTAL_SNAPSHOT_BUDGET_BYTES {
                        break;
                    }
                    let abs = canonicalize_partial_strict(&root.join(&rel))
                        .unwrap_or_else(|_| root.join(&rel));
                    if !abs.starts_with(&ws_root) {
                        continue;
                    }
                    let rem = TOTAL_SNAPSHOT_BUDGET_BYTES.saturating_sub(total_bytes);
                    let snap = read_text_snapshot(&abs, DIFF_SNAPSHOT_MAX_BYTES.min(rem));
                    if let Some(ref s) = snap {
                        total_bytes = total_bytes.saturating_add(s.len());
                    }
                    pre_dirty.insert(abs.clone(), snap);
                }
                repos.push(PreShellRepoState { root, pre_dirty });
            }
        }
    }

    let mut explicit_paths = HashMap::new();
    for p in explicit_candidates {
        if total_bytes >= TOTAL_SNAPSHOT_BUDGET_BYTES {
            break;
        }
        let rem = TOTAL_SNAPSHOT_BUDGET_BYTES.saturating_sub(total_bytes);
        let snap = read_text_snapshot(&p, DIFF_SNAPSHOT_MAX_BYTES.min(rem));
        if let Some(ref s) = snap {
            total_bytes = total_bytes.saturating_add(s.len());
        }
        explicit_paths.insert(p.clone(), snap);
    }

    PreShellFileState {
        ws_root,
        repos,
        explicit_paths,
    }
}

/// Compare post-command workspace/git state against `PreShellFileState` and return
/// `(abs_path, before_snapshot)` pairs for files created, modified, or deleted by the command.
pub fn collect_post_shell_changes(pre: &PreShellFileState) -> Vec<(String, Option<String>)> {
    let mut changed = Vec::new();
    let mut seen_paths = HashSet::new();

    for repo in &pre.repos {
        let mut visited_dirty = HashSet::new();
        for (xy, rel) in git_porcelain_paths(&repo.root).into_iter().take(300) {
            let abs = canonicalize_partial_strict(&repo.root.join(&rel))
                .unwrap_or_else(|_| repo.root.join(&rel));
            if !pre.ws_root.as_os_str().is_empty() && !abs.starts_with(&pre.ws_root) {
                continue;
            }
            visited_dirty.insert(abs.clone());
            let before = if let Some(prev) = repo.pre_dirty.get(&abs) {
                prev.clone()
            } else if xy == "??" {
                None
            } else {
                git_show_head(&repo.root, &rel)
            };
            let after = read_text_snapshot(&abs, DIFF_SNAPSHOT_MAX_BYTES);
            if before != after {
                let key = abs.display().to_string();
                if seen_paths.insert(key.clone()) {
                    changed.push((key, before));
                }
            }
        }
        for (abs, before) in &repo.pre_dirty {
            if visited_dirty.contains(abs) {
                continue;
            }
            let after = read_text_snapshot(abs, DIFF_SNAPSHOT_MAX_BYTES);
            if before != &after {
                let key = abs.display().to_string();
                if seen_paths.insert(key.clone()) {
                    changed.push((key, before.clone()));
                }
            }
        }
    }

    for (abs, before) in &pre.explicit_paths {
        let key = abs.display().to_string();
        if seen_paths.contains(&key) {
            continue;
        }
        let after = read_text_snapshot(abs, DIFF_SNAPSHOT_MAX_BYTES);
        if before != &after && seen_paths.insert(key.clone()) {
            changed.push((key, before.clone()));
        }
    }

    changed
}

#[cfg(test)]
mod tests {
    use super::safe_git_command;
    use std::path::Path;

    #[test]
    fn safe_git_command_hardens_env_and_args() {
        let cmd = safe_git_command(Path::new("/tmp"));
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|a| a == "core.fsmonitor=false"));
        assert!(args.iter().any(|a| a == "core.hooksPath=/dev/null"));
        assert!(args.iter().any(|a| a == "protocol.allow=never"));
        assert!(args.iter().any(|a| a == "diff.external="));
        assert!(args.iter().any(|a| a == "--no-optional-locks"));
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(envs
            .iter()
            .any(|(k, v)| k == "GIT_CONFIG_NOSYSTEM" && v.as_deref() == Some("1")));
        assert!(envs
            .iter()
            .any(|(k, v)| k == "GIT_CONFIG_GLOBAL" && v.as_deref() == Some("/dev/null")));
        assert!(envs
            .iter()
            .any(|(k, v)| k == "GIT_TERMINAL_PROMPT" && v.as_deref() == Some("0")));
    }
}
