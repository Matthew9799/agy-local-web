//! Shared integration test harness for agy-local-web Rust suites.
//! Some helpers are only exercised by a subset of the test binaries, so dead
//! code is allowed here (audit L3 cleanup).
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Once};

use axum::body::Body;
use axum::http::{header, Method, Request, Response, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::ServiceExt;

use agy_local_web::agent::AgentManager;
use agy_local_web::auth::ensure_initial_credentials;
use agy_local_web::db::Database;
use agy_local_web::server::build_router;
use agy_local_web::AppState;

pub static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// One-time process-wide sanitization of host environment variables that can
/// bleed into the test process and cause false failures (see TestEnv::new).
/// Running it in the FIRST test binary only removes ~35 `env::remove_var`
/// syscalls from every subsequent `TestEnv::new`, which cargo test runs
/// concurrently across test binaries. Safe because the mutation is identical
/// and idempotent in every binary, and the harness treats those vars as
/// unset before any test reads them.
static SANITIZE_HOST_ENV: Once = Once::new();

/// Process-wide lock for tests that mutate the environment OUTSIDE TestEnv
/// (e.g. `AGY_SHARED_SKILLS_DIR` in test_chat_visibility_prompt). Held for
/// the duration of such a test so a concurrent `TestEnv::new` can't
/// re-point the same key underneath it. Tests taking this lock MUST NOT take
/// `ENV_LOCK` (which serializes whole tests against TestEnv construction) —
/// ordering is: caller takes ENV_TEST_LOCK, and inside it TestEnv::new takes
/// ENV_LOCK; the reverse order never occurs, so no deadlock cycle exists.
pub static ENV_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub struct TestEnv {
    pub dir: TempDir,
    pub db: Arc<Database>,
    pub manager: Arc<AgentManager>,
    pub router: Router,
    pub username: String,
    pub password: String,
    pub cookie: Mutex<Option<String>>,
    pg_url: String,
    pg_schema: String,
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = drop_pg_schema(&self.pg_url, &self.pg_schema);
    }
}

