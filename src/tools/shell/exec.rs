//! Shell execution: persistent terminals, background tasks, and command execution.
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use serde_json::Value;
use uuid::Uuid;
use crate::config::{get_default_workspace, get_host_user, host_exec_available};
use crate::util::lock_unpoison;
use crate::tools::truncate_chars;
use super::guards::{detect_shell_file_crud, mask_quoted_and_heredocs, BG_OUTPUT_CAP, MAX_PERSISTENT_TERMS, kill_pgid_or_pid};
use super::scope::{PersistentTerm, ShellPool, TurnShellScope};
const MAX_BG_TASKS: usize = 128;

/// Shell-quote a single argument safely for `/bin/bash`.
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

fn is_valid_host_user(u: &str) -> bool {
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

pub struct BgCmdState {
    pub command: String,
    pub owner_scope: String,
    pub done: bool,
    pub exit_code: Option<i32>,
    pub output: String,
    pub stdin: Arc<Mutex<Option<ChildStdin>>>,
    pub pid: Option<u32>,
    /// v5.3.7: creation & finish timestamps — `sweep_bg_tasks()` prunes finished entries after BG_TASK_GRACE.
    pub created_at: Instant,
    pub finished_at: Option<Instant>,
}

/// Finished bg commands / idle persistent terminals older than this are pruned (1h window).
const BG_TASK_GRACE: Duration = Duration::from_secs(3600);
/// Hard wall-clock cap for detached background commands before `sweep_bg_tasks()` terminates them (6h).
const BG_MAX_RUNTIME: Duration = Duration::from_secs(6 * 3600);

fn spawn_pipe_reader_notifying<R, F>(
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

fn spawn_pipe_reader<R, F>(pipe: Option<R>, append_chunk: F) -> Option<std::thread::JoinHandle<()>>
where
    R: Read + Send + 'static,
    F: FnMut(&str) + Send + 'static,
{
    spawn_pipe_reader_notifying(pipe, None, append_chunk)
}

fn append_bounded_tail(buf: &mut String, chunk: &str, cap: usize) {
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

impl ShellPool {
    /// Prune finished bg tasks older than the grace window and exited/idle persistent terminals.
    pub fn sweep_bg_tasks(&self) {
        let expired_running: Vec<String> = {
            let mut pool = lock_unpoison(&self.bg_tasks);
            let mut kill_ids = Vec::new();
            pool.retain(|id, s| {
                let g = lock_unpoison(s);
                if g.done {
                    return g.finished_at.unwrap_or(g.created_at).elapsed() < BG_TASK_GRACE;
                }
                if g.created_at.elapsed() >= BG_MAX_RUNTIME {
                    kill_ids.push(id.clone());
                }
                true
            });
            kill_ids
        };
        for id in expired_running {
            self.terminate_bg(&id);
        }

        let mut terms_to_kill: Vec<PersistentTerm> = Vec::new();
        {
            let mut terms = lock_unpoison(&self.terms);
            let mut expired_tids = Vec::new();
            terms.retain(|tid, t| {
                if matches!(t.child.try_wait(), Ok(Some(_))) {
                    return false;
                }
                if t.last_used.elapsed() >= BG_TASK_GRACE {
                    expired_tids.push(tid.clone());
                }
                true
            });
            for tid in expired_tids {
                if let Some(t) = terms.remove(&tid) {
                    terms_to_kill.push(t);
                }
            }
        }
        for mut t in terms_to_kill {
            let pid = t.child.id();
            kill_pgid_or_pid(pid, libc::SIGKILL);
            let _ = t.child.kill();
            let _ = t.child.wait();
        }
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn kill_term(&self, tid: &str) {
        if let Some(mut t) = lock_unpoison(&self.terms).remove(tid) {
            let pid = t.child.id();
            kill_pgid_or_pid(pid, libc::SIGKILL);
            let _ = t.child.kill();
            let _ = t.child.wait();
        }
    }

    pub fn run_command(
        &self,
        args: &Value,
        workspace: &str,
        default_persistent_id: Option<&str>,
    ) -> (String, Option<String>) {
        self.run_command_inner(args, workspace, default_persistent_id, None)
    }

    pub fn run_command_with_turn_scope(
        &self,
        args: &Value,
        workspace: &str,
        default_persistent_id: Option<&str>,
        turn_scope: Option<&mut TurnShellScope>,
    ) -> (String, Option<String>) {
        self.run_command_inner(args, workspace, default_persistent_id, turn_scope)
    }

    fn run_command_inner(
        &self,
        args: &Value,
        workspace: &str,
        default_persistent_id: Option<&str>,
        turn_scope: Option<&mut TurnShellScope>,
    ) -> (String, Option<String>) {
        let cmd = args
            .get("CommandLine")
            .or_else(|| args.get("command"))
            .or_else(|| args.get("cmd"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if cmd.is_empty() {
            return ("Error: CommandLine is required.".to_string(), None);
        }
        // v5.5.3: strict file-CRUD policy enforcement — shell file mutations are
        // rejected so the UI diff tracker always sees edits. Directory-level
        // operations (mkdir/rmdir/rm -rf trees/chmod/chown/git) remain allowed.
        if let Some(shape) = detect_shell_file_crud(cmd) {
            return (
                format!(
                    "Error: run_command may NOT perform file CRUD ({shape}). The UI's change tracking only sees dedicated file-tool edits. Use `create_file` (create/overwrite/append), `edit_file` (Target->Replacement edits), `delete_file` (single files), `read_file`, or `list_directory` instead. Directory operations (mkdir, rmdir, chmod, tree removal of build artifacts) are still allowed here."
                ),
                None,
            );
        }
        let explicit_cwd = args
            .get("Cwd")
            .or_else(|| args.get("cwd"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let cwd_buf = if let Some(raw_cwd) = explicit_cwd {
            let p = Path::new(raw_cwd);
            let resolved = if p.is_absolute() {
                p.to_path_buf()
            } else {
                Path::new(workspace).join(p)
            };
            if !host_exec_available() && !resolved.is_dir() {
                return (
                    format!(
                        "Error: Cwd does not exist or is not a directory: {}",
                        resolved.display()
                    ),
                    None,
                );
            }
            resolved
        } else {
            Path::new(workspace).to_path_buf()
        };
        let cwd_owned = cwd_buf.to_string_lossy().into_owned();
        let cwd = cwd_owned.as_str();
        let wait_ms = args
            .get("WaitMsBeforeAsync")
            .or_else(|| args.get("wait_ms"))
            .and_then(|v| v.as_u64())
            .unwrap_or(45_000)
            .clamp(200, 180_000);
        let req_tid = args
            .get("RequestedTerminalID")
            .or_else(|| args.get("terminal_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let run_persistent = args
            .get("RunPersistent")
            .or_else(|| args.get("run_persistent"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || req_tid.is_some();

        let owner_scope = turn_scope.as_deref().map(|s| s.owner_scope()).unwrap_or("");
        if run_persistent {
            let tid = req_tid
                .or(default_persistent_id)
                .map(|s| s.to_string())
                .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
            let scoped_tid = if owner_scope.is_empty() {
                tid.clone()
            } else {
                format!("{owner_scope}\0{tid}")
            };
            let out = self.exec_persistent(&scoped_tid, &tid, cmd, cwd, wait_ms);
            return (out, Some(tid));
        }

        let wrapped = wrap_host_command(cmd, if explicit_cwd.is_some() { cwd } else { "" });
        let mut command = Command::new("/bin/bash");
        command.env_clear();
        for var in [
            "PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM", "TMPDIR", "TZ",
        ] {
            if let Ok(val) = std::env::var(var) {
                command.env(var, val);
            }
        }
        command
            .arg("-lc")
            .arg(&wrapped)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if Path::new(cwd).is_dir() {
            command.current_dir(Path::new(cwd));
        }
        {
            let mut pool = lock_unpoison(&self.bg_tasks);
            pool.retain(|_, s| {
                let g = lock_unpoison(s);
                !g.done || g.finished_at.unwrap_or(g.created_at).elapsed() < BG_TASK_GRACE
            });
            while pool.len() >= MAX_BG_TASKS {
                let oldest_done = pool
                    .iter()
                    .filter_map(|(k, s)| {
                        let g = lock_unpoison(s);
                        if g.done {
                            Some((k.clone(), g.finished_at.unwrap_or(g.created_at)))
                        } else {
                            None
                        }
                    })
                    .min_by_key(|(_, ts)| *ts)
                    .map(|(k, _)| k);
                if let Some(k) = oldest_done {
                    pool.remove(&k);
                } else {
                    return (
                        format!(
                            "Error: maximum of {MAX_BG_TASKS} active background commands reached."
                        ),
                        None,
                    );
                }
            }
        }
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) => return (format!("Error starting command: {e}"), None),
        };

        let bg_id = Uuid::new_v4().simple().to_string();
        let pid = child.id();
        let stdin = Arc::new(Mutex::new(child.stdin.take()));
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let state = Arc::new(Mutex::new(BgCmdState {
            command: cmd.to_string(),
            owner_scope: owner_scope.to_string(),
            done: false,
            exit_code: None,
            output: String::new(),
            stdin,
            pid: Some(pid),
            created_at: Instant::now(),
            finished_at: None,
        }));
        lock_unpoison(&self.bg_tasks).insert(bg_id.clone(), state.clone());
        if let Some(scope) = turn_scope {
            scope.register_bg(&bg_id);
        }

        let readers_done = Arc::new((Mutex::new(0usize), Condvar::new()));
        let _out_handle = spawn_pipe_reader_notifying(stdout, Some(readers_done.clone()), {
            let st = state.clone();
            move |line| {
                let mut guard = lock_unpoison(&st);
                if guard.output.len() < BG_OUTPUT_CAP {
                    guard.output.push_str(line);
                }
            }
        });
        let _err_handle = spawn_pipe_reader_notifying(stderr, Some(readers_done.clone()), {
            let st = state.clone();
            move |line| {
                let mut guard = lock_unpoison(&st);
                if guard.output.len() < BG_OUTPUT_CAP {
                    guard.output.push_str(line);
                }
            }
        });

        let st_wait = state.clone();
        std::thread::spawn(move || {
            let exit = child.wait().ok().and_then(|s| s.code());
            // Clear PID and close stdin immediately after wait() returns to avoid PID reuse kills.
            {
                let mut guard = lock_unpoison(&st_wait);
                guard.pid = None;
                guard.exit_code = exit;
                *lock_unpoison(&guard.stdin) = None;
            }
            // Wait briefly for pipe readers to drain trailing output without hanging forever
            // if a grandchild process inherited and kept stdout/stderr open.
            let drain_deadline = Instant::now() + Duration::from_millis(500);
            let mut count = lock_unpoison(&readers_done.0);
            while *count > 0 {
                let Some(rem) = drain_deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                if rem.is_zero() {
                    break;
                }
                let (c, res) = match readers_done.1.wait_timeout(count, rem) {
                    Ok(pair) => pair,
                    Err(poisoned) => poisoned.into_inner(),
                };
                count = c;
                if res.timed_out() {
                    break;
                }
            }
            drop(count);
            let mut guard = lock_unpoison(&st_wait);
            guard.done = true;
            guard.finished_at = Some(Instant::now());
        });

        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            {
                let guard = lock_unpoison(&state);
                if guard.done {
                    let code = guard.exit_code.unwrap_or(-1);
                    let mut text = format!("Command exited with status {code}.\n");
                    if !guard.output.is_empty() {
                        text.push_str(&truncate_chars(&guard.output, 32_000));
                    } else {
                        text.push_str("(no output)");
                    }
                    drop(guard);
                    lock_unpoison(&self.bg_tasks).remove(&bg_id);
                    return (text, None);
                }
            }
            if Instant::now() >= deadline {
                let guard = lock_unpoison(&state);
                let preview = truncate_chars(&guard.output, 16_000);
                return (
                    format!(
                        "Command still running in background (CommandId: {bg_id}). Use `command_status` to check progress.\nOutput so far:\n{preview}"
                    ),
                    None,
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn exec_persistent(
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
                        let _ = spawn_pipe_reader(Some(stdout), {
                            let b = buf.clone();
                            move |chunk| {
                                let mut g = lock_unpoison(&b);
                                append_bounded_tail(&mut g, chunk, BG_OUTPUT_CAP);
                            }
                        });
                        let _ = spawn_pipe_reader(Some(stderr), {
                            let b = buf.clone();
                            move |chunk| {
                                let mut g = lock_unpoison(&b);
                                append_bounded_tail(&mut g, chunk, BG_OUTPUT_CAP);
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
        let (stdin_arc, output_buf) = {
            let mut pool = lock_unpoison(&self.terms);
            let Some(term) = pool.get_mut(tid) else {
                return format!("Error: failed to start persistent terminal {tid}");
            };
            term.last_used = Instant::now();
            lock_unpoison(&term.output_buf).clear();
            (term.stdin.clone(), term.output_buf.clone())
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
            return format!("Error writing to persistent terminal {tid}: {e}");
        }

        let deadline = Instant::now() + Duration::from_millis(wait_ms);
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
                    return format!(
                        "TerminalID: {tid}\nExit code: {code}\n{}",
                        truncate_chars(body, 32_000)
                    );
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
                    "TerminalID: {tid}\nExit code: {code}\n{}",
                    truncate_chars(text.trim_end(), 32_000)
                );
            }
            if Instant::now() >= deadline {
                let text = lock_unpoison(&output_buf).clone();
                if let Some(mut wedged) = lock_unpoison(&self.terms).remove(tid) {
                    kill_pgid_or_pid(wedged.child.id(), libc::SIGKILL);
                    let _ = wedged.child.kill();
                    let _ = wedged.child.wait();
                }
                return format!(
                    "TerminalID: {tid} (timed out after {wait_ms}ms; terminal terminated and reset)\n{}",
                    truncate_chars(&text, 16_000)
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn command_status(&self, args: &Value) -> String {
        self.command_status_scoped(args, "")
    }

    pub fn command_status_scoped(&self, args: &Value, owner_scope: &str) -> String {
        let id = args
            .get("CommandId")
            .or_else(|| args.get("command_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let Some(state) = lock_unpoison(&self.bg_tasks).get(id).cloned() else {
            return format!("Error: unknown CommandId '{id}'");
        };
        if !owner_scope.is_empty() {
            let own = lock_unpoison(&state).owner_scope.clone();
            if !own.is_empty() && own != owner_scope {
                return format!("Error: unknown CommandId '{id}'");
            }
        }
        let wait_secs = args
            .get("WaitDurationSeconds")
            .and_then(|v| v.as_u64())
            .unwrap_or(15)
            .min(120);
        if wait_secs > 0 {
            let deadline = Instant::now() + Duration::from_secs(wait_secs);
            while Instant::now() < deadline {
                if lock_unpoison(&state).done {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let g = lock_unpoison(&state);
        let st = if g.done { "done" } else { "running" };
        let tail = truncate_chars(&g.output, 24_000);
        format!(
            "CommandId: {id}\nStatus: {st}\nExitCode: {}\nOutput:\n{tail}",
            g.exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "running".to_string())
        )
    }

    pub fn send_command_input(&self, args: &Value) -> String {
        self.send_command_input_scoped(args, "")
    }

    pub fn send_command_input_scoped(&self, args: &Value, owner_scope: &str) -> String {
        let id = args
            .get("CommandId")
            .or_else(|| args.get("command_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let Some(state) = lock_unpoison(&self.bg_tasks).get(id).cloned() else {
            return format!("Error: unknown CommandId '{id}'");
        };
        if !owner_scope.is_empty() {
            let own = lock_unpoison(&state).owner_scope.clone();
            if !own.is_empty() && own != owner_scope {
                return format!("Error: unknown CommandId '{id}'");
            }
        }
        let terminate = args
            .get("Terminate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if terminate {
            if self.terminate_bg(id) {
                return format!("Sent SIGTERM to command {id}.");
            }
            return format!("Command {id} has already finished.");
        }
        if let Some(shape) =
            detect_shell_file_crud(args.get("Input").and_then(|v| v.as_str()).unwrap_or(""))
        {
            return format!(
                "Error: send_command_input may NOT perform file CRUD ({shape}). Use the dedicated file tools (`create_file`, `edit_file`, `delete_file`) instead."
            );
        }
        let stdin_arc = lock_unpoison(&state).stdin.clone();
        let input = args.get("Input").and_then(|v| v.as_str()).unwrap_or("");
        let mut stdin_guard = lock_unpoison(&stdin_arc);
        if let Some(stdin) = stdin_guard.as_mut() {
            if let Err(e) = stdin
                .write_all(input.as_bytes())
                .and_then(|_| stdin.flush())
            {
                return format!("Error sending input: {e}");
            }
            return format!("Sent {} bytes to command {id}.", input.len());
        }
        format!("Command {id} stdin is closed.")
    }

    pub fn bg_status_snapshot(&self, id: &str) -> Option<(bool, Option<i32>, String)> {
        let state = lock_unpoison(&self.bg_tasks).get(id).cloned()?;
        let g = lock_unpoison(&state);
        Some((g.done, g.exit_code, truncate_chars(&g.output, 24_000)))
    }

    pub fn terminate_turn_bg(&self, turn_id: &str) -> usize {
        let ids: Vec<String> = match lock_unpoison(&self.turn_bg).get(turn_id) {
            Some(set) => set.iter().cloned().collect(),
            None => return 0,
        };
        let mut killed = 0usize;
        for id in ids {
            if self.terminate_bg(&id) {
                killed += 1;
            }
        }
        if let Ok(mut guard) = self.turn_bg.lock() {
            guard.remove(turn_id);
        }
        killed
    }

    pub fn terminate_bg(&self, id: &str) -> bool {
        let Some(state) = lock_unpoison(&self.bg_tasks).get(id).cloned() else {
            return false;
        };
        let pid_opt = {
            let g = lock_unpoison(&state);
            if !g.done {
                g.pid
            } else {
                None
            }
        };
        if let Some(pid) = pid_opt {
            kill_pgid_or_pid(pid, libc::SIGTERM);
            // Escalate to SIGKILL after a short grace period if the process ignores SIGTERM.
            let st_esc = state.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(750));
                let g = lock_unpoison(&st_esc);
                if !g.done && g.pid == Some(pid) {
                    kill_pgid_or_pid(pid, libc::SIGKILL);
                }
            });
            true
        } else {
            false
        }
    }
}
