//! Shared helpers for synchronous workspace filesystem tool handlers:
//! O_NOFOLLOW opens, `.gitignore`-aware workspace walking, and path/filename glob matching.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::Value;
use walkdir::WalkDir;

pub(super) fn open_nofollow_opts() -> std::fs::OpenOptions {
    let mut opts = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts
}

pub(super) fn open_nofollow_read(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = open_nofollow_opts();
    opts.read(true).open(path)
}

pub(super) const MAX_READ_FILE_BYTES: u64 = 16 * 1024 * 1024;
pub(super) const MAX_WALK_ENTRIES: usize = 50_000;

const DEFAULT_IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "target-agent",
    "__pycache__",
    ".venv",
    "venv",
    ".pytest_cache",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".cache",
    "coverage",
    "vendor",
    ".mypy_cache",
    ".ruff_cache",
];

#[derive(Clone)]
struct IgnoreRule {
    negated: bool,
    dir_only: bool,
    anchored: bool,
    has_slash: bool,
    pattern: String,
}

#[derive(Clone, Default)]
pub(super) struct GitIgnoreMatcher {
    base: PathBuf,
    rules: Vec<IgnoreRule>,
}

impl GitIgnoreMatcher {
    pub(super) fn load_for_root(root: &Path) -> Self {
        // Walk up to find the nearest `.gitignore` (e.g. when searching `src/` inside a git repo).
        let mut cur = if root.is_dir() {
            Some(root)
        } else {
            root.parent()
        };
        let mut found_base = root.to_path_buf();
        let mut rules = Vec::new();
        let mut checked = 0usize;
        while let Some(dir) = cur {
            let gi = dir.join(".gitignore");
            if gi.is_file() {
                if let Ok(raw) = std::fs::read_to_string(&gi) {
                    found_base = dir.to_path_buf();
                    rules = Self::parse(&raw);
                }
                break;
            }
            if dir.join(".git").exists() || checked >= 6 {
                break;
            }
            cur = dir.parent();
            checked += 1;
        }
        Self {
            base: found_base,
            rules,
        }
    }

