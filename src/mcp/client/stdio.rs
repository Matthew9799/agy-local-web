//! Persistent stdio MCP transport with session pooling, auto-restart, and idle eviction.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex as AsyncMutex;

use super::super::registry::{is_blocked_mcp_env_key, is_builtin_web_search_server};
use super::discovery::mcp_server_fingerprint;
use super::{action_payload_with_id, initialize_payload, MAX_MCP_MSG_BYTES};
use crate::util::io::read_bounded_line;

const MAX_POOLED_STDIO_SESSIONS: usize = 16;
const STDIO_IDLE_TTL: Duration = Duration::from_secs(600);

const SAFE_STDIO_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TMPDIR",
    "TZ",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "PYTHONPATH",
    "VIRTUAL_ENV",
];

fn kill_child_pgid(pid_opt: Option<u32>) {
    if let Some(pid) = pid_opt {
        if pid <= 1 || pid > i32::MAX as u32 {
            return;
        }
        let p = pid as libc::pid_t;
        // SAFETY: `p` is validated in `2..=i32::MAX`; `-p` targets only the
        // child MCP server's own process group established in `pre_exec`.
        unsafe {
            if libc::kill(-p, libc::SIGKILL) != 0 {
                let _ = libc::kill(p, libc::SIGKILL);
            }
        }
    }
}

pub(super) struct ChildPgidGuard(Option<u32>);
impl Drop for ChildPgidGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            kill_child_pgid(Some(pid));
        }
    }
}

struct StdioMcpSession {
    child: Child,
    child_pid: Option<u32>,
    pgid_guard: ChildPgidGuard,
    stdin: Option<ChildStdin>,
    reader: BufReader<ChildStdout>,
    next_id: i64,
    last_used: Instant,
}

impl StdioMcpSession {
    fn is_alive(&mut self) -> bool {
        self.stdin.is_some() && matches!(self.child.try_wait(), Ok(None))
    }

    async fn shutdown(mut self) {
        let stdin = self.stdin.take();
        drop(stdin);
        let exited = tokio::time::timeout(Duration::from_millis(200), self.child.wait()).await;
        if exited.is_ok() {
            self.pgid_guard.0 = None;
            return;
        }
        kill_child_pgid(self.child_pid);
        self.pgid_guard.0 = None;
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }

    async fn call(&mut self, request_payload: Option<(&str, Value)>) -> Result<Value> {
        let req_id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let payload_line = format!("{}\n", action_payload_with_id(req_id, request_payload));
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("MCP stdio stdin closed"))?;
        tokio::time::timeout(Duration::from_secs(5), async {
            stdin.write_all(payload_line.as_bytes()).await?;
            stdin.flush().await
        })
        .await
        .map_err(|_| anyhow::anyhow!("MCP stdio request write timeout"))??;

        let resp = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(ln) =
                read_bounded_line(&mut self.reader, MAX_MCP_MSG_BYTES, "MCP stdio").await?
            {
                if let Ok(v) = serde_json::from_str::<Value>(&ln) {
                    if v["id"].as_i64() == Some(req_id) {
                        return Ok(v);
                    }
                }
            }
            anyhow::bail!("MCP stdio closed without response")
        })
        .await
        .map_err(|_| anyhow::anyhow!("MCP stdio timeout"))??;

        self.last_used = Instant::now();
        Ok(resp)
    }
}

struct PooledStdioEntry {
    session: Option<StdioMcpSession>,
    last_used: Instant,
}

type StdioPoolMap = HashMap<String, Arc<AsyncMutex<PooledStdioEntry>>>;
static STDIO_POOL: OnceLock<AsyncMutex<StdioPoolMap>> = OnceLock::new();

fn stdio_pool() -> &'static AsyncMutex<StdioPoolMap> {
    STDIO_POOL.get_or_init(|| AsyncMutex::new(HashMap::new()))
}

