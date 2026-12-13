//! Binary entrypoint with jemalloc allocator on Linux, background workers, and graceful shutdown.

#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cron::Schedule;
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
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .max_blocking_threads(8)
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

    let build_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "5".to_string());

    let state = AppState {
        db: db.clone(),
        manager: manager.clone(),
        http,
        static_dir: default_static_dir(),
        version: env!("CARGO_PKG_VERSION"),
        build_id,
    };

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
    // memory sweeps (every 5m). v5.3.7: sweeps bound the in-memory caches that
    // previously grew without limit under the container's mem_limit — finished
    // bg commands (bg_tasks), finished LiveTurns, stale session-cache entries,
    // and the file-backup sets.
    {
        let db_c = db.clone();
        let mgr_c = manager.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(300));
            iv.tick().await;
            loop {
                iv.tick().await;
                db_c.prune_expired_sessions();
                db_c.prune_session_cache();
                mgr_c.shell_pool.sweep_bg_tasks();
                mgr_c.sweep_finished_turns();
                let _ = backups::sweep_backups(&db_c);
                // Uploads accumulated forever under AGY_WEB_UPLOAD_DIR; prune
                // files not touched in 7 days (v5.3.7 leak fix).
                {
                    const UPLOAD_MAX_AGE_SECS: f64 = 7.0 * 86400.0;
                    for (dir, max_age) in [
                        (agy_local_web::config::get_upload_dir(), UPLOAD_MAX_AGE_SECS),
                        (
                            agy_local_web::config::get_shared_files_dir(),
                            agy_local_web::config::get_shared_max_age_secs(),
                        ),
                    ] {
                        if let Ok(rd) = std::fs::read_dir(dir) {
                            let cutoff = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs_f64() - max_age)
                                .unwrap_or(0.0);
                            for e in rd.flatten() {
                                if let Ok(md) = e.metadata() {
                                    if let Ok(mt) = md.modified() {
                                        if mt.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0) < cutoff {
                                            let _ = std::fs::remove_file(e.path());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                db_c.checkpoint_wal();
            }
        });
    }

    // Background 2: Strata idle unload monitor (every 60s)
    {
        let db_c = db.clone();
        let mgr_c = manager.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(60));
            iv.tick().await;
            loop {
                iv.tick().await;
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
                let client = reqwest::Client::new();
                let st = get_full_status_cached(&client, &cfg).await;
                let has_loaded = st["loaded_models"]
                    .as_array()
                    .map(|a| !a.is_empty())
                    .unwrap_or(false)
                    || st["active_model"].as_str().map(|s| !s.is_empty()).unwrap_or(false);
                if has_loaded {
                    let _ = unload_model(&client, &cfg).await;
                    mgr_c.touch_activity();
                }
            }
        });
    }

    // Background 3: Cron schedule evaluator (every 30s)
    {
        let st_c = state.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(30));
            iv.tick().await;
            loop {
                iv.tick().await;
                let now_utc = chrono::Utc::now();
                let now_secs = now_utc.timestamp() as f64;
                for sched in st_c.db.list_schedules() {
                    if !sched["enabled"].as_bool().unwrap_or(true) {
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
                    // v5.3.7: skip schedules whose trigger is currently in flight
                    // (execute_schedule_trigger claims an in-flight marker), on top
                    // of the pre-execution last_run_at write — belt and suspenders
                    // against duplicate cron execution.
                    if agy_local_web::server::schedule_inflight(sched["id"].as_str().unwrap_or("")) {
                        continue;
                    }
                    let window_start = chrono::DateTime::from_timestamp(
                        ((now_secs - 60.0).max(last_run + 1.0)) as i64,
                        0,
                    )
                    .unwrap_or(now_utc);
                    if let Some(next) = parsed.after(&window_start).next() {
                        if next <= now_utc && now_secs - last_run >= 55.0 {
                            let st_run = st_c.clone();
                            let sched_c = sched.clone();
                            tokio::spawn(async move {
                                execute_schedule_trigger(&st_run, &sched_c).await;
                            });
                        }
                    }
                }
            }
        });
    }

    let app = build_router(state);
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8090);
    let host = std::env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .expect("invalid listen address");

    tracing::info!("Antigravity Local Web Console v{} (Rust) listening on {}", env!("CARGO_PKG_VERSION"), addr);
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

    db.checkpoint_wal();
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