    fn parse(raw: &str) -> Vec<IgnoreRule> {
        let mut rules = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let (negated, rest) = if let Some(r) = trimmed.strip_prefix('!') {
                (true, r)
            } else {
                (false, trimmed)
            };
            let (dir_only, rest) = if let Some(r) = rest.strip_suffix('/') {
                (true, r)
            } else {
                (false, rest)
            };
            let (anchored, rest) = if let Some(r) = rest.strip_prefix('/') {
                (true, r)
            } else {
                (false, rest)
            };
            let pat = rest.trim();
            if pat.is_empty() {
                continue;
            }
            rules.push(IgnoreRule {
                negated,
                dir_only,
                anchored,
                has_slash: pat.contains('/'),
                pattern: pat.to_string(),
            });
        }
        rules
    }

    pub(super) fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let Ok(rel) = path.strip_prefix(&self.base) else {
            return false;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.is_empty() {
            return false;
        }
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&rel_str);
        let mut ignored = false;
        for rule in &self.rules {
            if rule.dir_only && !is_dir {
                continue;
            }
            let matched = if rule.anchored || rule.has_slash {
                path_glob_match(&rule.pattern, &rel_str, false)
            } else {
                glob_match_case(&rule.pattern, file_name, false)
            };
            if matched {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

pub(super) fn walk_workspace_filtered_tracked(
    root: &Path,
    hit_limit: Arc<AtomicBool>,
    db_dir: Option<&Path>,
    current_cid: Option<&str>,
) -> impl Iterator<Item = walkdir::DirEntry> {
    let gitignore = Arc::new(GitIgnoreMatcher::load_for_root(root));
    let db_canon = db_dir.and_then(|d| std::fs::canonicalize(d).ok());
    let own_spill = current_cid
        .filter(|c| !c.trim().is_empty())
        .zip(db_canon.as_ref())
        .map(|(c, dbc)| {
            dbc.join("tool_spill")
                .join(crate::tools::spill_subdir_name(c))
        });
    let mut seen = 0usize;
    WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(move |e| {
            if let Some(ref dbc) = db_canon {
                let p = e.path();
                let is_own_spill = own_spill.as_ref().is_some_and(|os| p.starts_with(os));
                if !is_own_spill
                    && [
                        "file_backups",
                        "uploads",
                        "shared",
                        "sdk_sessions",
                        "tool_spill",
                    ]
                    .iter()
                    .any(|sub| p.starts_with(dbc.join(sub)))
                {
                    return false;
                }
            }
            if e.depth() == 0 {
                return true;
            }
            let n = e.file_name().to_string_lossy();
            if matches!(n.as_ref(), ".agy_web_secret" | "initial_password.txt") {
                return false;
            }
            let is_dir = e.file_type().is_dir();
            if is_dir && DEFAULT_IGNORED_DIRS.contains(&n.as_ref()) {
                return false;
            }
            !gitignore.is_ignored(e.path(), is_dir)
        })
        .flatten()
        .take_while(move |_| {
            seen += 1;
            if seen > MAX_WALK_ENTRIES {
                hit_limit.store(true, Ordering::Relaxed);
                false
            } else {
                true
            }
        })
}

pub(super) fn parse_pos_line(args: &Value, keys: &[&str], default: usize) -> usize {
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

pub(super) fn glob_match_case(pat: &str, text: &str, case_insensitive: bool) -> bool {
    let p: Vec<char> = if case_insensitive {
        pat.chars().map(|c| c.to_ascii_lowercase()).collect()
    } else {
        pat.chars().collect()
    };
    let t: Vec<char> = if case_insensitive {
        text.chars().map(|c| c.to_ascii_lowercase()).collect()
    } else {
        text.chars().collect()
    };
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

pub(super) fn glob_match_ci(pat: &str, text: &str) -> bool {
    glob_match_case(pat, text, true)
}

/// Match a relative path (`a/b/c.rs`) against a glob supporting `**` across
/// path segments, `*` within a segment, and `?` for a single character.
pub(super) fn path_glob_match(pat: &str, rel_path: &str, case_insensitive: bool) -> bool {
    let norm_pat = pat.trim().replace('\\', "/");
    let norm_pat = norm_pat.trim_start_matches("./");
    let norm_path = rel_path.replace('\\', "/");
    let norm_path = norm_path.trim_start_matches("./");
    let p_segs: Vec<&str> = norm_pat.split('/').filter(|s| !s.is_empty()).collect();
    let t_segs: Vec<&str> = norm_path.split('/').filter(|s| !s.is_empty()).collect();

    fn rec(p: &[&str], t: &[&str], ci: bool) -> bool {
        let mut pi = 0usize;
        let mut ti = 0usize;
        while pi < p.len() && ti < t.len() {
            if p[pi] == "**" {
                while pi + 1 < p.len() && p[pi + 1] == "**" {
                    pi += 1;
                }
                if pi + 1 == p.len() {
                    return true;
                }
                for skip in ti..=t.len() {
                    if rec(&p[pi + 1..], &t[skip..], ci) {
                        return true;
                    }
                }
                return false;
            }
            if !glob_match_case(p[pi], t[ti], ci) {
                return false;
            }
            pi += 1;
            ti += 1;
        }
        while pi < p.len() && p[pi] == "**" {
            pi += 1;
        }
        pi == p.len() && ti == t.len()
    }

    rec(&p_segs, &t_segs, case_insensitive)
}

#[cfg(test)]
mod tests {
    use super::{path_glob_match, GitIgnoreMatcher};
    use std::path::Path;

    #[test]
    fn path_glob_supports_double_star_and_segments() {
        assert!(path_glob_match(
            "src/**/*.rs",
            "src/tools/fs/search.rs",
            true
        ));
        assert!(path_glob_match("src/**/*.rs", "src/lib.rs", true));
        assert!(!path_glob_match("src/**/*.rs", "tests/lib.rs", true));
        assert!(path_glob_match(
            "tests/e2e/*.py",
            "tests/e2e/test_smoke.py",
            true
        ));
        assert!(!path_glob_match(
            "tests/e2e/*.py",
            "tests/e2e/sub/test_smoke.py",
            true
        ));
    }

    #[test]
    fn gitignore_matcher_respects_rules_and_negations() {
        let m = GitIgnoreMatcher {
            base: Path::new("/ws").to_path_buf(),
            rules: GitIgnoreMatcher::parse("*.log\n!keep.log\n/build/\ndata/\n"),
        };
        assert!(m.is_ignored(Path::new("/ws/app.log"), false));
        assert!(!m.is_ignored(Path::new("/ws/keep.log"), false));
        assert!(m.is_ignored(Path::new("/ws/build"), true));
        assert!(!m.is_ignored(Path::new("/ws/build"), false));
        assert!(m.is_ignored(Path::new("/ws/data"), true));
    }
}
