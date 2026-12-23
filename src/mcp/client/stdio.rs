//! Stdio MCP transport. Split 1:1 from `client.rs` (v5.22.0).

use std::process::Stdio;
use std::time::Duration;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::Command;

use super::super::registry::{is_blocked_mcp_env_key, is_builtin_web_search_server};
use super::{action_payload, initialize_payload, MAX_MCP_MSG_BYTES};

pub(super) async fn shutdown_stdio_child(
    mut child: tokio::process::Child,
    child_pid: Option<u32>,
    pgid_guard: &mut ChildPgidGuard,
    stdin: Option<tokio::process::ChildStdin>,
) {
    drop(stdin);
    let exited = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
    if exited.is_ok() {
        pgid_guard.0 = None;
        return;
    }
    kill_child_pgid(child_pid);
    pgid_guard.0 = None;
    let _ = child.kill().await;
    let _ = child.wait().await;
}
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
        unsafe {
            let p = pid as i32;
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

pub(super) async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>> {
    use tokio::io::AsyncBufReadExt;
    let mut buf = Vec::new();
    let mut total = 0usize;
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            return if buf.is_empty() {
                Ok(None)
            } else {
                Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
            };
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            total = total.saturating_add(take);
            if total > max_bytes {
                reader.consume(take);
                anyhow::bail!("MCP stdio line exceeded {} bytes", max_bytes);
            }
            buf.extend_from_slice(&avail[..pos]);
            reader.consume(take);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }
        let len = avail.len();
        total = total.saturating_add(len);
        if total > max_bytes {
            reader.consume(len);
            anyhow::bail!("MCP stdio line exceeded {} bytes", max_bytes);
        }
        buf.extend_from_slice(avail);
        reader.consume(len);
    }
}
pub(super) async fn query_stdio_mcp(
    server: &Value,
    request_payload: Option<(&str, Value)>,
) -> Result<Value> {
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
        if let Ok(key) = std::env::var("TAVILY_API_KEY") {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                cmd.env("TAVILY_API_KEY", trimmed);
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
    let mut pgid_guard = ChildPgidGuard(child_pid);
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("stdin missing"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("stdout missing"))?;
    let mut reader = BufReader::new(stdout);

    if let Err(e) = tokio::time::timeout(Duration::from_secs(5), async {
        stdin
            .write_all(format!("{}\n", initialize_payload()).as_bytes())
            .await?;
        stdin.flush().await
    })
    .await
    .map_err(|_| anyhow::anyhow!("MCP stdio initialize write timeout"))?
    {
        shutdown_stdio_child(child, child_pid, &mut pgid_guard, Some(stdin)).await;
        return Err(e.into());
    }
    let init_res = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(ln) = read_bounded_line(&mut reader, MAX_MCP_MSG_BYTES).await? {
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
    .await;
    match init_res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            shutdown_stdio_child(child, child_pid, &mut pgid_guard, Some(stdin)).await;
            return Err(e);
        }
        Err(_) => {
            shutdown_stdio_child(child, child_pid, &mut pgid_guard, Some(stdin)).await;
            anyhow::bail!("MCP stdio initialize timeout");
        }
    }

    let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}});
    let write_res = tokio::time::timeout(Duration::from_secs(5), async {
        stdin.write_all(format!("{}\n", notif).as_bytes()).await?;
        stdin
            .write_all(format!("{}\n", action_payload(request_payload)).as_bytes())
            .await?;
        stdin.flush().await
    })
    .await;
    if write_res.is_err() {
        shutdown_stdio_child(child, child_pid, &mut pgid_guard, Some(stdin)).await;
        anyhow::bail!("MCP stdio request write timeout");
    }
    if let Ok(Err(e)) = write_res {
        shutdown_stdio_child(child, child_pid, &mut pgid_guard, Some(stdin)).await;
        return Err(e.into());
    }

    let result = tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(ln) = read_bounded_line(&mut reader, MAX_MCP_MSG_BYTES).await? {
            if let Ok(v) = serde_json::from_str::<Value>(&ln) {
                if v["id"].as_i64() == Some(2) {
                    return Ok(v);
                }
            }
        }
        anyhow::bail!("MCP stdio closed without response")
    })
    .await;
    shutdown_stdio_child(child, child_pid, &mut pgid_guard, Some(stdin)).await;
    match result {
        Ok(inner) => inner,
        Err(_) => anyhow::bail!("MCP stdio timeout"),
    }
}
