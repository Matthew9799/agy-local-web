//! Shell quoting, host-command wrapping, background state, and pipe-reader helpers.
//! Split 1:1 from `exec.rs` (v5.22.0).

use std::io::Read;
use std::process::ChildStdin;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::config::{get_default_workspace, get_host_user, host_exec_available};
use crate::util::lock_unpoison;

pub const MAX_BG_TASKS: usize = 128;

pub fn sh_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    if s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

pub(super) fn is_valid_host_user(u: &str) -> bool {
    let bytes = u.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn wrap_host_command(cmd: &str, workdir: &str) -> String {
    if !host_exec_available() {
        return cmd.to_string();
    }
    let default_ws = get_default_workspace();
    let explicit_workdir = workdir.trim();
    let inner = if !explicit_workdir.is_empty() {
        format!("cd -- {} && {cmd}", sh_quote(explicit_workdir))
    } else {
        format!(
            "cd -- {} 2>/dev/null || cd -- {}; {cmd}",
            sh_quote(&default_ws),
            sh_quote(&default_ws)
        )
    };
    let host_user = get_host_user();
    let ns_exec = if !host_user.is_empty() {
        if !is_valid_host_user(&host_user) {
            return "printf '%s\\n' 'Error: invalid AGY_HOST_USER configuration' >&2; exit 1"
                .to_string();
        }
        format!(
            "nsenter --target 1 --mount --uts --ipc --net --pid -- su -s /bin/bash -c {} -- {}",
            sh_quote(&inner),
            sh_quote(&host_user)
        )
    } else {
        format!(
            "nsenter --target 1 --mount --uts --ipc --net --pid -- /bin/bash -c {}",
            sh_quote(&inner)
        )
    };
    format!(
        "if nsenter --target 1 --mount --uts --ipc --net --pid -- true 2>/dev/null; then {ns_exec}; else /bin/bash -c {}; fi",
        sh_quote(&inner)
    )
}

/// Head + rolling tail limits for background command output so verbose builds/tests
/// never lose their failure summary at the tail while keeping memory strictly bounded.
pub(super) const BG_HEAD_CAP: usize = 64_000;
pub(super) const BG_TAIL_CAP: usize = 128_000;

pub struct BgCmdState {
    pub command: String,
    pub owner_scope: String,
    pub done: bool,
    pub exit_code: Option<i32>,
    pub output: String,
    pub tail_output: String,
    pub omitted_bytes: usize,
    pub stdin: Arc<Mutex<Option<ChildStdin>>>,
    pub pid: Option<u32>,
    pub done_notify: Arc<(Mutex<()>, Condvar)>,
    /// v5.3.7: creation & finish timestamps — `sweep_bg_tasks()` prunes finished entries after BG_TASK_GRACE.
    pub created_at: Instant,
    pub finished_at: Option<Instant>,
}

impl BgCmdState {
    pub(super) fn push_output(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        if self.tail_output.is_empty() && self.omitted_bytes == 0 {
            if self.output.len() + chunk.len() <= BG_HEAD_CAP {
                self.output.push_str(chunk);
                return;
            }
            let rem = BG_HEAD_CAP.saturating_sub(self.output.len());
            let mut split = rem.min(chunk.len());
            while split > 0 && !chunk.is_char_boundary(split) {
                split -= 1;
            }
            self.output.push_str(&chunk[..split]);
            let rest = &chunk[split..];
            if !rest.is_empty() {
                self.push_tail(rest);
            }
        } else {
            self.push_tail(chunk);
        }
    }

    fn push_tail(&mut self, chunk: &str) {
        self.tail_output.push_str(chunk);
        if self.tail_output.len() > BG_TAIL_CAP {
            let target_drop = self.tail_output.len().saturating_sub(BG_TAIL_CAP);
            let mut drop_at = target_drop;
            while drop_at < self.tail_output.len() && !self.tail_output.is_char_boundary(drop_at) {
                drop_at += 1;
            }
            self.omitted_bytes = self.omitted_bytes.saturating_add(drop_at);
            self.tail_output.drain(..drop_at);
        }
    }

    pub(super) fn rendered_output(&self) -> String {
        if self.tail_output.is_empty() && self.omitted_bytes == 0 {
            return self.output.clone();
        }
        if self.omitted_bytes == 0 {
            let mut combined = String::with_capacity(self.output.len() + self.tail_output.len());
            combined.push_str(&self.output);
            combined.push_str(&self.tail_output);
            return combined;
        }
        format!(
            "{}\n\n[... {} bytes omitted from live shell buffer ...]\n\n{}",
            self.output, self.omitted_bytes, self.tail_output
        )
    }
}

/// Finished bg commands / idle persistent terminals older than this are pruned (1h window).
pub(super) const BG_TASK_GRACE: Duration = Duration::from_secs(3600);
/// Hard wall-clock cap for detached background commands before `sweep_bg_tasks()` terminates them (6h).
pub(super) const BG_MAX_RUNTIME: Duration = Duration::from_secs(6 * 3600);

pub(super) fn spawn_pipe_reader_notifying<R, F>(
    pipe: Option<R>,
    done_signal: Option<Arc<(Mutex<usize>, Condvar)>>,
    mut append_chunk: F,
) -> Option<std::thread::JoinHandle<()>>
where
    R: Read + Send + 'static,
    F: FnMut(&str) + Send + 'static,
{
    let mut pipe = pipe?;
    if let Some(ref sig) = done_signal {
        let mut count = lock_unpoison(&sig.0);
        *count += 1;
    }
    Some(std::thread::spawn(move || {
        struct DoneGuard(Option<Arc<(Mutex<usize>, Condvar)>>);
        impl Drop for DoneGuard {
            fn drop(&mut self) {
                if let Some(sig) = self.0.take() {
                    let mut count = lock_unpoison(&sig.0);
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        sig.1.notify_all();
                    }
                }
            }
        }
        let _guard = DoneGuard(done_signal);
        let mut buf = [0u8; 4096];
        let mut pending: Vec<u8> = Vec::new();
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => {
                    if !pending.is_empty() {
                        let tail = String::from_utf8_lossy(&pending).into_owned();
                        append_chunk(&tail);
                    }
                    break;
                }
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    let mut chunk = String::new();
                    while !pending.is_empty() {
                        match std::str::from_utf8(&pending) {
                            Ok(s) => {
                                chunk.push_str(s);
                                pending.clear();
                                break;
                            }
                            Err(e) => {
                                let valid = e.valid_up_to();
                                if valid > 0 {
                                    if let Ok(s) = std::str::from_utf8(&pending[..valid]) {
                                        chunk.push_str(s);
                                    }
                                }
                                if let Some(bad_len) = e.error_len() {
                                    chunk.push('\u{FFFD}');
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
                    if !chunk.is_empty() {
                        append_chunk(&chunk);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }))
}

pub(super) fn spawn_pipe_reader<R, F>(
    pipe: Option<R>,
    append_chunk: F,
) -> Option<std::thread::JoinHandle<()>>
where
    R: Read + Send + 'static,
    F: FnMut(&str) + Send + 'static,
{
    spawn_pipe_reader_notifying(pipe, None, append_chunk)
}

pub(super) fn append_bounded_tail(buf: &mut String, chunk: &str, cap: usize) {
    buf.push_str(chunk);
    if buf.len() > cap {
        let target_drop = buf.len().saturating_sub(cap / 2);
        let mut drop_at = target_drop;
        while drop_at < buf.len() && !buf.is_char_boundary(drop_at) {
            drop_at += 1;
        }
        buf.drain(..drop_at);
    }
}
