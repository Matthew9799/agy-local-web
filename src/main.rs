//! Binary entrypoint with jemalloc allocator on Linux, background workers, and graceful shutdown.

#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cron::Schedule;
use serde_json::json;
use tracing_subscriber::EnvFilter;

use agy_local_web::agent::AgentManager;
use agy_local_web::auth::ensure_initial_credentials;
use agy_local_web::backups;
use agy_local_web::config::{get_default_workspace, load_config_cached};
use agy_local_web::db::Database;
use agy_local_web::server::{build_router, execute_schedule_trigger};
use agy_local_web::strata::{get_full_status_cached, unload_model};
use agy_local_web::workflows::resume_workflows;
use agy_local_web::AppState;

fn default_db_path() -> PathBuf {
    if let Ok(p) = std::env::var("AGY_WEB_DB_PATH") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from("/data/agy_local.db")
}

fn default_static_dir() -> PathBuf {
    if let Ok(p) = std::env::var("AGY_STATIC_DIR") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let app_static = PathBuf::from("app/static");
    if app_static.is_dir() {
        return app_static;
    }
    let cwd_static = PathBuf::from("static");
    if cwd_static.is_dir() {
        cwd_static
    } else {
        PathBuf::from("/app/static")
    }
}

fn main() {
    // Review fix (P3): make the tokio pool tunable instead of hardcoded, so a
    // constrained box (or a load test) can retune without a rebuild.
    let parse_threads = |key: &str, default: usize| -> usize {
        std::env::var(key)
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|n| (1..=64).contains(n))
            .unwrap_or(default)
    };
    let workers = parse_threads("AGY_TOKIO_WORKER_THREADS", 4);
    let blocking = parse_threads("AGY_TOKIO_BLOCKING_THREADS", 8);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(blocking)
        .enable_all()
        .build()
        .expect("failed to build Tokio runtime")
        .block_on(async_main());
}

