//! Tool argument path extraction and workspace-confined path resolution.

use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::skills::get_shared_skills_dir;

const PATH_ARG_KEYS: &[&str] = &[
    "path",
    "Path",
    "TargetFile",
    "file_path",
    "AbsolutePath",
    "FilePath",
    "Path_",
];

pub(crate) fn extract_raw_path(args: &Value) -> Option<&str> {
    PATH_ARG_KEYS
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()).map(str::trim))
        .filter(|s| !s.is_empty())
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

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_partial(target: &Path) -> Result<PathBuf, String> {
    if target.exists() {
        return std::fs::canonicalize(target).map_err(|e| format!("Error resolving path: {e}"));
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = target;
    while !cur.exists() {
        match cur.components().next_back() {
            Some(Component::Normal(seg)) => tail.push(seg.to_os_string()),
            Some(Component::ParentDir) => tail.push(std::ffi::OsString::from("..")),
            Some(Component::CurDir) => {}
            _ => break,
        }
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() => cur = p,
            _ => break,
        }
    }
    let base = if cur.exists() {
        std::fs::canonicalize(cur).map_err(|e| format!("Error resolving path: {e}"))?
    } else {
        PathBuf::new()
    };
    let mut combined = base;
    for comp in tail.into_iter().rev() {
        combined.push(comp);
    }
    Ok(lexical_normalize(&combined))
}

pub fn extract_file_path_from_args(args: &Value, workspace: &str) -> Option<PathBuf> {
    let raw = extract_raw_path(args)?;
    let p = expand_tilde(raw);
    let full = if p.is_absolute() {
        p
    } else {
        PathBuf::from(workspace).join(p)
    };
    Some(canonicalize_partial(&full).unwrap_or(full))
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
    let resolved = canonicalize_partial(&target)?;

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

#[cfg(test)]
mod tests {
    use super::resolve_workspace_path;

    #[test]
    fn non_existent_parent_traversal_cannot_escape_workspace() {
        let ws = std::env::temp_dir().join("agy_test_ws_path_iso");
        let _ = std::fs::create_dir_all(&ws);
        let err = resolve_workspace_path("missing/../../../etc/passwd", ws.to_str().unwrap(), false, false, None)
            .expect_err("expected outside-workspace traversal error");
        assert!(err.contains("outside the active workspace"), "got {err}");
        let _ = std::fs::remove_dir_all(&ws);
    }
}

