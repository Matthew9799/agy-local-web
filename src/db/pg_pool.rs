//! Multi-worker dedicated-OS-thread Postgres pool (v5.15.0).
//!
//! `postgres::Client` (v0.19) embeds a Tokio runtime and calls `block_on`,
//! which panics if invoked directly on an Axum/Tokio worker thread.
//! `PgPool` runs every database closure on a pool of dedicated OS threads
//! communicating over `std::sync::mpsc`, making every `Database` method safe
//! to call from BOTH sync and async contexts with true concurrent I/O and
//! full ACID transaction support.

use std::any::Any;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Result};

const DEFAULT_POOL_SIZE: usize = 4;
const JOB_TIMEOUT: Duration = Duration::from_secs(30);

type JobFn = Box<dyn FnOnce(&mut postgres::Client) -> Result<Box<dyn Any + Send>> + Send>;

struct PgJob {
    f: JobFn,
    reply: mpsc::Sender<Result<Box<dyn Any + Send>>>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

/// Validate a Postgres schema identifier (prevents SQL injection in `search_path`).
pub fn sanitize_schema_name(raw: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(anyhow!("empty schema name"));
    }
    if s.len() > 63
        || !s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        || s.starts_with(|c: char| c.is_ascii_digit())
    {
        return Err(anyhow!(
            "invalid AGY_PG_SCHEMA '{s}': must match [A-Za-z_][A-Za-z0-9_]{{0,62}}"
        ));
    }
    Ok(s.to_string())
}

fn connect_one(url: &str, schema: Option<&str>) -> Result<postgres::Client> {
    let url_low = url.to_ascii_lowercase();
    if url_low.contains("sslmode=require")
        || url_low.contains("sslmode=verify-ca")
        || url_low.contains("sslmode=verify-full")
    {
        return Err(anyhow!(
            "AGY_PG_URL requests TLS (sslmode=require/verify-*), which is not compiled into this binary; use a loopback/private tunnel or terminate TLS via a local proxy (refusing silent plaintext downgrade)"
        ));
    }
    let mut cfg: postgres::Config = url.parse().map_err(|e| anyhow!("bad AGY_PG_URL: {e}"))?;
    cfg.connect_timeout(Duration::from_secs(5));
    let mut c = cfg
        .connect(postgres::NoTls)
        .map_err(|e| anyhow!("pg connect: {e}"))?;
    c.batch_execute(
        "SET statement_timeout = '30s'; SET lock_timeout = '5s'; SET application_name = 'agy-local-web';",
    )
    .map_err(|e| anyhow!("pg init: {e}"))?;
    if let Some(sc) = schema {
        let ddl = format!("CREATE SCHEMA IF NOT EXISTS \"{sc}\"; SET search_path TO \"{sc}\";");
        c.batch_execute(&ddl)
            .map_err(|e| anyhow!("pg schema '{sc}': {e}"))?;
    }
    Ok(c)
}

fn worker_loop(
    url: String,
    schema: Option<String>,
    rx: Arc<Mutex<mpsc::Receiver<PgJob>>>,
    mut client: Option<postgres::Client>,
) {
    loop {
        let job = {
            let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
            guard.recv()
        };
        let Ok(job) = job else {
            break;
        };
        if job.cancelled.load(std::sync::atomic::Ordering::Acquire) {
            continue;
        }
        // Ensure a live socket (lazy reconnect after PG restarts).
        if client.as_ref().is_none_or(|c| c.is_closed()) {
            match connect_one(&url, schema.as_deref()) {
                Ok(fresh) => client = Some(fresh),
                Err(e) => {
                    let _ = job.reply.send(Err(e));
                    continue;
                }
            }
        }
        let Some(c) = client.as_mut() else {
            let _ = job.reply.send(Err(anyhow!("postgres client unavailable")));
            continue;
        };
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (job.f)(c)));
        match res {
            Ok(out) => {
                // If an unhandled transaction left the client aborted, drop it cleanly.
                if out.is_err() && client.as_ref().is_none_or(|cl| cl.is_closed()) {
                    client = None;
                }
                let _ = job.reply.send(out);
            }
            Err(_) => {
                client = None;
                let _ = job.reply.send(Err(anyhow!("postgres worker panicked")));
            }
        }
    }
}

