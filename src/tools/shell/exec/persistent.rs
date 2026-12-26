//! Persistent terminal execution: exec_persistent reuses pooled interactive shells.
//! Split 1:1 from `exec.rs` (v5.22.0).

use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::config::host_exec_available;
use crate::tools::shell::scope::{PersistentTerm, ShellPool};
use crate::tools::truncate_chars;
use crate::util::lock_unpoison;

use super::super::guards::{kill_pgid_or_pid, BG_OUTPUT_CAP, MAX_PERSISTENT_TERMS};
use super::common::{append_bounded_tail, spawn_pipe_reader, wrap_host_command};

impl ShellPool {
    pub(super) fn exec_persistent(
        &self,
        pool_key: &str,
        display_tid: &str,
        cmd: &str,
        cwd: &str,
        wait_ms: u64,
    ) -> String {
        let tid = pool_key;
        let mut evicted_terms: Vec<PersistentTerm> = Vec::new();
        let exec_lock = {
            let mut pool = lock_unpoison(&self.terms);
            let needs_spawn = pool
                .get_mut(tid)
                .map(|t| t.child.try_wait().ok().flatten().is_some())
                .unwrap_or(true);
            if needs_spawn {
                pool.retain(|_, t| !matches!(t.child.try_wait(), Ok(Some(_))));
                while pool.len() >= MAX_PERSISTENT_TERMS {
                    let oldest_idle = pool
                        .iter()
                        .filter(|(k, t)| k.as_str() != tid && t.exec_lock.try_lock().is_ok())
                        .min_by_key(|(_, t)| t.last_used)
                        .map(|(k, _)| k.clone());
                    if let Some(evict_id) = oldest_idle {
                        if let Some(t) = pool.remove(&evict_id) {
                            evicted_terms.push(t);
                        }
                    } else {
                        break;
                    }
                }
                if pool.len() >= MAX_PERSISTENT_TERMS && !pool.contains_key(tid) {
                    return format!(
                        "Error: maximum of {MAX_PERSISTENT_TERMS} active persistent terminals reached."
                    );
                }
                let shell_cmd = wrap_host_command("exec /bin/bash", cwd);
                let mut c = Command::new("/bin/bash");
                c.env_clear();
                for var in [
                    "PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM", "TMPDIR", "TZ",
                ] {
                    if let Ok(val) = std::env::var(var) {
                        c.env(var, val);
                    }
                }
                c.arg("-c")
                    .arg(&shell_cmd)
                    .process_group(0)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                if !host_exec_available() && Path::new(cwd).is_dir() {
                    c.current_dir(Path::new(cwd));
                }
                if let Ok(mut child) = c.spawn() {
                    if let (Some(stdin), Some(stdout), Some(stderr)) =
                        (child.stdin.take(), child.stdout.take(), child.stderr.take())
                    {
                        let buf = Arc::new(Mutex::new(String::new()));
                        let out_notify = Arc::new((Mutex::new(()), Condvar::new()));
                        let _ = spawn_pipe_reader(Some(stdout), {
                            let b = buf.clone();
                            let n = out_notify.clone();
                            move |chunk| {
                                {
                                    let mut g = lock_unpoison(&b);
                                    append_bounded_tail(&mut g, chunk, BG_OUTPUT_CAP);
                                }
                                let _ng = lock_unpoison(&n.0);
                                n.1.notify_all();
                            }
                        });
                        let _ = spawn_pipe_reader(Some(stderr), {
                            let b = buf.clone();
                            let n = out_notify.clone();
                            move |chunk| {
                                {
                                    let mut g = lock_unpoison(&b);
                                    append_bounded_tail(&mut g, chunk, BG_OUTPUT_CAP);
                                }
                                let _ng = lock_unpoison(&n.0);
                                n.1.notify_all();
                            }
                        });
                        let lock = Arc::new(Mutex::new(()));
                        let now = Instant::now();
                        pool.insert(
                            tid.to_string(),
                            PersistentTerm {
                                child,
                                stdin: Arc::new(Mutex::new(stdin)),
                                output_buf: buf,
                                output_notify: out_notify,
                                last_cwd: cwd.to_string(),
                                created_at: now,
                                last_used: now,
                                exec_lock: lock,
                            },
                        );
                    } else {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                }
            }
            let Some(term) = pool.get(tid) else {
                return format!("Error: failed to start persistent terminal {display_tid}");
            };
            term.exec_lock.clone()
        };
        for mut old in evicted_terms {
            kill_pgid_or_pid(old.child.id(), libc::SIGKILL);
            let _ = old.child.kill();
            let _ = old.child.wait();
        }

        let _term_serialize = lock_unpoison(&exec_lock);
        let marker = format!("__AGY_DONE_{}__", Uuid::new_v4().simple());
        let (stdin_arc, output_buf, output_notify) = {
            let mut pool = lock_unpoison(&self.terms);
            let Some(term) = pool.get_mut(tid) else {
                return format!("Error: failed to start persistent terminal {display_tid}");
            };
            term.last_used = Instant::now();
            lock_unpoison(&term.output_buf).clear();
            (
                term.stdin.clone(),
                term.output_buf.clone(),
                term.output_notify.clone(),
            )
        };
        let script = format!("{cmd}\necho {marker}:$?\n");
        let write_err = {
            let mut stdin_g = lock_unpoison(&stdin_arc);
            stdin_g
                .write_all(script.as_bytes())
                .and_then(|_| stdin_g.flush())
                .err()
        };
        if let Some(e) = write_err {
            if let Some(mut dead) = lock_unpoison(&self.terms).remove(tid) {
                kill_pgid_or_pid(dead.child.id(), libc::SIGKILL);
                let _ = dead.child.kill();
                let _ = dead.child.wait();
            }
            return format!("Error writing to persistent terminal {display_tid}: {e}");
        }

        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        let mut wait_lock = lock_unpoison(&output_notify.0);
        loop {
            {
                let text = lock_unpoison(&output_buf);
                let mut matched = None;
                for (pos, _) in text.match_indices(&marker) {
                    let after = &text[pos + marker.len()..];
                    if let Some(rest) = after.strip_prefix(':') {
                        if let Some(nl_pos) = rest.find('\n') {
                            if let Ok(code) = rest[..nl_pos].trim().parse::<i32>() {
                                matched = Some((pos, code));
                            }
                        }
                    }
                }
                if let Some((pos, code)) = matched {
                    let body = text[..pos].trim_end();
                    return format!("TerminalID: {display_tid}\nExit code: {code}\n{body}");
                }
            }
            if let Some(status_opt) = {
                let mut pool = lock_unpoison(&self.terms);
                pool.get_mut(tid)
                    .and_then(|t| t.child.try_wait().ok().flatten())
            } {
                let code = status_opt.code().unwrap_or(-1);
                lock_unpoison(&self.terms).remove(tid);
                let text = lock_unpoison(&output_buf);
                return format!(
                    "TerminalID: {display_tid}\nExit code: {code}\n{}",
                    text.trim_end()
                );
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                drop(wait_lock);
                let text = lock_unpoison(&output_buf).clone();
                if let Some(mut wedged) = lock_unpoison(&self.terms).remove(tid) {
                    kill_pgid_or_pid(wedged.child.id(), libc::SIGKILL);
                    let _ = wedged.child.kill();
                    let _ = wedged.child.wait();
                }
                return format!(
                    "TerminalID: {display_tid} (timed out after {wait_ms}ms; terminal terminated and reset)\n{}",
                    truncate_chars(&text, 16_000)
                );
            };
            let slice = rem.min(Duration::from_millis(200));
            let (wl, _) = match output_notify.1.wait_timeout(wait_lock, slice) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            wait_lock = wl;
        }
    }
}
