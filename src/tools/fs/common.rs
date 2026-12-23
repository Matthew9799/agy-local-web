//! Shared helpers for synchronous workspace filesystem tool handlers.
//! Split 1:1 from `fs.rs` (v5.23.0).

use std::path::Path;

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
pub(super) const MAX_WALK_ENTRIES: usize = 25_000;

pub(super) fn walk_workspace_filtered(root: &Path) -> impl Iterator<Item = walkdir::DirEntry> {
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

pub(super) fn glob_match_ci(pat: &str, text: &str) -> bool {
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