pub struct PgPool {
    tx: Mutex<mpsc::SyncSender<PgJob>>,
    schema: String,
    queue_full_count: Arc<std::sync::atomic::AtomicU64>,
}

impl PgPool {
    pub fn connect(url: &str, schema: Option<&str>) -> Result<Self> {
        let clean_schema = match schema.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => Some(sanitize_schema_name(s)?),
            None => None,
        };
        let schema_name = clean_schema.clone().unwrap_or_else(|| "public".to_string());

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<PgJob>(128);
        let shared_rx = Arc::new(Mutex::new(cmd_rx));

        // Fail fast on the first connection on a helper OS thread (never Tokio).
        let url_init = url.to_string();
        let sc_init = clean_schema.clone();
        let (init_tx, init_rx) = mpsc::channel();
        let first_url = url.to_string();
        let first_sc = clean_schema.clone();
        let first_rx = shared_rx.clone();
        std::thread::Builder::new()
            .name("agy-pg-0".to_string())
            .spawn(move || {
                let c = match connect_one(&url_init, sc_init.as_deref()) {
                    Ok(c) => {
                        let _ = init_tx.send(Ok(()));
                        Some(c)
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };
                worker_loop(first_url, first_sc, first_rx, c);
            })
            .map_err(|e| anyhow!("spawn pg worker 0: {e}"))?;

        init_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| anyhow!("pg connect timed out"))??;

        let pool_size = std::env::var("AGY_PG_POOL_SIZE")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|n| (1..=16).contains(n))
            .unwrap_or(DEFAULT_POOL_SIZE);

        for i in 1..pool_size {
            let u = url.to_string();
            let s = clean_schema.clone();
            let rx = shared_rx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("agy-pg-{i}"))
                .spawn(move || {
                    let c = connect_one(&u, s.as_deref()).ok();
                    worker_loop(u, s, rx, c);
                });
        }

        Ok(Self {
            tx: Mutex::new(cmd_tx),
            schema: schema_name,
            queue_full_count: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
    }

    pub fn schema(&self) -> &str {
        &self.schema
    }

    pub fn queue_full_count(&self) -> u64 {
        self.queue_full_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Execute a closure against a live `postgres::Client` on the worker pool.
    /// Automatically safe inside both sync and async Tokio contexts.
    pub fn with_client<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut postgres::Client) -> Result<T> + Send + 'static,
    {
        let (reply_tx, reply_rx) = mpsc::channel();
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let boxed: JobFn = Box::new(move |c| {
            let val = f(c)?;
            Ok(Box::new(val) as Box<dyn Any + Send>)
        });
        {
            let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
            tx.try_send(PgJob {
                f: boxed,
                reply: reply_tx,
                cancelled: cancelled.clone(),
            })
            .map_err(|e| match e {
                mpsc::TrySendError::Full(_) => {
                    let count = self
                        .queue_full_count
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        + 1;
                    tracing::warn!(
                        queue_full_count = count,
                        "pg worker pool queue saturated (128 cap)"
                    );
                    anyhow!("pg worker pool queue full")
                }
                mpsc::TrySendError::Disconnected(_) => anyhow!("pg worker pool stopped"),
            })?;
        }
        let any_val = match reply_rx.recv_timeout(JOB_TIMEOUT) {
            Ok(r) => r?,
            Err(_) => {
                cancelled.store(true, std::sync::atomic::Ordering::Release);
                return Err(anyhow!("pg operation timed out"));
            }
        };
        any_val
            .downcast::<T>()
            .map(|b| *b)
            .map_err(|_| anyhow!("pg worker reply type mismatch"))
    }
}
