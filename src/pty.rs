//! Linux PTY host/container shell bridged over Axum WebSocket.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::config::{get_default_workspace, get_host_user, host_exec_available};
use crate::tools::sh_quote;

struct PtyFds {
    master: OwnedFd,
    slave: OwnedFd,
}

fn set_cloexec(fd: RawFd) {
    // SAFETY: `fd` is a freshly opened valid descriptor owned by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags >= 0 {
        // SAFETY: `fd` is valid and `F_SETFD` with `FD_CLOEXEC` only updates descriptor flags.
        unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    }
}

fn open_pty_pair() -> std::io::Result<PtyFds> {
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    // SAFETY: `master` and `slave` are valid writable out-pointers; optional pointers are null.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    set_cloexec(master);
    set_cloexec(slave);
    // SAFETY: `master` was returned open by a successful `openpty` call.
    let flags = unsafe { libc::fcntl(master, libc::F_GETFL) };
    if flags >= 0 {
        // SAFETY: `master` is valid and setting `O_NONBLOCK` is required for `AsyncFd`.
        unsafe { libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }
    Ok(PtyFds {
        // SAFETY: `openpty` transferred unique ownership of `master` to this function.
        master: unsafe { OwnedFd::from_raw_fd(master) },
        // SAFETY: `openpty` transferred unique ownership of `slave` to this function.
        slave: unsafe { OwnedFd::from_raw_fd(slave) },
    })
}

fn dup_owned_fd(raw: RawFd) -> std::io::Result<OwnedFd> {
    // SAFETY: `raw` is a live fd borrowed from `PtyFds::slave`.
    let duped = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
    if duped < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `F_DUPFD_CLOEXEC` returned a new unique fd owned by the caller.
    Ok(unsafe { OwnedFd::from_raw_fd(duped) })
}

fn set_winsize(fd: RawFd, cols: u16, rows: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `fd` is the live PTY master descriptor and `&ws` is a valid initialized `winsize`.
    unsafe {
        libc::ioctl(fd, libc::TIOCSWINSZ, &ws);
    }
}

fn resolve_workdir(cwd: &str, default_ws: &str) -> String {
    if !cwd.is_empty() && (host_exec_available() || Path::new(cwd).is_dir()) {
        cwd.to_string()
    } else if Path::new(default_ws).is_dir() {
        default_ws.to_string()
    } else {
        "/".to_string()
    }
}

fn is_safe_host_user(u: &str) -> bool {
    !u.is_empty()
        && u.len() <= 32
        && !u.starts_with('-')
        && !u.starts_with('.')
        && u.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn build_shell_command(workdir: &str, default_ws: &str) -> std::io::Result<Command> {
    let mut c = if host_exec_available() {
        let host_user = get_host_user();
        let inner = format!(
            "cd -- {} 2>/dev/null || cd -- {}; exec /bin/bash -i",
            sh_quote(workdir),
            sh_quote(default_ws)
        );
        let mut cmd = Command::new("nsenter");
        cmd.args([
            "--target", "1", "--mount", "--uts", "--ipc", "--net", "--pid", "--",
        ]);
        if !host_user.is_empty() {
            if !is_safe_host_user(&host_user) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("Refusing invalid AGY_HOST_USER '{host_user}'"),
                ));
            }
            cmd.args(["su", "-s", "/bin/bash", "-c", &inner, "--", &host_user]);
        } else {
            cmd.args(["/bin/bash", "-c", &inner]);
        }
        cmd
    } else {
        let mut cmd = Command::new("/bin/bash");
        cmd.arg("-i");
        cmd
    };
    c.env_clear();
    for var in ["PATH", "HOME", "USER", "LANG", "LC_ALL", "TMPDIR", "TZ"] {
        if let Ok(val) = std::env::var(var) {
            c.env(var, val);
        }
    }
    Ok(c)
}

