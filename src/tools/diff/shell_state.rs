//! Pre/post shell state capture and git helpers. Split 1:1 from `diff.rs` (v5.22.0).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::super::path::{canonicalize_partial_strict, expand_tilde};
use super::entries::{read_text_snapshot, DIFF_SNAPSHOT_MAX_BYTES};
use crate::util::git::run_git_stdout_capped;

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

/// Fast conservative check for strictly read-only shell commands that cannot
/// modify workspace files, avoiding costly `git status --untracked-files=all`
/// and up to 32 MB pre/post file snapshot reads on every inspection command.
fn is_likely_read_only_shell_cmd(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty()
        || trimmed.contains('>')
        || trimmed.contains("&&")
        || trimmed.contains("||")
        || trimmed.contains(';')
        || trimmed.contains('\n')
        || trimmed.contains("`")
        || trimmed.contains("$(")
    {
        return false;
    }
    // Check each pipe stage's leading command token.
    for stage in trimmed.split('|') {
        let mut toks = stage.split_whitespace().peekable();
        // Skip env assignments like FOO=bar
        while let Some(t) = toks.peek() {
            if t.contains('=') && !t.starts_with('-') {
                toks.next();
            } else {
                break;
            }
        }
        let Some(first) = toks.next() else {
            return false;
        };
        let base = first.rsplit('/').next().unwrap_or(first);
        let ok = match base {
            "ls" | "pwd" | "whoami" | "id" | "uname" | "uptime" | "date" | "which" | "type"
            | "env" | "printenv" | "ps" | "df" | "du" | "free" | "stat" | "file" | "wc"
            | "head" | "tail" | "cat" | "nl" | "sort" | "uniq" | "cut" | "tr" | "grep"
            | "egrep" | "fgrep" | "rg" | "fd" | "find" | "jq" | "awk" | "sed" | "echo"
            | "printf" | "true" | "false" | "ss" | "ip" | "hostname" | "nproc" | "lscpu" => {
                !(base == "sed" && stage.contains("-i"))
                    && !(base == "find" && (stage.contains("-delete") || stage.contains("-exec")))
            }
            "git" => {
                // Skip leading git flags like -C dir or --no-pager
                let mut sub = toks.next();
                while let Some(tok) = sub {
                    if tok == "-C" || tok == "-c" || tok == "--git-dir" || tok == "--work-tree" {
                        let _ = toks.next();
                        sub = toks.next();
                    } else if tok.starts_with('-') {
                        sub = toks.next();
                    } else {
                        break;
                    }
                }
                matches!(
                    sub,
                    Some(
                        "status"
                            | "log"
                            | "diff"
                            | "show"
                            | "rev-parse"
                            | "ls-files"
                            | "ls-tree"
                            | "blame"
                            | "describe"
                            | "grep"
                            | "shortlog"
                            | "remote"
                            | "tag"
                            | "branch"
                    )
                ) && !stage.contains(" -d")
                    && !stage.contains(" -D")
                    && !stage.contains(" -f")
                    && !stage.contains(" --delete")
            }
            "docker" | "podman" => {
                matches!(
                    toks.next(),
                    Some("ps" | "images" | "logs" | "inspect" | "stats" | "version" | "info")
                )
            }
            "systemctl" => matches!(
                toks.next(),
                Some("status" | "is-active" | "is-enabled" | "list-units" | "cat" | "show")
            ),
            "journalctl" => true,
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    true
}

/// Capture git repo dirty state and command-referenced file snapshots prior to executing `run_command`.
pub fn capture_pre_shell_state(
    cmd: &str,
    workspace: &str,
    raw_cwd: Option<&str>,
) -> PreShellFileState {
    if workspace.trim().is_empty() || is_likely_read_only_shell_cmd(cmd) {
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
