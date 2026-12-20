//! Postgres read-serving and best-effort write-through pool (v5.14.1).
//!
//! When `AGY_PG_READ=1` and `AGY_PG_URL` is set, read-only `Database`
//! methods (personas, templates, artifacts, users) are served from
//! Postgres with best-effort write-through on mutations so reads stay
//! fresh without waiting for the periodic reconciler. Any Postgres error
//! (connect, query, decode) falls back to the SQLite read path — serving
//! never depends on Postgres being up.
//!
//! IMPORTANT: `postgres::Client` (v0.19) embeds a Tokio runtime and calls
//! `block_on`, which PANICS if invoked directly on a Tokio worker thread
//! (e.g., `async_main`, Axum handlers). `PgReadPool` therefore runs all
//! `postgres::Client` operations on a dedicated OS thread communicating
//! over `std::sync::mpsc` channels, making it safe to call from BOTH sync
//! and async contexts, and transparently reconnects after PG restarts.

use std::sync::{mpsc, Mutex};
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

type QueryReply = Result<Vec<serde_json::Map<String, serde_json::Value>>>;
type ExecReply = Result<u64>;

enum PgCmd {
    Query {
        sql: String,
        params: Vec<DbValue>,
        reply: mpsc::Sender<QueryReply>,
    },
    Exec {
        sql: String,
        params: Vec<DbValue>,
        reply: mpsc::Sender<ExecReply>,
    },
}

fn run_pg_worker(url: String, init_tx: mpsc::Sender<Result<()>>, rx: mpsc::Receiver<PgCmd>) {
    let mut client = match connect_one(&url) {
        Ok(c) => {
            let _ = init_tx.send(Ok(()));
            Some(c)
        }
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };

    let ensure_conn = |slot: &mut Option<postgres::Client>| -> Result<()> {
        if slot.as_ref().is_none_or(|c| c.is_closed()) {
            *slot = Some(connect_one(&url)?);
        }
        Ok(())
    };

    while let Ok(cmd) = rx.recv() {
        match cmd {
            PgCmd::Query { sql, params, reply } => {
                let res = (|| -> QueryReply {
                    ensure_conn(&mut client)?;
                    let owned: Vec<Box<dyn ToSql + Sync>> = params.iter().map(pg_to_sql).collect();
                    let refs: Vec<&(dyn ToSql + Sync)> =
                        owned.iter().map(|b| &**b as &(dyn ToSql + Sync)).collect();
                    let first = client
                        .as_mut()
                        .unwrap()
                        .query(&sql, &refs)
                        .map_err(|e| anyhow!("pg query: {e}"));
                    let rows = match first {
                        Ok(r) => r,
                        Err(e) => {
                            if client.as_ref().is_none_or(|c| c.is_closed()) {
                                let mut fresh = connect_one(&url)?;
                                let retry = fresh
                                    .query(&sql, &refs)
                                    .map_err(|re| anyhow!("pg query (retry): {re}"))?;
                                client = Some(fresh);
                                retry
                            } else {
                                return Err(e);
                            }
                        }
                    };
                    Ok(rows.iter().map(pg_row_to_map).collect())
                })();
                let _ = reply.send(res);
            }
            PgCmd::Exec { sql, params, reply } => {
                let res = (|| -> ExecReply {
                    ensure_conn(&mut client)?;
                    let owned: Vec<Box<dyn ToSql + Sync>> = params.iter().map(pg_to_sql).collect();
                    let refs: Vec<&(dyn ToSql + Sync)> =
                        owned.iter().map(|b| &**b as &(dyn ToSql + Sync)).collect();
                    let first = client
                        .as_mut()
                        .unwrap()
                        .execute(&sql, &refs)
                        .map_err(|e| anyhow!("pg exec: {e}"));
                    match first {
                        Ok(n) => Ok(n),
                        Err(e) => {
                            if client.as_ref().is_none_or(|c| c.is_closed()) {
                                let mut fresh = connect_one(&url)?;
                                let retry = fresh
                                    .execute(&sql, &refs)
                                    .map_err(|re| anyhow!("pg exec (retry): {re}"))?;
                                client = Some(fresh);
                                Ok(retry)
                            } else {
                                Err(e)
                            }
                        }
                    }
                })();
                let _ = reply.send(res);
            }
        }
    }
}

/// Thread-safe Postgres pool backed by a dedicated OS worker thread so
/// `postgres::Client`'s internal Tokio runtime never collides with Axum's
/// runtime. Reconnects lazily if Postgres restarts.
pub struct PgReadPool {
    tx: Mutex<mpsc::Sender<PgCmd>>,
}

impl PgReadPool {
    pub fn connect(url: &str) -> Result<Self> {
        let (init_tx, init_rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let url_owned = url.to_string();
        std::thread::Builder::new()
            .name("agy-pg-pool".to_string())
            .spawn(move || run_pg_worker(url_owned, init_tx, cmd_rx))
            .map_err(|e| anyhow!("spawn pg worker thread: {e}"))?;
        init_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| anyhow!("pg connect timed out"))??;
        Ok(Self {
            tx: Mutex::new(cmd_tx),
        })
    }

    pub fn query_maps(&self, sql: &str, params: &[DbValue]) -> QueryReply {
        let (reply_tx, reply_rx) = mpsc::channel();
        {
            let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
            tx.send(PgCmd::Query {
                sql: sql.to_string(),
                params: params.to_vec(),
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("pg worker thread stopped"))?;
        }
        reply_rx
            .recv_timeout(Duration::from_secs(15))
            .map_err(|_| anyhow!("pg query timed out"))?
    }

    pub fn exec_params(&self, sql: &str, params: &[DbValue]) -> ExecReply {
        let (reply_tx, reply_rx) = mpsc::channel();
        {
            let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
            tx.send(PgCmd::Exec {
                sql: sql.to_string(),
                params: params.to_vec(),
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("pg worker thread stopped"))?;
        }
        reply_rx
            .recv_timeout(Duration::from_secs(15))
            .map_err(|_| anyhow!("pg exec timed out"))?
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