async fn spawn_stdio_session(server: &Value) -> Result<StdioMcpSession> {
    let cmd_str = server["command"].as_str().unwrap_or("");
    if cmd_str.is_empty() {
        anyhow::bail!("MCP server missing command");
    }
    let args: Vec<String> = server["args"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let mut cmd = Command::new(cmd_str);
    cmd.env_clear();
    for key in SAFE_STDIO_ENV_ALLOWLIST {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    // SAFETY: `setpgid(0, 0)` is async-signal-safe per POSIX.1-2008 and runs
    // in the forked child before `exec` to isolate the MCP process group.
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    cmd.args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if is_builtin_web_search_server(server) {
        for key in [
            "TAVILY_API_KEY",
            "TAVILY_API_BASE",
            "WEB_SEARCH_DEFAULT",
            "ALLOW_LOCAL_FETCH",
            "SEARXNG_URL",
            "SEARXNG_ENGINES",
            "SEARXNG_MAX_CONCURRENT",
            "SEARXNG_MIN_INTERVAL",
            "SEARCH_TIMEOUT",
            "FETCH_TIMEOUT",
            "FETCH_USER_AGENT",
            "AGY_HOST_USER",
        ] {
            if let Ok(val) = std::env::var(key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    cmd.env(key, trimmed);
                }
            }
        }
    }
    if let Some(env_obj) = server["env"].as_object() {
        for (k, v) in env_obj {
            if is_blocked_mcp_env_key(k) {
                continue;
            }
            if let Some(vs) = v.as_str() {
                cmd.env(k, vs);
            }
        }
    }
    let mut child = cmd.spawn()?;
    let child_pid = child.id();
    let pgid_guard = ChildPgidGuard(child_pid);
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("stdin missing"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("stdout missing"))?;
    let mut session = StdioMcpSession {
        child,
        child_pid,
        pgid_guard,
        stdin: Some(stdin),
        reader: BufReader::new(stdout),
        next_id: 2,
        last_used: Instant::now(),
    };

    let init_res: Result<()> = async {
        let stdin_ref = session
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("stdin missing"))?;
        tokio::time::timeout(Duration::from_secs(5), async {
            stdin_ref
                .write_all(format!("{}\n", initialize_payload()).as_bytes())
                .await?;
            stdin_ref.flush().await
        })
        .await
        .map_err(|_| anyhow::anyhow!("MCP stdio initialize write timeout"))??;

        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(ln) =
                read_bounded_line(&mut session.reader, MAX_MCP_MSG_BYTES, "MCP stdio").await?
            {
                if let Ok(v) = serde_json::from_str::<Value>(&ln) {
                    if v["id"].as_i64() == Some(1) {
                        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                            anyhow::bail!("MCP initialize error: {}", err);
                        }
                        return Ok(());
                    }
                }
            }
            anyhow::bail!("MCP stdio closed during initialize")
        })
        .await
        .map_err(|_| anyhow::anyhow!("MCP stdio initialize timeout"))??;

        let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}});
        let stdin_ref = session
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("stdin missing"))?;
        tokio::time::timeout(Duration::from_secs(5), async {
            stdin_ref
                .write_all(format!("{}\n", notif).as_bytes())
                .await?;
            stdin_ref.flush().await
        })
        .await
        .map_err(|_| anyhow::anyhow!("MCP stdio initialized notification write timeout"))??;
        Ok(())
    }
    .await;

    if let Err(e) = init_res {
        session.shutdown().await;
        return Err(e);
    }
    session.last_used = Instant::now();
    Ok(session)
}

async fn get_or_insert_stdio_slot(fp: &str) -> Arc<AsyncMutex<PooledStdioEntry>> {
    let mut map = stdio_pool().lock().await;
    if let Some(existing) = map.get(fp) {
        return existing.clone();
    }
    // Evict oldest idle entry if pool is full.
    if map.len() >= MAX_POOLED_STDIO_SESSIONS {
        let mut oldest: Option<(String, Instant)> = None;
        for (k, entry_arc) in map.iter() {
            if let Ok(g) = entry_arc.try_lock() {
                let ts = g.last_used;
                if oldest.as_ref().map(|(_, ots)| ts < *ots).unwrap_or(true) {
                    oldest = Some((k.clone(), ts));
                }
            }
        }
        if let Some((evict_k, _)) = oldest {
            if let Some(evicted) = map.remove(&evict_k) {
                tokio::spawn(async move {
                    let sess = evicted.lock().await.session.take();
                    if let Some(s) = sess {
                        s.shutdown().await;
                    }
                });
            }
        }
    }
    let entry = Arc::new(AsyncMutex::new(PooledStdioEntry {
        session: None,
        last_used: Instant::now(),
    }));
    map.insert(fp.to_string(), entry.clone());
    entry
}

