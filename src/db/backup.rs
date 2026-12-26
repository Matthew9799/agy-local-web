//! Consistent Postgres JSON snapshot backup export (v5.15.0).

use std::io::Write;
use std::path::Path;

use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value};

use super::row_map::row_to_map;
use super::schema::PG_TABLE_NAMES;
use super::{now_ts, Database};

impl Database {
    /// Export every application table inside a single `REPEATABLE READ`
    /// read-only Postgres transaction as JSON (mode `0600`).
    pub fn backup_pg_to_file(&self, dest: &Path) -> Result<()> {
        self.backup_pg_to_file_cancellable(dest, None)
    }

    pub fn backup_pg_to_file_cancellable(
        &self,
        dest: &Path,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<()> {
        let snapshot: Value = self.with_client(|c| {
            let mut tx = c
                .build_transaction()
                .isolation_level(postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .map_err(|e| anyhow!("pg backup tx: {e}"))?;
            let mut tables = Map::new();
            for table in PG_TABLE_NAMES {
                let rows = tx
                    .query(&format!("SELECT * FROM {table}"), &[])
                    .map_err(|e| anyhow!("pg backup select {table}: {e}"))?;
                let arr: Vec<Value> = rows.iter().map(|r| Value::Object(row_to_map(r))).collect();
                tables.insert((*table).to_string(), Value::Array(arr));
            }
            tx.commit().map_err(|e| anyhow!("pg backup commit: {e}"))?;
            Ok(json!({
                "format": "agy-pg-backup-v1",
                "exported_at": now_ts(),
                "tables": tables,
            }))
        })?;

        let bytes = serde_json::to_vec_pretty(&snapshot)?;
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let tmp_name = format!(
            ".{}.{}.tmp",
            dest.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("backup"),
            uuid::Uuid::new_v4().simple()
        );
        let tmp_path = parent.join(tmp_name);
        let write_res = (|| -> Result<()> {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
                let mut f = opts.open(&tmp_path)?;
                f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
                f.write_all(&bytes)?;
                f.sync_all()?;
            }
            #[cfg(not(unix))]
            {
                let mut f = opts.open(&tmp_path)?;
                f.write_all(&bytes)?;
                f.sync_all()?;
            }
            if cancelled.is_some_and(|c| c.load(std::sync::atomic::Ordering::SeqCst)) {
                anyhow::bail!("Backup export cancelled by client disconnect");
            }
            std::fs::rename(&tmp_path, dest)?;
            if cancelled.is_some_and(|c| c.load(std::sync::atomic::Ordering::SeqCst)) {
                let _ = std::fs::remove_file(dest);
                anyhow::bail!("Backup export cancelled by client disconnect");
            }
            Ok(())
        })();
        if write_res.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        write_res
    }
}
