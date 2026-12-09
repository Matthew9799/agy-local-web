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
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::config::{get_default_workspace, get_host_user, host_exec_available};
use crate::tools::sh_quote;

struct PtyFds {
    master: OwnedFd,
    slave: OwnedFd,
}

fn open_pty_pair() -> std::io::Result<PtyFds> {
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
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
    let flags = unsafe { libc::fcntl(master, libc::F_GETFL) };
    if flags >= 0 {
        unsafe { libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }
    Ok(PtyFds {
        master: unsafe { OwnedFd::from_raw_fd(master) },
        slave: unsafe { OwnedFd::from_raw_fd(slave) },
    })
}

fn set_winsize(fd: RawFd, cols: u16, rows: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(fd, libc::TIOCSWINSZ, &ws);
    }
}

pub async fn handle_terminal_ws(ws: WebSocket, cwd: String) {
    let default_ws = get_default_workspace();
    let workdir = if !cwd.is_empty() && Path::new(&cwd).is_dir() {
        cwd
    } else if Path::new(&default_ws).is_dir() {
        default_ws.clone()
    } else {
        "/".to_string()
    };

    let Ok(fds) = open_pty_pair() else {
        return;
    };
    let slave_raw = fds.slave.as_raw_fd();

    let mut cmd = if host_exec_available() {
        let host_user = get_host_user();
        let inner = format!(
            "cd {} 2>/dev/null || cd {}; exec /bin/bash -i",
            sh_quote(&workdir),
            sh_quote(&default_ws)
        );
        let mut c = Command::new("nsenter");
        c.args(["--target", "1", "--mount", "--uts", "--ipc", "--net", "--pid", "--"]);
        if !host_user.is_empty() {
            c.args(["su", "-s", "/bin/bash", &host_user, "-c", &inner]);
        } else {
            c.args(["/bin/bash", "-c", &inner]);
        }
        c
    } else {
        let mut c = Command::new("/bin/bash");
        c.arg("-i");
        c
    };

    let stdin_fd = unsafe { OwnedFd::from_raw_fd(libc::dup(slave_raw)) };
    let stdout_fd = unsafe { OwnedFd::from_raw_fd(libc::dup(slave_raw)) };
    let stderr_fd = unsafe { OwnedFd::from_raw_fd(libc::dup(slave_raw)) };

    cmd.current_dir(&workdir)
        .env("TERM", "xterm-256color")
        .stdin(Stdio::from(stdin_fd))
        .stdout(Stdio::from(stdout_fd))
        .stderr(Stdio::from(stderr_fd));

    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0);
            Ok(())
        });
    }

    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    drop(fds.slave);

    // Audit L1 fix (v5.1.1): AsyncFd::with_interest is deprecated upstream as
    // unsound (lack of I/O safety). register_with_interest is the supported
    // replacement; the master fd has a single owner here (the AsyncFd), and the
    // raw fd used for writes / TIOCSWINSZ is borrowed from it, so the fd can
    // never be closed out from under a live owner (no fd-reuse race).
    let reg_result = unsafe { AsyncFd::register_with_interest(fds.master, Interest::READABLE) };
    let Ok(async_master) = reg_result else {
        let _ = child.kill().await;
        return;
    };
    let master_raw = async_master.get_ref().as_raw_fd();
    let async_master = Arc::new(async_master);

    let (ws_tx, mut ws_rx) = ws.split();
    let ws_tx = Arc::new(Mutex::new(ws_tx));

    let master_read = async_master.clone();
    let tx_read = ws_tx.clone();
    let pump = tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            let Ok(mut guard) = master_read.readable().await else {
                break;
            };
            match guard.try_io(|inner| {
                let fd = inner.get_ref().as_raw_fd();
                let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                if n < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => {
                    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let mut sender = tx_read.lock().await;
                    if sender.send(Message::Text(text)).await.is_err() {
                        break;
                    }
                }
                Ok(Err(_)) => break,
                Err(_would_block) => continue,
            }
        }
        let _ = tx_read.lock().await.close().await;
    });

    while let Some(Ok(msg)) = ws_rx.next().await {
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
                let bytes = txt.as_bytes();
                let mut written = 0;
                while written < bytes.len() {
                    let rc = unsafe {
                        libc::write(
                            master_raw,
                            bytes[written..].as_ptr() as *const libc::c_void,
                            bytes.len() - written,
                        )
                    };
                    if rc <= 0 {
                        break;
                    }
                    written += rc as usize;
                }
            }
            Message::Binary(bin) => {
                let _ = unsafe {
                    libc::write(master_raw, bin.as_ptr() as *const libc::c_void, bin.len())
                };
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    pump.abort();
    if let Some(pid) = child.id() {
        unsafe {
            let pgid = libc::getpgid(pid as i32);
            if pgid > 0 {
                libc::killpg(pgid, libc::SIGTERM);
            } else {
                libc::kill(pid as i32, libc::SIGTERM);
            }
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await;
        let _ = child.kill().await;
    }
}
