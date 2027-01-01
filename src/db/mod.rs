//! Postgres-only database layer split across cohesive domain submodules (v5.15.0).

mod agent_state;
mod auth;
mod backup;
mod conversations;
mod kv_cache;
mod library;
mod messages;
pub mod pg_pool;
mod reasoning_caps;
mod recovery;
mod row_map;
mod schedules;
pub mod schema;
mod settings;
mod subagents;
mod users;
mod workflows;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use crate::util::lock_unpoison;
use pg_pool::PgPool;

pub use crate::util::now_ts;
pub use agent_state::{
    build_mandatory_notes_block, render_mandatory_notes_block_for, AgentNoteRow, MANDATORY_NOTE_TAG,
};
pub use kv_cache::KvSnapshotInput;
pub use pg_pool::sanitize_schema_name;
pub use reasoning_caps::reasoning_caps_key;
pub use schema::pg_schema_ddl;
pub use users::{normalize_role, normalize_username, ROLE_ROOT, ROLE_USER};

pub fn hex12() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

pub fn hex10() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..10].to_string()
}

pub struct Database {
    pool: PgPool,
    db_path: PathBuf,
    db_dir: PathBuf,
    session_cache: Mutex<HashMap<String, SessionCacheEntry>>,
}

#[derive(Clone)]
pub(crate) struct SessionCacheEntry {
    pub cached_at: Instant,
    pub val: Option<Value>,
    pub last_touch: Instant,
}

fn resolve_pg_url() -> Result<String> {
    for key in ["AGY_PG_URL", "AGY_PG_TEST_URL"] {
        if let Ok(v) = std::env::var(key) {
            let t = v.trim();
            if !t.is_empty() {
                return Ok(t.to_string());
            }
        }
    }
    Err(anyhow!(
        "AGY_PG_URL is required (SQLite backend was removed in v5.15.0)"
    ))
}

impl Database {
    /// Open the Postgres-backed database. `path` specifies the data directory
    /// (or legacy DB file path whose parent is the data directory) for
    /// uploads, `.agy_web_secret`, `initial_password.txt`, and file backups.
    pub fn open(path: &Path) -> Result<Self> {
        let url = resolve_pg_url()?;
        let schema = std::env::var("AGY_PG_SCHEMA")
            .ok()
            .filter(|s| !s.trim().is_empty());
        Self::open_pg(&url, schema.as_deref(), path)
    }

    pub fn open_pg(url: &str, schema: Option<&str>, data_path: &Path) -> Result<Self> {
        let db_dir = if data_path.is_dir() || data_path.extension().is_none() {
            data_path.to_path_buf()
        } else {
            data_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        };
        if !db_dir.as_os_str().is_empty() && db_dir != Path::new(":memory:") {
            std::fs::create_dir_all(&db_dir)?;
        }
        let pool = PgPool::connect(url, schema)?;
        let db = Self {
            pool,
            db_path: data_path.to_path_buf(),
            db_dir,
            session_cache: Mutex::new(HashMap::new()),
        };
        db.init_schema()?;
        Ok(db)
    }

    pub(crate) fn with_client<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut postgres::Client) -> Result<T> + Send + 'static,
    {
        self.pool.with_client(f)
    }

    pub(super) fn session_cache(&self) -> MutexGuard<'_, HashMap<String, SessionCacheEntry>> {
        lock_unpoison(&self.session_cache)
    }

    pub fn db_schema(&self) -> &str {
        self.pool.schema()
    }

    pub fn pg_queue_full_count(&self) -> u64 {
        self.pool.queue_full_count()
    }

    pub fn db_status(&self) -> Value {
        let reachable = self
            .pool
            .with_client(|c| {
                let _: i32 = c
                    .query_one("SELECT 1", &[])
                    .map_err(|e| anyhow!("{e}"))?
                    .get(0);
                Ok(())
            })
            .is_ok();
        let table_counts = self
            .pool
            .with_client(|c| {
                let mut map = serde_json::Map::new();
                for t in schema::PG_TABLE_NAMES {
                    let cnt: i64 = c
                        .query_one(&format!("SELECT COUNT(*) FROM {t}"), &[])
                        .map(|r| r.get(0))
                        .unwrap_or(0);
                    map.insert((*t).to_string(), json!(cnt));
                }
                Ok(Value::Object(map))
            })
            .unwrap_or_else(|_| json!({}));
        json!({
            "primary": "postgres",
            "schema": self.pool.schema(),
            "pg_reachable": reachable,
            "table_counts": table_counts,
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn db_dir(&self) -> &Path {
        &self.db_dir
    }

    /// No-op on Postgres (kept as a clean hook for callers that previously
    /// invoked SQLite WAL checkpointing on shutdown/periodic sweep).
    pub fn checkpoint_wal(&self) {}
}
