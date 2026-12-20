//! v5.1.4: backup-before-write machinery for agent file-modifying tools.
//!
//! Every successful file modification (edit / create-overwrite / append /
//! delete) made through an agent turn is mirrored into a per-turn backup set
//! under `<data dir>/file_backups/<cid>/<turn_id>/` BEFORE the bytes change.
//! Cleanup happens post-confirmation when the conversation later receives a
//! new user message and the set has aged past `PRUNE_AFTER_SECS`.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::db::Database;
use crate::util::{lock_unpoison, mtime_secs, now_ts};

static LEDGER_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn ledger_lock() -> &'static Mutex<()> {
    LEDGER_LOCK.get_or_init(|| Mutex::new(()))
}

/// Backups newer than this are never auto-pruned (undo grace window).
const PRUNE_AFTER_SECS: f64 = 24.0 * 3600.0;
/// Hard cap on backup sets kept per conversation (oldest pruned first).
const MAX_SETS_PER_CONV: usize = 20;
/// Refuse to back up files larger than this (binary / build artifacts).
const MAX_BACKUP_BYTES: u64 = 32 * 1024 * 1024;
/// Global disk budget across all conversations' backup sets (oldest pruned first).
const MAX_TOTAL_BACKUP_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// SQLite settings key storing the backup set ledger.
const LEDGER_KEY: &str = "file_backups:ledger";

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