async fn async_main() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,hyper_util=warn,reqwest=warn"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let db_path = default_db_path();
    let db = Arc::new(Database::open(&db_path).expect("failed to open SQLite database"));
    db.recover_orphaned_state();
    ensure_initial_credentials(&db);
    let _ = agy_local_web::mcp::seed_defaults();

    let _ws = get_default_workspace();
    let manager = Arc::new(AgentManager::new(db.clone()));
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let static_dir = default_static_dir();
    let build_id = std::fs::read_to_string(static_dir.join("BUILD_ID"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs().to_string())
                .unwrap_or_else(|_| "5".to_string())
        });

    let state = AppState {
        db: db.clone(),
        manager: manager.clone(),
        http,
        static_dir,
        version: env!("CARGO_PKG_VERSION"),
        build_id,
    };

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut bg_handles = Vec::new();

    // Resume interrupted workflows & auto-resume notes in background
    {
        let mgr_c = manager.clone();
        let db_c = db.clone();
        tokio::spawn(async move {
            let _ = resume_workflows(mgr_c.clone(), db_c.clone()).await;
            // v5.3.7: run_startup_maintenance was an empty dead stub (it only
            // existed to be called); removed its invocation with the function.
        });
    }

    // Background 1: Periodic SQLite WAL checkpoint, expired session prune, and
    // memory sweeps (every 5m).
    {
        let db_c = db.clone();
        let mgr_c = manager.clone();
        let mut s_rx = shutdown_rx.clone();
        bg_handles.push(tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(300));
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            iv.tick().await;
            loop {
                tokio::select! {
                    _ = iv.tick() => {}
                    _ = s_rx.changed() => break,
                }
                db_c.prune_expired_sessions();
                db_c.prune_session_cache();
                mgr_c.shell_pool.sweep_bg_tasks();
                mgr_c.sweep_finished_turns();
                let db_bk = db_c.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = backups::sweep_backups(&db_bk);
                    const UPLOAD_MAX_AGE_SECS: f64 = 7.0 * 86400.0;
                    for (dir, max_age) in [
                        (agy_local_web::config::get_upload_dir(), UPLOAD_MAX_AGE_SECS),
                        (
                            agy_local_web::config::get_shared_files_dir(),
                            agy_local_web::config::get_shared_max_age_secs(),
                        ),
                    ] {
                        if let Ok(rd) = std::fs::read_dir(dir) {
                            let cutoff = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_secs_f64() - max_age)
                                .unwrap_or(0.0);
                            for e in rd.flatten() {
                                let p = e.path();
                                if let Ok(md) = std::fs::symlink_metadata(&p) {
                                    if md.file_type().is_file() || md.file_type().is_symlink() {
                                        if let Ok(mt) = md.modified() {
                                            if mt
                                                .duration_since(UNIX_EPOCH)
                                                .map(|d| d.as_secs_f64())
                                                .unwrap_or(0.0)
                                                < cutoff
                                            {
                                                let _ = std::fs::remove_file(p);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                })
                .await;
                db_c.checkpoint_wal();
            }
        }));
    }

    // Background 2: Strata idle unload monitor (every 60s)
    {
        let db_c = db.clone();
        let mgr_c = manager.clone();
        let http_c = state.http.clone();
        let mut s_rx = shutdown_rx.clone();
        bg_handles.push(tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(60));
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            iv.tick().await;
            loop {
                tokio::select! {
                    _ = iv.tick() => {}
                    _ = s_rx.changed() => break,
                }
                if mgr_c.active_turns_count() > 0 {
                    continue;
                }
                let idle_mins = db_c
                    .get_setting("idle_unload_minutes")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(30.0);
                if idle_mins <= 0.0 {
                    continue;
                }
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                if now - mgr_c.last_activity_ts() < idle_mins * 60.0 {
                    continue;
                }
                let cfg = load_config_cached(&db_c);
                let prov_type = cfg["provider"]["type"].as_str().unwrap_or("");
                if prov_type != "strata" {
                    continue;
                }
                let st = get_full_status_cached(&http_c, &cfg).await;
                let has_loaded = st["loaded"].as_bool().unwrap_or(false)
                    || st["loaded_models"]
                        .as_array()
                        .map(|a| !a.is_empty())
                        .unwrap_or(false);
                if has_loaded && mgr_c.active_turns_count() == 0 {
                    let res = unload_model(&http_c, &cfg).await;
                    if res["ok"].as_bool() == Some(true) {
                        mgr_c.touch_activity();
                        agy_local_web::strata::probe_clear();
                    }
                }
            }
        }));
    }

    // Background 3: Cron schedule evaluator (every 30s)
    {
        let st_c = state.clone();
        let mut s_rx = shutdown_rx.clone();
        bg_handles.push(tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(30));
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            iv.tick().await;
            loop {
                tokio::select! {
                    _ = iv.tick() => {}
                    _ = s_rx.changed() => break,
                }
                let now_utc = chrono::Utc::now();
                let now_secs = now_utc.timestamp() as f64;
                for sched in st_c.db.list_schedules() {
                    let enabled = sched["enabled"]
                        .as_bool()
                        .or_else(|| sched["enabled"].as_i64().map(|n| n != 0))
                        .unwrap_or(true);
                    if !enabled {
                        continue;
                    }
                    let sid = sched["id"].as_str().unwrap_or("");
                    if agy_local_web::server::schedule_inflight(sid) {
                        continue;
                    }
                    let expr = sched["cron_expr"]
                        .as_str()
                        .or_else(|| sched["cron"].as_str())
                        .unwrap_or("")
                        .trim();
                    if expr.is_empty() {
                        continue;
                    }
                    let fields: Vec<&str> = expr.split_whitespace().collect();
                    let full_expr = if fields.len() == 5 {
                        format!("0 {expr}")
                    } else {
                        expr.to_string()
                    };
                    let Ok(parsed) = full_expr.parse::<Schedule>() else {
                        continue;
                    };
                    let last_run = sched["last_run_at"]
                        .as_f64()
                        .or_else(|| sched["last_run"].as_f64())
                        .unwrap_or(0.0);
                    let stored_next = sched["next_run_at"].as_f64().filter(|&x| x > 0.0);
                    let due = if let Some(nr) = stored_next {
                        nr <= now_secs && now_secs - last_run >= 55.0
                    } else {
                        let window_start = chrono::DateTime::from_timestamp(
                            ((now_secs - 60.0).max(last_run + 1.0)) as i64,
                            0,
                        )
                        .unwrap_or(now_utc);
                        parsed
                            .after(&window_start)
                            .next()
                            .map(|next| next <= now_utc && now_secs - last_run >= 55.0)
                            .unwrap_or(false)
                    };
                    if due {
                        if let Some(next_dt) = parsed.after(&now_utc).next() {
                            if let Some(upd) =
                                json!({"next_run_at": next_dt.timestamp() as f64}).as_object()
                            {
                                let _ = st_c.db.update_schedule_fields(sid, upd);
                            }
                        }
                        let st_run = st_c.clone();
                        let sched_c = sched.clone();
                        tokio::spawn(async move {
                            execute_schedule_trigger(&st_run, &sched_c).await;
                        });
                    } else if stored_next.is_none() {
                        if let Some(next_dt) = parsed.after(&now_utc).next() {
                            if let Some(upd) =
                                json!({"next_run_at": next_dt.timestamp() as f64}).as_object()
                            {
                                let _ = st_c.db.update_schedule_fields(sid, upd);
                            }
                        }
                    }
                }
            }
        }));
    }

    let app = build_router(state);
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.trim().parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(8090);
    // v5.5.0 hardening: default bind is loopback outside Docker; inside a container
    // (IN_DOCKER=1), bind 0.0.0.0 so published ports and reverse proxies can reach it
    // unless HOST is explicitly overridden.
    let in_docker = std::env::var("IN_DOCKER")
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false);
    let host = std::env::var("HOST")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| if in_docker { "0.0.0.0" } else { "127.0.0.1" }.to_string());
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .expect("invalid listen address");

    tracing::info!(
        "Antigravity Local Web Console v{} (Rust) listening on {}",
        env!("CARGO_PKG_VERSION"),
        addr
    );
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("failed to bind TCP listener");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .expect("server error");

    let _ = shutdown_tx.send(true);
    for h in bg_handles {
        let _ = tokio::time::timeout(Duration::from_secs(3), h).await;
    }
    db.checkpoint_wal();
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::error!("failed to install SIGTERM handler: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
