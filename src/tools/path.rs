//! Tool argument path extraction and workspace-confined path resolution.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::skills::get_shared_skills_dir;

const PATH_ARG_KEYS: &[&str] = &[
    "path",
    "Path",
    "TargetFile",
    "TargetPath",
    "file_path",
    "filepath",
    "AbsolutePath",
    "FilePath",
    "file",
    "filename",
    "Path_",
];

pub(crate) fn extract_raw_path(args: &Value) -> Option<&str> {
    PATH_ARG_KEYS.iter().find_map(|k| {
        args.get(*k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
}

pub(crate) fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" || raw.starts_with("~/") {
        if let Ok(home) = std::env::var("HOME") {
            let rest = raw.strip_prefix("~/").unwrap_or("");
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

#[derive(Clone)]
enum PathSeg {
    Root,
    Prefix(OsString),
    Cur,
    Parent,
    Normal(OsString),
}

fn path_to_segs(path: &Path) -> Vec<PathSeg> {
    path.components()
        .map(|c| match c {
            Component::RootDir => PathSeg::Root,
            Component::Prefix(p) => PathSeg::Prefix(p.as_os_str().to_os_string()),
            Component::CurDir => PathSeg::Cur,
            Component::ParentDir => PathSeg::Parent,
            Component::Normal(s) => PathSeg::Normal(s.to_os_string()),
        })
        .collect()
}

/// Strictly resolve existing components and any symlinks (including dangling
/// symlinks) while lexically resolving non-existent trailing segments.
pub fn canonicalize_partial_strict(target: &Path) -> Result<PathBuf, String> {
    let abs = if target.is_absolute() {
        target.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("Error resolving current directory: {e}"))?
            .join(target)
    };

    let mut queue: VecDeque<PathSeg> = path_to_segs(&abs).into_iter().collect();
    let mut resolved = PathBuf::new();
    let mut missing_depth: usize = 0;
    let mut hops: usize = 0;

    while let Some(seg) = queue.pop_front() {
        match seg {
            PathSeg::Root => {
                resolved.push(Component::RootDir.as_os_str());
            }
            PathSeg::Prefix(p) => {
                resolved.push(p);
            }
            PathSeg::Cur => {}
            PathSeg::Parent => {
                if missing_depth > 0 {
                    resolved.pop();
                    missing_depth -= 1;
                } else if !matches!(
                    resolved.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_)) | None
                ) {
                    resolved.pop();
                }
            }
            PathSeg::Normal(s) => {
                if missing_depth > 0 {
                    resolved.push(&s);
                    missing_depth += 1;
                    continue;
                }
                resolved.push(&s);
                match std::fs::symlink_metadata(&resolved) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            hops += 1;
                            if hops > 40 {
                                return Err(
                                    "Error resolving path: too many levels of symbolic links."
                                        .to_string(),
                                );
                            }
                            let link = std::fs::read_link(&resolved)
                                .map_err(|e| format!("Error resolving symlink: {e}"))?;
                            let link_segs = path_to_segs(&link);
                            if link.is_absolute() {
                                resolved.clear();
                            } else {
                                resolved.pop();
                            }
                            for ls in link_segs.into_iter().rev() {
                                queue.push_front(ls);
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        missing_depth = 1;
                    }
                    Err(e) => {
                        return Err(format!("Error resolving path: {e}"));
                    }
                }
            }
        }
    }
    Ok(resolved)
}

pub fn extract_file_path_from_args(args: &Value, workspace: &str) -> Option<PathBuf> {
    let raw = extract_raw_path(args)?;
    let p = expand_tilde(raw);
    let full = if p.is_absolute() {
        p
    } else {
        PathBuf::from(workspace).join(p)
    };
    Some(canonicalize_partial_strict(&full).unwrap_or(full))
}

pub fn spill_subdir_name(cid: &str) -> String {
    use sha2::{Digest, Sha256};
    let trimmed = cid.trim();
    if trimmed.is_empty() {
        return "default".to_string();
    }
    let safe_prefix: String = trimmed
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(32)
        .collect();
    let mut h = Sha256::new();
    h.update(trimmed.as_bytes());
    let hex_d = hex::encode(h.finalize());
    let short = &hex_d[..12];
    if safe_prefix.is_empty() {
        short.to_string()
    } else {
        format!("{safe_prefix}_{short}")
    }
}