fn short_hash(input: &str, hex_len: usize) -> String {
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

fn turn_set_dir_for_db(db: &Database, cid: &str, turn_id: &str) -> PathBuf {
    backups_root_for_db(db)
        .join(safe_component(cid))
        .join(safe_component(turn_id))
}

fn safe_component(raw: &str) -> String {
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

fn load_ledger(db: &Database) -> Vec<Value> {
    db.get_setting(LEDGER_KEY)
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

fn is_real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .map(|m| m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false)
}

fn is_safe_child_dir(root: &Path, candidate: &Path) -> bool {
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

fn is_symlink_path(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn read_regular_file_capped(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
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

/// Record a successful file modification into the turn's backup set.
pub fn record_backup(
    db: &Database,
    cid: &str,
    turn_id: &str,
    op: &str,
    target: &Path,
    pre_text: Option<&str>,
    parent_cid: Option<&str>,
) -> Option<PathBuf> {
    let disk_size = std::fs::symlink_metadata(target)
        .ok()
        .filter(|m| m.is_file() && !m.file_type().is_symlink())
        .map(|m| m.len());
    let size = match (disk_size, pre_text) {
        (Some(sz), _) => {
            if sz > MAX_BACKUP_BYTES {
                return None;
            }
            sz
        }
        (None, Some(txt)) => {
            let sz = txt.len() as u64;
            if sz > MAX_BACKUP_BYTES {
                return None;
            }
            sz
        }
        (None, None) => return None,
    };

    let root = backups_root_for_db(db);
    let set_dir = turn_set_dir_for_db(db, cid, turn_id);
    if std::fs::create_dir_all(&set_dir).is_err() || !is_safe_child_dir(&root, &set_dir) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for d in [&root, set_dir.parent().unwrap_or(&root), &set_dir] {
            let _ = std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700));
        }
    }
    let name = path_component(target);
    let ts = now_ts();
    let orig_path = set_dir.join(format!("{name}.orig"));

    // Copy original bytes once per file per turn so multiple edits preserve the pre-turn state.
    let write_0600_nofollow = |path: &Path, bytes: &[u8]| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        if let Ok(mut f) = opts.open(path) {
            let _ = std::io::Write::write_all(&mut f, bytes);
        }
    };
    if matches!(op, "delete" | "edit" | "overwrite" | "append")
        && !orig_path.exists()
        && !is_symlink_path(&orig_path)
    {
        if let Some(text) = pre_text {
            write_0600_nofollow(&orig_path, text.as_bytes());
        } else if let Some(bytes) = read_regular_file_capped(target, MAX_BACKUP_BYTES) {
            write_0600_nofollow(&orig_path, &bytes);
        }
    }

    let entry = json!({
        "op": op,
        "path": target.display().to_string(),
        "backup_file": format!("{name}.orig"),
        "has_orig": orig_path.is_file() && !is_symlink_path(&orig_path),
        "size": size,
        "ts": ts,
    });
    let meta_path = set_dir.join(format!("{name}.meta.json"));
    if !is_symlink_path(&meta_path) {
        let meta_bytes = serde_json::to_string_pretty(&entry).unwrap_or_default();
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        if let Ok(mut f) = opts.open(&meta_path) {
            let _ = std::io::Write::write_all(&mut f, meta_bytes.as_bytes());
        }
    }

    let _lg = lock_unpoison(ledger_lock());
    let mut ledger = load_ledger(db);
    let set_dir_str = set_dir.display().to_string();
    let existing = ledger
        .iter()
        .position(|e| e["cid"].as_str() == Some(cid) && e["turn_id"].as_str() == Some(turn_id));
    if let Some(idx) = existing {
        ledger[idx]["set_dir"] = json!(set_dir_str);
        if let Some(p) = parent_cid.filter(|s| !s.is_empty()) {
            ledger[idx]["parent_cid"] = json!(p);
        }
    } else {
        ledger.push(json!({
            "cid": cid,
            "turn_id": turn_id,
            "set_dir": set_dir_str,
            "created_at": ts,
            "parent_cid": parent_cid.unwrap_or(""),
        }));
    }
    if ledger.len() > MAX_SETS_PER_CONV.saturating_mul(4) {
        let drain = ledger.len() - MAX_SETS_PER_CONV.saturating_mul(4);
        let drained: Vec<Value> = ledger.drain(..drain).collect();
        for old in drained {
            let old_cid = old["cid"].as_str().unwrap_or("");
            let old_tid = old["turn_id"].as_str().unwrap_or("");
            if !old_cid.is_empty() && !old_tid.is_empty() {
                let old_dir = turn_set_dir_for_db(db, old_cid, old_tid);
                if is_safe_child_dir(&root, &old_dir) {
                    let _ = std::fs::remove_dir_all(&old_dir);
                }
            }
        }
    }
    let _ = db.set_setting(LEDGER_KEY, &Value::Array(ledger));

    Some(set_dir)
}

/// A backup set that is eligible for post-confirmation cleanup.
#[derive(Debug, Clone)]
pub struct StaleSet {
    pub set_dir: PathBuf,
    pub created_at: f64,
}

/// Delete a backup set directory immediately.
pub fn purge_set(db: &Database, cid: &str, turn_id: &str) -> bool {
    let root = backups_root_for_db(db);
    let dir = turn_set_dir_for_db(db, cid, turn_id);
    if is_safe_child_dir(&root, &dir) {
        return std::fs::remove_dir_all(&dir).is_ok();
    }
    false
}

/// Scan the ledger and return sets that are BOTH older than the grace window AND
/// confirmed by a newer user message in the conversation (or parent conversation).
pub fn collect_stale_sets(db: &Database) -> Vec<StaleSet> {
    let now = now_ts();
    let root = backups_root_for_db(db);
    let _lg = lock_unpoison(ledger_lock());
    let mut ledger = load_ledger(db);
    if ledger.is_empty() {
        return Vec::new();
    }
    let orig_len = ledger.len();
    ledger.retain(|e| {
        e["cid"].as_str().map(|s| !s.is_empty()).unwrap_or(false)
            && e["turn_id"]
                .as_str()
                .map(|s| !s.is_empty())
                .unwrap_or(false)
    });

    let mut confirm_cids: HashSet<String> = HashSet::new();
    for entry in &ledger {
        let cid = entry["cid"].as_str().unwrap_or("");
        let parent = entry["parent_cid"].as_str().unwrap_or("");
        if !cid.is_empty() {
            confirm_cids.insert(cid.to_string());
        }
        if !parent.is_empty() {
            confirm_cids.insert(parent.to_string());
        }
    }
    let mut last_user_msg: HashMap<String, f64> = HashMap::new();
    for cid in &confirm_cids {
        let last = db.last_user_message_ts(cid).unwrap_or(0.0);
        last_user_msg.insert(cid.clone(), last);
    }

    let mut stale = Vec::new();
    let mut kept = Vec::new();
    let mut dropped_ghosts = false;
    for entry in ledger {
        let cid = entry["cid"].as_str().unwrap_or("");
        let turn_id = entry["turn_id"].as_str().unwrap_or("");
        let dir = turn_set_dir_for_db(db, cid, turn_id);
        if !is_safe_child_dir(&root, &dir) {
            dropped_ghosts = true;
            continue;
        }
        let created = entry["created_at"].as_f64().unwrap_or(0.0);
        let parent = entry["parent_cid"].as_str().unwrap_or("");
        let age = now - created;
        let own_confirmed = last_user_msg.get(cid).copied().unwrap_or(0.0) > created;
        let parent_confirmed =
            !parent.is_empty() && last_user_msg.get(parent).copied().unwrap_or(0.0) > created;
        if age >= PRUNE_AFTER_SECS && (own_confirmed || parent_confirmed) {
            stale.push(StaleSet {
                set_dir: dir,
                created_at: created,
            });
        } else {
            kept.push(entry);
        }
    }

    if !stale.is_empty() || dropped_ghosts || kept.len() != orig_len {
        let _ = db.set_setting(LEDGER_KEY, &Value::Array(kept));
    }
    stale.sort_by(|a, b| {
        a.created_at
            .partial_cmp(&b.created_at)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    stale
}

/// Delete stale backup sets.
pub fn prune_stale_sets(stale: &[StaleSet]) -> usize {
    let mut removed = 0;
    for s in stale {
        if is_real_dir(&s.set_dir) && std::fs::remove_dir_all(&s.set_dir).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn dir_bytes_shallow(dir: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(files) = std::fs::read_dir(dir) {
        for f in files.flatten() {
            if let Ok(m) = std::fs::symlink_metadata(f.path()) {
                if m.file_type().is_file() {
                    total = total.saturating_add(m.len());
                }
            }
        }
    }
    total
}

/// Full cleanup sweep: prune sets confirmed + expired, then enforce per-conv and global caps.
pub fn sweep_backups(db: &Database) -> usize {
    let mut removed = prune_stale_sets(&collect_stale_sets(db));
    let now = now_ts();
    let ledger_dirs: HashSet<PathBuf> = {
        let _lg = lock_unpoison(ledger_lock());
        load_ledger(db)
            .into_iter()
            .filter_map(|e| {
                let cid = e["cid"].as_str().filter(|s| !s.is_empty())?;
                let tid = e["turn_id"].as_str().filter(|s| !s.is_empty())?;
                Some(turn_set_dir_for_db(db, cid, tid))
            })
            .collect()
    };

    let root = backups_root_for_db(db);
    let Ok(conv_dirs) = std::fs::read_dir(&root) else {
        return removed;
    };
    let mut kept_global: Vec<(f64, u64, PathBuf, PathBuf)> = Vec::new();
    let mut total_bytes = 0u64;
    for conv in conv_dirs.flatten() {
        let conv_path = conv.path();
        if !is_safe_child_dir(&root, &conv_path) {
            continue;
        }
        let Ok(sets) = std::fs::read_dir(&conv_path) else {
            continue;
        };
        let mut set_dirs: Vec<(f64, PathBuf)> = sets
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !is_safe_child_dir(&root, &p) {
                    return None;
                }
                let meta = std::fs::symlink_metadata(&p).ok()?;
                Some((mtime_secs(&meta), p))
            })
            .collect();
        // Reclaim aged directories that are no longer tracked in the ledger.
        let mut remaining = Vec::with_capacity(set_dirs.len());
        for (mtime, dir) in set_dirs.drain(..) {
            if !ledger_dirs.contains(&dir)
                && now - mtime >= PRUNE_AFTER_SECS
                && std::fs::remove_dir_all(&dir).is_ok()
            {
                removed += 1;
                continue;
            }
            remaining.push((mtime, dir));
        }
        set_dirs = remaining;
        if set_dirs.is_empty() {
            let _ = std::fs::remove_dir(&conv_path);
            continue;
        }
        set_dirs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let excess = set_dirs.len().saturating_sub(MAX_SETS_PER_CONV);
        for (_, dir) in set_dirs.iter().take(excess) {
            if is_safe_child_dir(&root, dir) && std::fs::remove_dir_all(dir).is_ok() {
                removed += 1;
            }
        }
        for (mtime, dir) in set_dirs.into_iter().skip(excess) {
            let sz = dir_bytes_shallow(&dir);
            total_bytes = total_bytes.saturating_add(sz);
            kept_global.push((mtime, sz, dir, conv_path.clone()));
        }
        let _ = std::fs::remove_dir(&conv_path);
    }
    if total_bytes > MAX_TOTAL_BACKUP_BYTES {
        kept_global.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        for (_, sz, dir, conv_path) in kept_global {
            if total_bytes <= MAX_TOTAL_BACKUP_BYTES {
                break;
            }
            if is_safe_child_dir(&root, &dir) && std::fs::remove_dir_all(&dir).is_ok() {
                removed += 1;
                total_bytes = total_bytes.saturating_sub(sz);
                let _ = std::fs::remove_dir(&conv_path);
            }
        }
    }
    removed
}

/// Drop every backup set for one conversation.
pub fn purge_conversation(db: &Database, cid: &str) -> usize {
    let root = backups_root_for_db(db);
    let conv_dir = root.join(safe_component(cid));
    let mut removed = 0;
    if is_safe_child_dir(&root, &conv_dir) && std::fs::remove_dir_all(&conv_dir).is_ok() {
        removed += 1;
    }
    let _lg = lock_unpoison(ledger_lock());
    if let Some(Value::Array(ledger)) = db.get_setting(LEDGER_KEY) {
        let kept: Vec<Value> = ledger
            .into_iter()
            .filter(|e| e["cid"].as_str() != Some(cid))
            .collect();
        let _ = db.set_setting(LEDGER_KEY, &Value::Array(kept));
    }
    removed
}

/// Human-readable summary of pending backup sets (for the ops API / debug).
pub fn backup_status(db: &Database) -> Value {
    let root = backups_root_for_db(db);
    let ledger = load_ledger(db);
    let mut dirs_on_disk = 0usize;
    let mut bytes_on_disk = 0u64;
    if let Ok(conv_dirs) = std::fs::read_dir(&root) {
        for conv in conv_dirs.flatten() {
            let cp = conv.path();
            if is_symlink_path(&cp) || !cp.is_dir() {
                continue;
            }
            if let Ok(sets) = std::fs::read_dir(&cp) {
                for set in sets.flatten() {
                    let sp = set.path();
                    if is_symlink_path(&sp) || !sp.is_dir() {
                        continue;
                    }
                    dirs_on_disk += 1;
                    if let Ok(files) = std::fs::read_dir(&sp) {
                        for f in files.flatten() {
                            let fp = f.path();
                            if let Ok(m) = std::fs::symlink_metadata(&fp) {
                                if m.file_type().is_file() {
                                    bytes_on_disk += m.len();
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    json!({
        "root": root.display().to_string(),
        "ledger_entries": ledger.len(),
        "backup_sets_on_disk": dirs_on_disk,
        "bytes_on_disk": bytes_on_disk,
        "prune_after_hours": (PRUNE_AFTER_SECS / 3600.0) as u64,
        "max_sets_per_conversation": MAX_SETS_PER_CONV,
        "max_file_bytes": MAX_BACKUP_BYTES,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use uuid::Uuid;

    /// Serializes the env-var-mutating backup tests within this binary: Rust
    /// runs lib tests on parallel threads, and process-global env vars are not
    /// thread-safe. Also snapshots/restores the ambient values so a host-provided
    /// AGY_WEB_DB_PATH / AGY_DATA_DIR cannot leak between tests.
    static ENV_LOCK: StdMutex<()> = StdMutex::new(());

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, val: &str) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, val);
            Self { key, prev }
        }
        fn remove(key: &'static str) -> Self {
            let prev = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn safe_component_blocks_traversal() {
        assert_eq!(safe_component("../../etc"), "______etc");
        assert_eq!(safe_component(".."), "__");
        assert_eq!(safe_component("abc-123_x.y"), "abc-123_x_y");
        assert_eq!(safe_component("we ird/name"), "we_ird_name");
    }

    #[test]
    fn path_component_flattens_and_caps_unicode() {
        let long = Path::new("/a/very/long/path/that/keeps/going/and/going/and/going/file.txt");
        let c = path_component(long);
        assert!(c.starts_with('%'));
        assert!(!c.contains('/'));
        let short = path_component(Path::new("/tmp/x.rs"));
        assert!(short.starts_with("%tmp%x.rs_"), "got {short}");
        assert_ne!(
            path_component(Path::new("/a/b/c")),
            path_component(Path::new("/a/b%c"))
        );
        let unicode_long = format!("/{}", "é".repeat(190));
        let uc = path_component(Path::new(&unicode_long));
        assert!(uc.chars().count() < 170);
    }

    #[test]
    fn backups_root_prefers_env() {
        let _guard = lock_unpoison(&ENV_LOCK);
        let _db_path = EnvVarGuard::remove("AGY_WEB_DB_PATH");
        let _data_dir = EnvVarGuard::set("AGY_DATA_DIR", "/tmp/agy-test-data");
        assert_eq!(
            backups_root(),
            PathBuf::from("/tmp/agy-test-data/file_backups")
        );
        drop(_data_dir);
        let _db_path2 = EnvVarGuard::set("AGY_WEB_DB_PATH", "/tmp/agy-test-data/agy_local.db");
        assert_eq!(
            backups_root(),
            PathBuf::from("/tmp/agy-test-data/file_backups")
        );
    }

    #[test]
    fn record_and_sweep_lifecycle() {
        let _guard = lock_unpoison(&ENV_LOCK);
        let tmp = std::env::temp_dir().join(format!("agy-bk-fn-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let _db_path = EnvVarGuard::remove("AGY_WEB_DB_PATH");
        let _data_dir = EnvVarGuard::set("AGY_DATA_DIR", &tmp.display().to_string());

        let pg_url = std::env::var("AGY_PG_TEST_URL")
            .or_else(|_| std::env::var("AGY_PG_URL"))
            .unwrap_or_else(|_| "postgres://agy:agytest@127.0.0.1:54329/agy".to_string());
        let schema = format!("bk_{}", &Uuid::new_v4().simple().to_string()[..12]);
        struct SchemaGuard {
            url: String,
            schema: String,
        }
        impl Drop for SchemaGuard {
            fn drop(&mut self) {
                let url = self.url.clone();
                let sc = self.schema.clone();
                let _ = std::thread::spawn(move || {
                    if let Ok(mut c) = postgres::Client::connect(&url, postgres::NoTls) {
                        let _ =
                            c.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{sc}\" CASCADE;"));
                    }
                })
                .join();
            }
        }
        let _schema_guard = SchemaGuard {
            url: pg_url.clone(),
            schema: schema.clone(),
        };

        let db = Database::open_pg(&pg_url, Some(&schema), &tmp).expect("open db");
        let conv = db
            .create_conversation(
                "Backup Test",
                &tmp.display().to_string(),
                "auto",
                "auto",
                "",
                "",
                false,
                false,
                false,
                false,
                &[],
                "medium",
            )
            .expect("create conv");
        let cid = conv["id"].as_str().unwrap();

        let target = tmp.join("notes.txt");
        std::fs::write(&target, "original content\n").unwrap();

        let set = record_backup(
            &db,
            cid,
            "turn1",
            "edit",
            &target,
            Some("original content\n"),
            None,
        );
        assert!(set.is_some(), "record_backup should succeed");
        let set_dir = set.unwrap();
        // Second edit in same turn must preserve original .orig bytes and deduplicate ledger
        std::fs::write(&target, "edited once\n").unwrap();
        let _ = record_backup(
            &db,
            cid,
            "turn1",
            "edit",
            &target,
            Some("edited once\n"),
            None,
        );
        let orig_bytes =
            std::fs::read_to_string(set_dir.join(format!("{}.orig", path_component(&target))))
                .unwrap();
        assert_eq!(orig_bytes, "original content\n");

        let files: Vec<String> = set_dir
            .read_dir()
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(files.iter().any(|f| f.ends_with(".orig")));
        assert!(files.iter().any(|f| f.ends_with(".meta.json")));

        let ledger: Vec<Value> = db
            .get_setting(LEDGER_KEY)
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        assert_eq!(ledger.len(), 1);
        assert_eq!(ledger[0]["cid"].as_str().unwrap(), cid);

        let removed = sweep_backups(&db);
        assert_eq!(removed, 0, "fresh unconfirmed set must survive sweep");

        {
            let aged: Vec<Value> = ledger
                .iter()
                .map(|e| {
                    let mut e2 = e.clone();
                    e2["created_at"] = json!(now_ts() - PRUNE_AFTER_SECS - 60.0);
                    e2
                })
                .collect();
            let _ = db.set_setting(LEDGER_KEY, &Value::Array(aged));
        }
        db.add_message(
            cid,
            "user",
            "looks good, next task",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .unwrap();
        let removed = sweep_backups(&db);
        assert_eq!(removed, 1, "aged confirmed set should be pruned");
        assert!(!set_dir.exists(), "pruned set directory should be gone");

        drop(_data_dir);
        drop(_db_path);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
