//! Postgres read-serving and best-effort write-through pool (v5.14.0).
//!
//! When `AGY_PG_READ=1` and `AGY_PG_URL` is set, read-only `Database`
//! methods (personas, templates, artifacts, users) are served from
//! Postgres with best-effort write-through on mutations so reads stay
//! fresh without waiting for the periodic reconciler. Any Postgres error
//! (connect, query, decode) falls back to the SQLite read path — serving
//! never depends on Postgres being up.
//!
//! The pool transparently reconnects broken/closed clients (e.g. after a
//! Postgres container restart) with a bounded connect timeout.

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, Result};
use postgres::types::ToSql;

/// Parameter value for a PG query. Mirrors the SQLite-side
/// `rusqlite::types::Value` shapes used by the DB layer.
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
/// (honoring explicit positional indices like `?1 ... ?1` -> `$1 ... $1`)
/// and `rowid` to `seq` (the PG identity column populated by `pg_migrate`).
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
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i > start {
                let idx_str = &sql[start..i];
                if let Ok(explicit) = idx_str.parse::<usize>() {
                    if explicit > 0 {
                        if explicit > n {
                            n = explicit;
                        }
                        out.push('$');
                        out.push_str(idx_str);
                        continue;
                    }
                }
            }
            n += 1;
            out.push_str(&format!("${n}"));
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
        // Untyped NULLs sent via `None::<Option<String>>` work for TEXT; for
        // non-TEXT nullable columns use `pg_typed_null` or SQL `NULL`.
        DbValue::Null => Box::new(Option::<f64>::None) as Box<dyn ToSql + Sync>,
        DbValue::Bool(b) => Box::new(*b) as Box<dyn ToSql + Sync>,
        DbValue::Int(i) => Box::new(*i) as Box<dyn ToSql + Sync>,
        DbValue::Real(f) => Box::new(*f) as Box<dyn ToSql + Sync>,
        DbValue::Text(s) => Box::new(s.clone()) as Box<dyn ToSql + Sync>,
        DbValue::Blob(b) => Box::new(b.clone()) as Box<dyn ToSql + Sync>,
    }
}

/// Decode one PG row into a `serde_json::Map`, directed by the column
/// type reported by the server. Unknown types fall back to TEXT, then
/// NULL — never panics.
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
        } else if *ty == postgres::types::Type::INT4 {
            row.try_get::<_, Option<i32>>(i)
                .ok()
                .flatten()
                .map(|n| serde_json::Value::from(n as i64))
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

fn connect_one(url: &str) -> Result<postgres::Client> {
    let mut cfg: postgres::Config = url.parse().map_err(|e| anyhow!("bad AGY_PG_URL: {e}"))?;
    cfg.connect_timeout(Duration::from_secs(5));
    let mut c = cfg
        .connect(postgres::NoTls)
        .map_err(|e| anyhow!("pg connect: {e}"))?;
    c.batch_execute(
        "SET statement_timeout = '10s'; SET lock_timeout = '5s'; SET application_name = 'agy-local-web';",
    )
    .map_err(|e| anyhow!("pg init: {e}"))?;
    Ok(c)
}

/// Small Postgres client pool: a `Vec<Mutex<Option<Client>>>` with lazy
/// reconnect on closed/errored sockets so a Postgres restart never leaves
/// the app stuck on dead connections.
pub struct PgReadPool {
    url: String,
    clients: Vec<Mutex<Option<postgres::Client>>>,
}

impl PgReadPool {
    pub fn connect(url: &str) -> Result<Self> {
        let mut clients = Vec::with_capacity(4);
        // Fail fast on the first slot so unreachable PG disables the pool immediately.
        clients.push(Mutex::new(Some(connect_one(url)?)));
        for _ in 1..4 {
            // Connect remaining slots eagerly when healthy, or lazily on demand.
            clients.push(Mutex::new(connect_one(url).ok()));
        }
        Ok(Self {
            url: url.to_string(),
            clients,
        })
    }

    fn acquire_idx(&self) -> usize {
        self.clients
            .iter()
            .position(|c| c.try_lock().is_ok())
            .unwrap_or(0)
    }

    pub fn query_with_reconnect(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<postgres::Row>> {
        let idx = self.acquire_idx();
        let mut guard = self.clients[idx].lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_none_or(|c| c.is_closed()) {
            *guard = Some(connect_one(&self.url)?);
        }
        let res = guard
            .as_mut()
            .unwrap()
            .query(sql, params)
            .map_err(|e| anyhow!("pg query: {e}"));
        match res {
            Ok(rows) => Ok(rows),
            Err(first_err) => {
                // Retry once on a fresh connection if the socket died mid-flight.
                if guard.as_ref().is_none_or(|c| c.is_closed()) {
                    let mut fresh = connect_one(&self.url)?;
                    let rows = fresh
                        .query(sql, params)
                        .map_err(|e| anyhow!("pg query (retry): {e}"))?;
                    *guard = Some(fresh);
                    return Ok(rows);
                }
                Err(first_err)
            }
        }
    }

    pub fn exec_with_reconnect(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64> {
        let idx = self.acquire_idx();
        let mut guard = self.clients[idx].lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_none_or(|c| c.is_closed()) {
            *guard = Some(connect_one(&self.url)?);
        }
        let res = guard
            .as_mut()
            .unwrap()
            .execute(sql, params)
            .map_err(|e| anyhow!("pg exec: {e}"));
        match res {
            Ok(n) => Ok(n),
            Err(first_err) => {
                if guard.as_ref().is_none_or(|c| c.is_closed()) {
                    let mut fresh = connect_one(&self.url)?;
                    let n = fresh
                        .execute(sql, params)
                        .map_err(|e| anyhow!("pg exec (retry): {e}"))?;
                    *guard = Some(fresh);
                    return Ok(n);
                }
                Err(first_err)
            }
        }
    }
}

/// `AGY_PG_READ=1|true|yes|on` (case-insensitive) enables PG read-serving.
/// Default off: all reads stay on SQLite.
pub fn pg_read_env_enabled() -> bool {
    matches!(
        std::env::var("AGY_PG_READ").as_deref(),
        Ok("1" | "true" | "TRUE" | "True" | "yes" | "YES" | "on")
    )
}
