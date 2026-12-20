//! SQLite database layer split across cohesive domain submodules.

mod agent_state;
mod auth;
mod backup;
mod conversations;
mod library;
mod messages;
pub mod pg_migrate;
pub mod pg_read;
mod recovery;
mod row_map;
mod schedules;
mod schema;
mod settings;
mod subagents;
mod users;
mod workflows;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::util::lock_unpoison;
use pg_read::{pg_translate, DbValue, PgReadPool};

pub use crate::util::now_ts;

pub use agent_state::{
    build_mandatory_notes_block, render_mandatory_notes_block_for, AgentNoteRow, MANDATORY_NOTE_TAG,
};
pub use users::{normalize_role, normalize_username, ROLE_ROOT, ROLE_USER};

pub fn hex12() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// 40 bits of UUIDv4 entropy — the standard ID prefix length for schedules,
/// workflows, and library rows (review fix v5.5.9 P3-3: upload prefixes were
/// 8 hex chars / 32 bits, now keyed at 10 like every other entity ID).
pub fn hex10() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..10].to_string()
}

pub struct Database {
    conn: Mutex<Connection>,
    read_conn: Option<Mutex<Connection>>,
    db_path: PathBuf,
    db_dir: PathBuf,
    session_cache: Mutex<HashMap<String, SessionCacheEntry>>,
    /// Postgres read-serving pool (v5.13.0). `Some` only when
    /// `AGY_PG_READ=1` and `AGY_PG_URL` connects successfully at
    /// startup; otherwise all reads stay on SQLite. Writes always
    /// stay on SQLite; PG read errors fall back to SQLite.
    pg_read: Option<PgReadPool>,
}

