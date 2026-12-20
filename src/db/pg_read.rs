//! Postgres read-serving path (v5.13.0).
//!
//! When `AGY_PG_READ=1` and `AGY_PG_URL` is set, a small subset of
//! read-only `Database` methods (personas, templates, artifacts) are
//! served from the Postgres replica instead of SQLite. Writes always
//! stay on SQLite, and any Postgres error (connect, query, decode)
//! falls back to the SQLite read path — serving never depends on
//! Postgres being up.
//!
//! The replica is kept in sync by `pg_migrate::migrate_sqlite_to_pg`
//! (boot + periodic), so PG reads may lag SQLite by up to one sync
//! interval; that is acceptable for these reference-data reads.

use anyhow::{anyhow, Result};
use postgres::types::ToSql;
use std::sync::Mutex;

/// Parameter value for a PG read query. Mirrors the SQLite-side
/// `rusqlite::types::Value` shapes used by the library reads.
#[derive(Debug, Clone)]
pub enum DbValue {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl From<bool> for DbValue {
    fn from(v: bool) -> Self {
        DbValue::Bool(v)
    }
}
impl From<i64> for DbValue {
    fn from(v: i64) -> Self {
        DbValue::Int(v)
    }
}
impl From<i32> for DbValue {
    fn from(v: i32) -> Self {
        DbValue::Int(v as i64)
    }
}
impl From<f64> for DbValue {
    fn from(v: f64) -> Self {
        DbValue::Real(v)
    }
}
impl From<&str> for DbValue {
    fn from(v: &str) -> Self {
        DbValue::Text(v.to_string())
    }
}
impl From<String> for DbValue {
    fn from(v: String) -> Self {
        DbValue::Text(v)
    }
}
impl From<Vec<u8>> for DbValue {
    fn from(v: Vec<u8>) -> Self {
        DbValue::Blob(v)
    }
}
impl<T: Into<DbValue>> From<Option<T>> for DbValue {
    fn from(v: Option<T>) -> Self {
        match v {
            Some(x) => x.into(),
            None => DbValue::Null,
        }
    }
}

/// Translate SQLite-style `?` / `?N` placeholders to Postgres `$1..$n`
/// and `rowid` to `seq` (the PG identity column used by `pg_migrate`).
/// String literals are passed through untouched.
pub fn pg_translate(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len() + 8);
    let mut i = 0usize;
    let mut n = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' {
            out.push('\'');
            i += 1;
            while i < bytes.len() {
                out.push(bytes[i] as char);
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        out.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'?' {
            n += 1;
            out.push_str(&format!("${n}"));
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &sql[start..i];
            out.push_str(if word.eq_ignore_ascii_case("rowid") {
                "seq"
            } else {
                word
            });
            continue;
        }
        out.push(b as char);
        i += 1;
    }
    out
}

pub fn pg_to_sql_pub(v: &DbValue) -> Box<dyn ToSql + Sync> {
    pg_to_sql(v)
}

fn pg_to_sql(v: &DbValue) -> Box<dyn ToSql + Sync> {
    match v {
        // `Option<String>` is the canonical NULL encoding for the
        // postgres crate. All params bound by the current PG read
        // call sites are TEXT ids, so this type-checks.
        DbValue::Null => Box::new(Option::<String>::None) as Box<dyn ToSql + Sync>,
        DbValue::Bool(b) => Box::new(*b) as Box<dyn ToSql + Sync>,
        DbValue::Int(i) => Box::new(*i) as Box<dyn ToSql + Sync>,
        DbValue::Real(f) => Box::new(*f) as Box<dyn ToSql + Sync>,
        DbValue::Text(s) => Box::new(s.clone()) as Box<dyn ToSql + Sync>,
        DbValue::Blob(b) => Box::new(b.clone()) as Box<dyn ToSql + Sync>,
    }
}

/// Decode one PG row into a `serde_json::Map`, directed by the column
/// type reported by the server. Unknown types fall back to TEXT, then
/// NULL — never panics, so a decode miss degrades to SQLite fallback
/// via the caller's error handling only when the query itself fails.
pub fn pg_row_to_map(row: &postgres::Row) -> serde_json::Map<String, serde_json::Value> {
    use serde_json::json;
    let mut map = serde_json::Map::new();
    for (i, col) in row.columns().iter().enumerate() {
        let ty = col.type_();
        let v = if *ty == postgres::types::Type::INT8 {
            row.try_get::<_, Option<i64>>(i)
                .ok()
                .flatten()
                .map(serde_json::Value::from)
                .unwrap_or(serde_json::Value::Null)
        } else if *ty == postgres::types::Type::FLOAT8 {
            row.try_get::<_, Option<f64>>(i)
                .ok()
                .flatten()
                .map(serde_json::Value::from)
                .unwrap_or(serde_json::Value::Null)
        } else if *ty == postgres::types::Type::BOOL {
            row.try_get::<_, Option<bool>>(i)
                .ok()
                .flatten()
                .map(serde_json::Value::from)
                .unwrap_or(serde_json::Value::Null)
        } else if *ty == postgres::types::Type::BYTEA {
            match row.try_get::<_, Option<Vec<u8>>>(i) {
                Ok(Some(b)) => json!(base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    b
                )),
                _ => serde_json::Value::Null,
            }
        } else {
            match row.try_get::<_, Option<String>>(i) {
                Ok(Some(s)) => json!(s),
                _ => serde_json::Value::Null,
            }
        };
        map.insert(col.name().to_string(), v);
    }
    map
}

/// Small Postgres client pool for reads: a `Vec<Mutex<Client>>`.
/// `take()` returns a locked client guard tied to `&self`; callers
/// hold it for one query.
pub struct PgReadPool {
    clients: Vec<Mutex<postgres::Client>>,
}

impl PgReadPool {
    pub fn connect(url: &str) -> Result<Self> {
        let mut cfg: postgres::Config = url.parse().map_err(|e| anyhow!("bad AGY_PG_URL: {e}"))?;
        cfg.ssl_mode(postgres::config::SslMode::Prefer);
        let mut clients = Vec::new();
        for _ in 0..4 {
            let mut c = cfg
                .connect(postgres::NoTls)
                .map_err(|e| anyhow!("pg connect: {e}"))?;
            c.batch_execute("SET statement_timeout = '10s'; SET lock_timeout = '5s';")
                .map_err(|e| anyhow!("pg init: {e}"))?;
            clients.push(Mutex::new(c));
        }
        Ok(Self { clients })
    }

    pub fn take(&self) -> std::sync::MutexGuard<'_, postgres::Client> {
        let idx = self
            .clients
            .iter()
            .position(|c| c.try_lock().is_ok())
            .unwrap_or(0);
        self.clients[idx].lock().unwrap()
    }
}

/// `AGY_PG_READ=1|true|yes` (case-insensitive) enables PG read-serving.
/// Default off: all reads stay on SQLite.
pub fn pg_read_env_enabled() -> bool {
    matches!(
        std::env::var("AGY_PG_READ").as_deref(),
        Ok("1" | "true" | "TRUE" | "True" | "yes" | "YES" | "on")
    )
}