pub(super) async fn query_stdio_mcp(
    server: &Value,
    request_payload: Option<(&str, Value)>,
) -> Result<Value> {
    let fp = mcp_server_fingerprint(server);
    let slot = get_or_insert_stdio_slot(&fp).await;
    let mut entry = slot.lock().await;

    // Try warm session first; if it fails (EOF/broken pipe/crash), respawn once and retry.
    let reused = entry
        .session
        .as_mut()
        .map(|s| s.is_alive())
        .unwrap_or(false);
    if !reused {
        if let Some(dead) = entry.session.take() {
            dead.shutdown().await;
        }
        entry.session = Some(spawn_stdio_session(server).await?);
    }

    let is_tool_call = request_payload.is_some();
    let first_payload = request_payload
        .as_ref()
        .map(|(name, args)| (*name, args.clone()));
    let res = match entry.session.as_mut() {
        Some(sess) => sess.call(first_payload).await,
        None => anyhow::bail!("MCP stdio session unavailable"),
    };
    match res {
        Ok(v) => {
            entry.last_used = Instant::now();
            Ok(v)
        }
        Err(err)
            if reused
                && (!is_tool_call
                    || err
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe)
                    || err.to_string().contains("MCP stdio stdin closed")) =>
        {
            tracing::debug!(
                server = %server["id"].as_str().unwrap_or("mcp"),
                error = %err,
                "pooled stdio MCP call failed before execution; respawning once"
            );
            if let Some(dead) = entry.session.take() {
                dead.shutdown().await;
            }
            let mut fresh = spawn_stdio_session(server).await?;
            let retry_res = fresh.call(request_payload).await;
            match retry_res {
                Ok(v) => {
                    entry.session = Some(fresh);
                    entry.last_used = Instant::now();
                    Ok(v)
                }
                Err(e2) => {
                    fresh.shutdown().await;
                    Err(e2)
                }
            }
        }
        Err(err) => {
            if let Some(dead) = entry.session.take() {
                dead.shutdown().await;
            }
            Err(err)
        }
    }
}

pub async fn sweep_idle_stdio_mcp_sessions() {
    let entries: Vec<(String, Arc<AsyncMutex<PooledStdioEntry>>)> = {
        let map = stdio_pool().lock().await;
        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    };
    let mut expired_keys = Vec::new();
    for (k, arc) in entries {
        if let Ok(mut g) = arc.try_lock() {
            let dead = g.session.as_mut().map(|s| !s.is_alive()).unwrap_or(true);
            if dead || g.last_used.elapsed() >= STDIO_IDLE_TTL {
                if let Some(s) = g.session.take() {
                    s.shutdown().await;
                }
                expired_keys.push(k);
            }
        }
    }
    if !expired_keys.is_empty() {
        let mut map = stdio_pool().lock().await;
        for k in expired_keys {
            let should_remove = map
                .get(&k)
                .and_then(|arc| arc.try_lock().ok().map(|g| g.session.is_none()))
                .unwrap_or(false);
            if should_remove {
                map.remove(&k);
            }
        }
    }
}

pub async fn shutdown_stdio_mcp_pool() {
    let drained: Vec<Arc<AsyncMutex<PooledStdioEntry>>> = {
        let mut map = stdio_pool().lock().await;
        map.drain().map(|(_, v)| v).collect()
    };
    for arc in drained {
        let sess = arc.lock().await.session.take();
        if let Some(s) = sess {
            s.shutdown().await;
        }
    }
}
