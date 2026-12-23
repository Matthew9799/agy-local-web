//! Backup path helpers, naming, and ledger access. Split 1:1 from `backups.rs` (v5.22.0).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::db::Database;

static LEDGER_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

pub(super) fn ledger_lock() -> &'static Mutex<()> {
    LEDGER_LOCK.get_or_init(|| Mutex::new(()))
}

/// Backups newer than this are never auto-pruned (undo grace window).
pub(super) const PRUNE_AFTER_SECS: f64 = 24.0 * 3600.0;
/// Hard cap on backup sets kept per conversation (oldest pruned first).
pub(super) const MAX_SETS_PER_CONV: usize = 20;
/// Refuse to back up files larger than this (binary / build artifacts).
pub(super) const MAX_BACKUP_BYTES: u64 = 32 * 1024 * 1024;
/// Global disk budget across all conversations' backup sets (oldest pruned first).
pub(super) const MAX_TOTAL_BACKUP_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// SQLite settings key storing the backup set ledger.
pub(super) const LEDGER_KEY: &str = "file_backups:ledger";

/// Root directory for backup sets. Uses AGY_DATA_DIR when set (container:
/// /data), else falls back to the directory holding the SQLite DB, else temp.
pub fn backups_root() -> PathBuf {
    if let Ok(raw) = std::env::var("AGY_DATA_DIR") {
        let t = raw.trim();
        if !t.is_empty() {
            return PathBuf::from(t).join("file_backups");
        }
    }
    if let Ok(raw) = std::env::var("AGY_WEB_DB_PATH") {
        let t = raw.trim();
        if !t.is_empty() {
            let p = Path::new(t);
            if let Some(parent) = p.parent() {
                if !parent.as_os_str().is_empty() {
                    return parent.join("file_backups");
                }
            }
        }
    }
    std::env::temp_dir().join("agy_file_backups")
}

pub fn backups_root_for_db(db: &Database) -> PathBuf {
    if let Ok(raw) = std::env::var("AGY_DATA_DIR") {
        let t = raw.trim();
        if !t.is_empty() {
            return PathBuf::from(t).join("file_backups");
        }
    }
    if let Ok(raw) = std::env::var("AGY_WEB_DB_PATH") {
        let t = raw.trim();
        if !t.is_empty() {
            let p = Path::new(t);
            if let Some(parent) = p.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                return parent.join("file_backups");
            }
        }
    }
    db.db_dir().join("file_backups")
}

pub(super) fn short_hash(input: &str, hex_len: usize) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    let d = h.finalize();
    let full = hex::encode(d);
    full.chars().take(hex_len).collect()
}

/// Set directory for one conversation turn (created lazily on first backup).
pub fn turn_set_dir(cid: &str, turn_id: &str) -> PathBuf {
    backups_root()
        .join(safe_component(cid))
        .join(safe_component(turn_id))
}

pub(super) fn turn_set_dir_for_db(db: &Database, cid: &str, turn_id: &str) -> PathBuf {
    backups_root_for_db(db)
        .join(safe_component(cid))
        .join(safe_component(turn_id))
}

pub(super) fn safe_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "conv".to_string()
    } else if cleaned.len() > 96 {
        let prefix: String = cleaned.chars().take(88).collect();
        format!("{prefix}_{}", short_hash(&cleaned, 7))
    } else {
        cleaned
    }
}

/// Map an absolute file path to a flat, filesystem-safe backup directory name.
pub fn path_component(path: &Path) -> String {
    let s = path.to_string_lossy();
    let flat: String = s
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' {
                '%'
            } else if c == '%' {
                '_'
            } else {
                c
            }
        })
        .collect();
    let suffix = short_hash(&s, 8);
    if flat.len() > 170 || flat.chars().count() > 150 {
        let mut bytes = 0usize;
        let prefix: String = flat
            .chars()
            .take(140)
            .take_while(|c| {
                bytes += c.len_utf8();
                bytes <= 170
            })
            .collect();
        format!("{prefix}_{suffix}")
    } else {
        format!("{flat}_{suffix}")
    }
}

pub(super) fn load_ledger(db: &Database) -> Vec<Value> {
    db.get_setting(LEDGER_KEY)
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

pub(super) fn is_real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .map(|m| m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false)
}

pub(super) fn is_safe_child_dir(root: &Path, candidate: &Path) -> bool {
    if !is_real_dir(candidate) {
        return false;
    }
    let Ok(canon_root) = std::fs::canonicalize(root) else {
        return false;
    };
    if let Some(parent) = candidate.parent() {
        if parent != root && parent.starts_with(root) && !is_real_dir(parent) {
            return false;
        }
    }
    let Ok(canon_cand) = std::fs::canonicalize(candidate) else {
        return false;
    };
    canon_cand.starts_with(&canon_root) && canon_cand != canon_root
}

pub(super) fn is_symlink_path(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

pub(super) fn read_regular_file_capped(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let f = opts.open(path).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut buf = Vec::new();
    f.take(max_bytes + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > max_bytes {
        return None;
    }
    Some(buf)
}
