//! SQLite database layer split across cohesive domain submodules.

mod agent_state;
mod auth;
mod backup;
mod conversations;
mod library;
mod messages;
pub mod pg_migrate;
mod recovery;
mod row_map;
mod schedules;
mod schema;
mod settings;
mod subagents;
mod workflows;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::util::lock_unpoison;

pub use crate::util::now_ts;

pub use agent_state::{
    build_mandatory_notes_block, render_mandatory_notes_block_for, AgentNoteRow, MANDATORY_NOTE_TAG,
};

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