/// Cached session row plus cache-write instant (read TTL) and the instant this
/// process last refreshed `last_seen` in SQLite (write throttle), so an active
/// session does not issue an UPDATE on every authenticated request.
#[derive(Clone)]
pub(crate) struct SessionCacheEntry {
    pub cached_at: Instant,
    pub val: Option<Value>,
    pub last_touch: Instant,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             PRAGMA cache_size=-1500;
             PRAGMA mmap_size=0;
             PRAGMA wal_autocheckpoint=100;
             PRAGMA temp_store=MEMORY;
             PRAGMA busy_timeout=5000;",
        )?;
        let mut db = Self {
            conn: Mutex::new(conn),
            read_conn: None,
            db_path: path.to_path_buf(),
            db_dir: path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf(),
            session_cache: Mutex::new(HashMap::new()),
            pg_read: None,
        };
        // Fail fast on a corrupt database instead of starting and then
        // failing every save with "database disk image is malformed".
        // quick_check catches the btree/freelist corruption that
        // integrity_check reports, without the cost of a full integrity
        // scan on a large database. A corrupt DB must refuse to start so
        // the operator can salvage/rebuild it instead of losing writes.
        db.check_db_integrity()?;
        db.init_schema()?;
        if path != Path::new(":memory:") && !path.as_os_str().is_empty() {
            if let Ok(rconn) = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) {
                if rconn
                    .execute_batch(
                        "PRAGMA query_only=ON;
                         PRAGMA busy_timeout=5000;
                         PRAGMA cache_size=-500;
                         PRAGMA mmap_size=0;
                         PRAGMA temp_store=MEMORY;",
                    )
                    .is_ok()
                {
                    db.read_conn = Some(Mutex::new(rconn));
                }
            }
        }
        // v5.13.0: PG read-serving. When AGY_PG_READ=1 and AGY_PG_URL
        // connects, serve the read-only library methods (personas,
        // templates, artifacts) from Postgres; any error falls back
        // to SQLite. Writes always stay on SQLite.
        if pg_read::pg_read_env_enabled() {
            if let Ok(url) = std::env::var("AGY_PG_URL") {
                if !url.trim().is_empty() {
                    match PgReadPool::connect(&url) {
                        Ok(pool) => db.pg_read = Some(pool),
                        Err(e) => tracing::warn!(
                            "pg read-serving disabled (connect failed, SQLite only): {e}"
                        ),
                    }
                }
            }
        }
        Ok(db)
    }

    pub(super) fn conn(&self) -> MutexGuard<'_, Connection> {
        lock_unpoison(&self.conn)
    }

    pub(super) fn read_conn(&self) -> MutexGuard<'_, Connection> {
        match &self.read_conn {
            Some(rc) => lock_unpoison(rc),
            None => lock_unpoison(&self.conn),
        }
    }

    pub(super) fn session_cache(&self) -> MutexGuard<'_, HashMap<String, SessionCacheEntry>> {
        lock_unpoison(&self.session_cache)
    }

    /// True when a Postgres read pool is live (v5.13.0).
    pub fn pg_read_enabled(&self) -> bool {
        self.pg_read.is_some()
    }

    /// Run a read-only query against the Postgres replica, returning
    /// decoded rows as JSON maps. Err on any connect/query/decode
    /// failure — callers fall back to the SQLite read path.
    pub(super) fn pg_query(
        &self,
        sql: &str,
        params: &[DbValue],
    ) -> Result<Vec<serde_json::Map<String, Value>>> {
        let Some(pool) = &self.pg_read else {
            return Err(anyhow::anyhow!("pg read-serving not enabled"));
        };
        let pg_sql = pg_translate(sql);
        let owned: Vec<Box<dyn postgres::types::ToSql + Sync>> =
            params.iter().map(pg_read::pg_to_sql_pub).collect();
        let refs: Vec<&(dyn postgres::types::ToSql + Sync)> = owned
            .iter()
            .map(|b| &**b as &(dyn postgres::types::ToSql + Sync))
            .collect();
        let rows = pool.query_with_reconnect(&pg_sql, &refs)?;
        Ok(rows.iter().map(pg_read::pg_row_to_map).collect())
    }

    /// Best-effort write-through execution against Postgres (used when
    /// `AGY_PG_READ=1` so mutations are immediately visible to PG reads
    /// instead of lagging up to one periodic sync interval).
    pub(super) fn pg_exec_best_effort(&self, sql: &str, params: &[DbValue]) {
        let Some(pool) = &self.pg_read else {
            return;
        };
        let pg_sql = pg_translate(sql);
        let owned: Vec<Box<dyn postgres::types::ToSql + Sync>> =
            params.iter().map(pg_read::pg_to_sql_pub).collect();
        let refs: Vec<&(dyn postgres::types::ToSql + Sync)> = owned
            .iter()
            .map(|b| &**b as &(dyn postgres::types::ToSql + Sync))
            .collect();
        if let Err(e) = pool.exec_with_reconnect(&pg_sql, &refs) {
            tracing::warn!("pg write-through failed (periodic sync will reconcile): {e}");
        }
    }

    /// Report live database backend status (for root/admin diagnostics).
    pub fn db_status(&self) -> Value {
        let pg_url_configured = std::env::var("AGY_PG_URL")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        let pg_read_enabled = self.pg_read_enabled();
        let pg_reachable = if let Some(pool) = &self.pg_read {
            pool.query_with_reconnect("SELECT 1", &[]).is_ok()
        } else {
            false
        };
        serde_json::json!({
            "primary": "sqlite",
            "sqlite_path": self.db_path.display().to_string(),
            "pg_url_configured": pg_url_configured,
            "pg_read_enabled": pg_read_enabled,
            "pg_reachable": pg_reachable,
            "pg_sync_secs": std::env::var("AGY_PG_SYNC_SECS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|&n| n >= 60)
                .unwrap_or(300),
        })
    }

    /// First row of `pg_query`, or Err when the result is empty.
    pub(super) fn pg_query_one(
        &self,
        sql: &str,
        params: &[DbValue],
    ) -> Result<serde_json::Map<String, Value>> {
        self.pg_query(sql, params)?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("pg query returned no rows"))
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn db_dir(&self) -> &Path {
        &self.db_dir
    }

    pub fn checkpoint_wal(&self) {
        let conn = self.conn();
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    /// Run `PRAGMA quick_check` and return an error unless it reports `ok`.
    /// Catches the btree corruption (duplicate page references, bad page
    /// headers) that makes every write fail with "database disk image is
    /// malformed" while reads of individual rows may still succeed.
    fn check_db_integrity(&self) -> Result<()> {
        let conn = self.conn();
        let mut stmt = conn.prepare("PRAGMA quick_check")?;
        let mut issues: Vec<String> = Vec::new();
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            match row {
                Ok(issue) => issues.push(issue),
                Err(e) => return Err(anyhow::anyhow!("quick_check row error: {e}")),
            }
        }
        if issues.iter().any(|i| i != "ok") {
            let preview: Vec<&str> = issues.iter().take(5).map(String::as_str).collect();
            return Err(anyhow::anyhow!(
                "database integrity check failed ({} issue(s), first: {}): refusing to start on corrupt DB",
                issues.len(),
                preview.join(" | ")
            ));
        }
        Ok(())
    }
}
