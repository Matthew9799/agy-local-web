//! Backup recording for file modifications. Split 1:1 from `backups.rs` (v5.22.0).

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::db::Database;
use crate::util::{lock_unpoison, now_ts};

use super::paths::{
    backups_root_for_db, is_safe_child_dir, is_symlink_path, ledger_lock, load_ledger,
    path_component, read_regular_file_capped, turn_set_dir_for_db, LEDGER_KEY, MAX_BACKUP_BYTES,
    MAX_SETS_PER_CONV,
};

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
    let write_0600_nofollow = |path: &Path, bytes: &[u8]| -> bool {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        match opts.open(path) {
            Ok(mut f) => {
                if let Err(e) = std::io::Write::write_all(&mut f, bytes) {
                    tracing::warn!(path = %path.display(), error = %e, "backup orig write failed");
                    let _ = std::fs::remove_file(path);
                    false
                } else {
                    true
                }
            }
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "backup orig open failed");
                false
            }
        }
    };
    let mut orig_ok = orig_path.is_file() && !is_symlink_path(&orig_path);
    if matches!(op, "delete" | "edit" | "overwrite" | "append")
        && !orig_path.exists()
        && !is_symlink_path(&orig_path)
    {
        if let Some(text) = pre_text {
            orig_ok = write_0600_nofollow(&orig_path, text.as_bytes());
        } else if let Some(bytes) = read_regular_file_capped(target, MAX_BACKUP_BYTES) {
            orig_ok = write_0600_nofollow(&orig_path, &bytes);
        }
    }

    let entry = json!({
        "op": op,
        "path": target.display().to_string(),
        "backup_file": format!("{name}.orig"),
        "has_orig": orig_ok && orig_path.is_file() && !is_symlink_path(&orig_path),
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