pub fn resolve_workspace_path(
    raw: &str,
    workspace: &str,
    allow_outside_reads: bool,
    for_write: bool,
    skills_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    resolve_workspace_path_for_conv(
        raw,
        workspace,
        allow_outside_reads,
        for_write,
        skills_dir,
        None,
    )
}

pub fn resolve_workspace_path_for_conv(
    raw: &str,
    workspace: &str,
    allow_outside_reads: bool,
    for_write: bool,
    skills_dir: Option<&Path>,
    current_cid: Option<&str>,
) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Error: path is required.".to_string());
    }
    if workspace.trim().is_empty() {
        return Err("Error: active workspace is not configured.".to_string());
    }
    let p = expand_tilde(trimmed);
    let ws_root = canonicalize_partial_strict(Path::new(workspace))?;
    let target = if p.is_absolute() { p } else { ws_root.join(p) };
    let resolved = canonicalize_partial_strict(&target)?;

    if let Some(fname) = resolved.file_name().and_then(|s| s.to_str()) {
        if matches!(fname, ".agy_web_secret" | "initial_password.txt") {
            return Err(format!(
                "Error: access to sensitive file '{}' is forbidden.",
                fname
            ));
        }
    }
    if let Some(sk_dir) = skills_dir {
        if let Ok(db_canon) = std::fs::canonicalize(sk_dir) {
            let shared_sk = std::fs::canonicalize(get_shared_skills_dir(sk_dir)).ok();
            let spill_dir = std::fs::canonicalize(sk_dir.join("tool_spill")).ok();
            let in_skills =
                !for_write && shared_sk.as_ref().is_some_and(|s| resolved.starts_with(s));
            let own_spill = current_cid
                .filter(|c| !c.trim().is_empty())
                .and_then(|c| spill_dir.as_ref().map(|s| s.join(spill_subdir_name(c))));
            let in_spill_any = spill_dir.as_ref().is_some_and(|s| resolved.starts_with(s));
            let in_own_spill =
                !for_write && own_spill.as_ref().is_some_and(|s| resolved.starts_with(s));
            let in_sensitive_subdir = ["file_backups", "uploads", "shared", "sdk_sessions"]
                .iter()
                .any(|sub| resolved.starts_with(db_canon.join(sub)));
            // Allow workspaces nested inside db_dir (e.g. integration test harnesses) while
            // still blocking sensitive subdirectories and any path outside that workspace.
            let inside_nested_ws = ws_root.starts_with(&db_canon) && resolved.starts_with(&ws_root);
            if in_sensitive_subdir
                || (in_spill_any && !in_own_spill)
                || (resolved.starts_with(&db_canon)
                    && !in_skills
                    && !in_own_spill
                    && !inside_nested_ws)
            {
                return Err("Error: access to application data directory is forbidden.".to_string());
            }
        }
    }
    if for_write || !allow_outside_reads {
        let mut allowed = vec![ws_root.clone()];
        if !for_write {
            if let Some(sk_dir) = skills_dir {
                if let Ok(sk) = std::fs::canonicalize(get_shared_skills_dir(sk_dir)) {
                    allowed.push(sk);
                }
                if let Some(cid) = current_cid.filter(|c| !c.trim().is_empty()) {
                    if let Ok(sp) = std::fs::canonicalize(sk_dir.join("tool_spill")) {
                        allowed.push(sp.join(spill_subdir_name(cid)));
                    }
                }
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

#[cfg(test)]
mod tests {
    use super::resolve_workspace_path;

    #[test]
    fn non_existent_parent_traversal_cannot_escape_workspace() {
        let ws = std::env::temp_dir().join("agy_test_ws_path_iso");
        let _ = std::fs::create_dir_all(&ws);
        let err = resolve_workspace_path(
            "missing/../../../etc/passwd",
            ws.to_str().unwrap(),
            false,
            false,
            None,
        )
        .expect_err("expected outside-workspace traversal error");
        assert!(err.contains("outside the active workspace"), "got {err}");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn write_is_always_confined_even_when_allow_outside_reads_is_true() {
        let ws = std::env::temp_dir().join("agy_test_ws_path_write_iso");
        let _ = std::fs::create_dir_all(&ws);
        let err = resolve_workspace_path("../outside.txt", ws.to_str().unwrap(), true, true, None)
            .expect_err("expected outside-workspace write error");
        assert!(err.contains("outside the active workspace"), "got {err}");
        let _ = std::fs::remove_dir_all(&ws);
    }
}