fn spawn_pty_child(
    fds: PtyFds,
    workdir: &str,
    default_ws: &str,
) -> std::io::Result<(Child, OwnedFd)> {
    let slave_raw = fds.slave.as_raw_fd();
    let stdin_fd = dup_owned_fd(slave_raw)?;
    let stdout_fd = dup_owned_fd(slave_raw)?;
    let stderr_fd = dup_owned_fd(slave_raw)?;

    let mut cmd = build_shell_command(workdir, default_ws)?;
    if Path::new(workdir).is_dir() {
        cmd.current_dir(workdir);
    }
    cmd.kill_on_drop(true);
    cmd.env("TERM", "xterm-256color")
        .stdin(Stdio::from(stdin_fd))
        .stdout(Stdio::from(stdout_fd))
        .stderr(Stdio::from(stderr_fd));

    // SAFETY: `pre_exec` calls only async-signal-safe `setsid`, `ioctl(TIOCSCTTY)`,
    // and `io::Error::last_os_error`; `slave_raw` remains open until after `spawn()`.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child = cmd.spawn()?;
    drop(fds.slave);
    Ok((child, fds.master))
}

async fn write_pty_all(master: &AsyncFd<OwnedFd>, bytes: &[u8]) {
    let write_fut = async {
        let mut written = 0;
        while written < bytes.len() {
            let Ok(mut guard) = master.writable().await else {
                break;
            };
            match guard.try_io(|inner| {
                let fd = inner.get_ref().as_raw_fd();
                loop {
                    // SAFETY: `fd` is owned by `inner` (valid PTY master) and the slice
                    // `bytes[written..]` stays live for the duration of `libc::write`.
                    let rc = unsafe {
                        libc::write(
                            fd,
                            bytes[written..].as_ptr() as *const libc::c_void,
                            bytes.len() - written,
                        )
                    };
                    if rc < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(err);
                    }
                    return Ok(rc as usize);
                }
            }) {
                Ok(Ok(0)) | Ok(Err(_)) => break,
                Ok(Ok(n)) => written += n,
                Err(_would_block) => continue,
            }
        }
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), write_fut).await;
}

fn drain_utf8_stream(pending: &mut Vec<u8>) -> String {
    let mut out = String::new();
    while !pending.is_empty() {
        match std::str::from_utf8(pending) {
            Ok(s) => {
                out.push_str(s);
                pending.clear();
                break;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                if valid > 0 {
                    if let Ok(s) = std::str::from_utf8(&pending[..valid]) {
                        out.push_str(s);
                    }
                }
                if let Some(bad_len) = e.error_len() {
                    out.push('\u{FFFD}');
                    pending.drain(..valid + bad_len);
                } else {
                    if valid > 0 {
                        pending.drain(..valid);
                    }
                    break;
                }
            }
        }
    }
    out
}