pub fn test_pg_url() -> String {
    for k in ["AGY_PG_TEST_URL", "AGY_PG_URL"] {
        if let Ok(v) = std::env::var(k) {
            let t = v.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    "postgres://agy:agytest@127.0.0.1:54329/agy".to_string()
}

pub fn drop_pg_schema(url: &str, schema: &str) -> anyhow::Result<()> {
    let url = url.to_string();
    let schema = agy_local_web::db::sanitize_schema_name(schema)?;
    std::thread::spawn(move || -> anyhow::Result<()> {
        let mut c = postgres::Client::connect(&url, postgres::NoTls)?;
        c.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE;"))?;
        Ok(())
    })
    .join()
    .map_err(|_| anyhow::anyhow!("drop schema thread panicked"))?
}

pub fn new_test_schema_name(prefix: &str) -> String {
    format!(
        "{prefix}_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    )
}

impl TestEnv {
    pub fn new() -> Self {
        // Audit M3 fix (v5.1.1): the harness must be hermetic. The dev host shell
        // exports AGY_WEB_PASSWORD_HASH / IN_DOCKER / AGY_LOCAL_CONFIG / LMS*
        // proxies which leak into the test process and cause false failures
        // (get_credentials prefers the host hash; rewrite_loopback_for_docker
        // rewrites the mock server's 127.0.0.1 URL to host.docker.internal; the
        // real desktop config overrides test expectations). Clear them before
        // anything reads the environment.
        SANITIZE_HOST_ENV.call_once(|| {
            for k in [
                "AGY_WEB_PASSWORD_HASH",
                "AGY_WEB_USERNAME",
                "AGY_WEB_PASSWORD",
                "IN_DOCKER",
                "AGY_LOCAL_CONFIG",
                "LMS_PROXY_URL",
                "LMS2_PROXY_URL",
                "STRATA_HOST",
                "STRATA_PORT",
                "STRATA_MAC",
                "STRATA_API_KEY",
                "STRATA_MODEL",
                "UPSTREAM_API_KEY",
                "LLM_PROVIDER",
                "LLM_BASE_URL",
                "LLM_API_KEY",
                "LLM_MODEL",
                "LLM_COMPACTION_THRESHOLD",
                "LLM_EXTRA_HEADERS",
                "AGY_LOCAL_PROXY_MODE",
                "AGY_WORKSPACES",
                "AGY_HOST_EXEC",
                "AGY_HOST_USER",
                "AGY_LOG_DIR",
                "AGY_SCRIPTS_DIR",
                "AGY_DISK_PATHS",
                "AGY_FILES_UNRESTRICTED",
                "AGY_FORCE_SECURE_COOKIE",
                // Test hermeticity (v5.4.9): the host shell exports these to enable the
                // builtin MCP servers for the production instance; they leak into the
                // test process and make `seed_defaults()` register real host MCPs
                // (agent_notes/web_search/emailer/audit), inflating tool schemas and
                // breaking deterministic mock-LLM tests.
                "AGY_ENABLE_EMAILER",
                "AGY_ENABLE_WEB_SEARCH",
                "AGY_ENABLE_AGENT_NOTES",
                "AGY_ENABLE_OVERSEERR",
                "AGY_AUDIT_MCP_PATH",
                "AGY_EMAILER_MCP_PATH",
                "AGY_WEB_SEARCH_MCP_PATH",
                "AGY_AGENT_NOTES_MCP_PATH",
                "AGY_SEARXNG_URL",
            ] {
                std::env::remove_var(k);
            }
        });

        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("test.db");
        let ws_path = dir.path().join("workspace");
        let up_path = dir.path().join("uploads");
        let skills_path = dir.path().join("shared_skills");
        std::fs::create_dir_all(&ws_path).unwrap();
        std::fs::create_dir_all(&up_path).unwrap();
        std::fs::create_dir_all(&skills_path).unwrap();

        std::env::set_var("AGY_WEB_USERNAME", "testuser");
        std::env::set_var("AGY_WEB_PASSWORD", "testpass-12345");
        std::env::set_var("AGY_WEB_SECRET", "test-secret-key-0123456789abcdef");
        std::env::set_var("AGY_DEFAULT_WORKSPACE", ws_path.to_str().unwrap());
        std::env::set_var("AGY_WEB_UPLOAD_DIR", up_path.to_str().unwrap());
        std::env::set_var("AGY_SHARED_SKILLS_DIR", skills_path.to_str().unwrap());
        agy_local_web::config::invalidate_config_cache();
        agy_local_web::auth::reset_rate_limits_and_caches();

        let pg_url = test_pg_url();
        let pg_schema = new_test_schema_name("test");
        std::env::set_var("AGY_PG_URL", &pg_url);
        std::env::set_var("AGY_PG_SCHEMA", &pg_schema);

        let db =
            Arc::new(Database::open_pg(&pg_url, Some(&pg_schema), &db_path).expect("open pg db"));
        db.recover_orphaned_state();
        ensure_initial_credentials(&db);

        let manager = Arc::new(AgentManager::new(db.clone()));
        let state = AppState {
            db: db.clone(),
            manager: manager.clone(),
            http: reqwest::Client::new(),
            static_dir: std::path::PathBuf::from("app/static"),
            version: env!("CARGO_PKG_VERSION"),
            build_id: "test-build".to_string(),
        };
        let router = build_router(state);

        Self {
            dir,
            db,
            manager,
            router,
            username: "testuser".to_string(),
            password: "testpass-12345".to_string(),
            cookie: Mutex::new(None),
            pg_url,
            pg_schema,
        }
    }

    pub async fn request(
        &self,
        method: Method,
        uri: &str,
        body: Option<Value>,
        with_auth: bool,
    ) -> (StatusCode, Value, String) {
        let (st, hdrs, bytes) = self
            .request_raw(
                method,
                uri,
                body.map(|v| ("application/json".to_string(), v.to_string().into_bytes())),
                with_auth,
            )
            .await;
        if let Some(sc) = hdrs.get(header::SET_COOKIE).and_then(|v| v.to_str().ok()) {
            if let Some(kv) = sc.split(';').next() {
                if !kv.ends_with('=') {
                    *self.cookie.lock().unwrap() = Some(kv.to_string());
                } else {
                    *self.cookie.lock().unwrap() = None;
                }
            }
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let val = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
        (st, val, text)
    }

    pub async fn request_raw(
        &self,
        method: Method,
        uri: &str,
        payload: Option<(String, Vec<u8>)>,
        with_auth: bool,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut builder = Request::builder().method(method).uri(uri);
        if with_auth {
            if let Some(c) = self.cookie.lock().unwrap().clone() {
                builder = builder.header(header::COOKIE, c);
            }
        }
        let req = match payload {
            Some((ct, data)) => builder
                .header(header::CONTENT_TYPE, ct)
                .body(Body::from(data))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        };
        let req = with_connect_info(req);
        let resp: Response<Body> = self.router.clone().oneshot(req).await.expect("oneshot");
        let status = resp.status();
        let hdrs = resp.headers().clone();
        let body = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, hdrs, body)
    }

    pub async fn login(&self) {
        let (st, val, _) = self
            .request(
                Method::POST,
                "/api/auth/login",
                Some(json!({"username": self.username, "password": self.password})),
                false,
            )
            .await;
        assert_eq!(st, StatusCode::OK, "login failed: {val}");
    }
}

fn with_connect_info<T>(mut req: Request<T>) -> Request<T> {
    let addr: SocketAddr = "127.0.0.1:43210".parse().unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(addr));
    req
}

/// Lightweight local mock HTTP server answering OpenAI/Strata/Push requests deterministically.
pub async fn start_mock_http<F>(handler: F) -> String
where
    F: Fn(&str, &str) -> (u16, &'static str, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let h = handler.clone();
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 8192];
                let mut header_end: Option<usize> = None;
                let mut content_len: usize = 0;
                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let head_s = String::from_utf8_lossy(&buf[..pos]);
                            for line in head_s.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse::<usize>().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(he) = header_end {
                        if buf.len() >= he + content_len {
                            break;
                        }
                    }
                    if buf.len() >= 16 * 1024 * 1024 {
                        break;
                    }
                }
                let raw = String::from_utf8_lossy(&buf).into_owned();
                let mut parts = raw.splitn(2, "\r\n\r\n");
                let head = parts.next().unwrap_or("");
                let body = parts.next().unwrap_or("");
                let first_line = head.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let (code, ct, resp_body) = h(path, body);
                let reason = match code {
                    200 => "OK",
                    201 => "Created",
                    404 => "Not Found",
                    410 => "Gone",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {code} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}
