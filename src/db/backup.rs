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
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(dest)?;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            f.write_all(&bytes)?;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            std::fs::write(dest, bytes)?;
            Ok(())
        }
    }
}