async fn bridge_ws_pty(ws: WebSocket, async_master: Arc<AsyncFd<OwnedFd>>, mut child: Child) {
    let master_raw = async_master.get_ref().as_raw_fd();
    let (ws_tx, mut ws_rx) = ws.split();
    let ws_tx = Arc::new(Mutex::new(ws_tx));

    let master_read = async_master.clone();
    let tx_read = ws_tx.clone();
    let mut pump = tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        let mut utf8_pending: Vec<u8> = Vec::with_capacity(8);
        loop {
            let Ok(mut guard) = master_read.readable().await else {
                break;
            };
            match guard.try_io(|inner| {
                let fd = inner.get_ref().as_raw_fd();
                loop {
                    // SAFETY: `fd` is owned by `inner` (valid PTY master) and `buf` is a
                    // live writable 4096-byte stack buffer for the duration of `libc::read`.
                    let n =
                        unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                    if n < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(err);
                    }
                    return Ok(n as usize);
                }
            }) {
                Ok(Ok(0)) => {
                    if !utf8_pending.is_empty() {
                        let tail = String::from_utf8_lossy(&utf8_pending).into_owned();
                        let _ = tx_read.lock().await.send(Message::Text(tail)).await;
                    }
                    break;
                }
                Ok(Ok(n)) => {
                    utf8_pending.extend_from_slice(&buf[..n]);
                    let text = drain_utf8_stream(&mut utf8_pending);
                    if !text.is_empty() {
                        let mut sender = tx_read.lock().await;
                        if sender.send(Message::Text(text)).await.is_err() {
                            break;
                        }
                    }
                }
                Ok(Err(_)) => break,
                Err(_would_block) => continue,
            }
        }
        let _ = tx_read.lock().await.close().await;
    });

    let mut pump_finished = false;
    loop {
        tokio::select! {
            _ = &mut pump => {
                pump_finished = true;
                break;
            }
            next = ws_rx.next() => {
                let Some(Ok(msg)) = next else {
                    break;
                };
                match msg {
                    Message::Text(txt) => {
                        if txt.starts_with('{') && txt.contains("\"resize\"") {
                            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                if v.get("type").and_then(|t| t.as_str()) == Some("resize") {
                                    let cols = v
                                        .get("cols")
                                        .and_then(|c| c.as_u64())
                                        .unwrap_or(80)
                                        .clamp(20, 300) as u16;
                                    let rows = v
                                        .get("rows")
                                        .and_then(|r| r.as_u64())
                                        .unwrap_or(24)
                                        .clamp(5, 120) as u16;
                                    set_winsize(master_raw, cols, rows);
                                    continue;
                                }
                            }
                        }
                        write_pty_all(&async_master, txt.as_bytes()).await;
                    }
                    Message::Binary(bin) => {
                        write_pty_all(&async_master, &bin).await;
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        }
    }

    if !pump_finished {
        pump.abort();
        let _ = pump.await;
    }
    let child_pid = child.id();
    drop(async_master);
    if let Some(pid) = child_pid.filter(|&p| p > 1 && p <= i32::MAX as u32) {
        let pid_i32 = pid as i32;
        // SAFETY: `pid_i32` is validated in `2..=i32::MAX`; we signal the child's own
        // process group only when it differs from our own group.
        unsafe {
            let pgid = libc::getpgid(pid_i32);
            if pgid == pid_i32 && pgid != libc::getpgrp() {
                libc::killpg(pgid, libc::SIGHUP);
                libc::killpg(pgid, libc::SIGTERM);
            } else {
                libc::kill(pid_i32, libc::SIGHUP);
                libc::kill(pid_i32, libc::SIGTERM);
            }
        }
        let exited = tokio::time::timeout(std::time::Duration::from_secs(2), child.wait())
            .await
            .is_ok();
        if !exited {
            // SAFETY: `pid_i32` is validated in `2..=i32::MAX` and `child` has not exited yet.
            unsafe {
                let pgid = libc::getpgid(pid_i32);
                if pgid == pid_i32 && pgid != libc::getpgrp() {
                    libc::killpg(pgid, libc::SIGKILL);
                } else {
                    libc::kill(pid_i32, libc::SIGKILL);
                }
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

pub async fn handle_terminal_ws(mut ws: WebSocket, cwd: String) {
    let default_ws = get_default_workspace();
    let workdir = resolve_workdir(&cwd, &default_ws);

    let Ok(fds) = open_pty_pair() else {
        let _ = ws
            .send(Message::Text(
                "\r\n[Terminal error: failed to allocate PTY]\r\n".to_string(),
            ))
            .await;
        let _ = ws.close().await;
        return;
    };
    let Ok((mut child, master_fd)) = spawn_pty_child(fds, &workdir, &default_ws) else {
        let _ = ws
            .send(Message::Text(
                "\r\n[Terminal error: failed to spawn shell]\r\n".to_string(),
            ))
            .await;
        let _ = ws.close().await;
        return;
    };

    // SAFETY: `master_fd` is a valid non-blocking PTY master `OwnedFd`; registering it
    // transfers ownership into `AsyncFd` so it cannot be closed while registered.
    let reg_result = unsafe {
        AsyncFd::register_with_interest(master_fd, Interest::READABLE | Interest::WRITABLE)
    };
    let Ok(async_master) = reg_result else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        let _ = ws
            .send(Message::Text(
                "\r\n[Terminal error: failed to register PTY]\r\n".to_string(),
            ))
            .await;
        let _ = ws.close().await;
        return;
    };
    bridge_ws_pty(ws, Arc::new(async_master), child).await;
}

#[cfg(test)]
mod tests {
    use super::is_safe_host_user;

    #[test]
    fn host_user_validation_blocks_injection_and_flags() {
        assert!(is_safe_host_user("matt"));
        assert!(is_safe_host_user("svc_user-1.0"));
        assert!(!is_safe_host_user(""));
        assert!(!is_safe_host_user("-root"));
        assert!(!is_safe_host_user(".hidden"));
        assert!(!is_safe_host_user("matt;id"));
        assert!(!is_safe_host_user("matt $(id)"));
        assert!(!is_safe_host_user(&"a".repeat(33)));
    }
}
