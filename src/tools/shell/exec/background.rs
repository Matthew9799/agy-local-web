//! Background command execution: run_command_inner spawns detached commands,
//! plus status/input/terminate accessors. Split 1:1 from `exec.rs` (v5.22.0).

use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::config::host_exec_available;
use crate::tools::shell::scope::{ShellPool, TurnShellScope};
use crate::tools::truncate_chars;
use crate::util::lock_unpoison;
use serde_json::Value;

use super::super::guards::{detect_shell_file_crud, kill_pgid_or_pid};
use super::common::{
    spawn_pipe_reader_notifying, wrap_host_command, BgCmdState, BG_TASK_GRACE, MAX_BG_TASKS,
};

impl ShellPool {
    pub(super) fn run_command_inner(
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
        let done_notify = Arc::new((Mutex::new(()), Condvar::new()));
        let state = Arc::new(Mutex::new(BgCmdState {
            command: cmd.to_string(),
            owner_scope: owner_scope.to_string(),
            done: false,
            exit_code: None,
            output: String::new(),
            tail_output: String::new(),
            omitted_bytes: 0,
            stdin,
            pid: Some(pid),
            done_notify: done_notify.clone(),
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
                guard.push_output(line);
            }
        });
        let _err_handle = spawn_pipe_reader_notifying(stderr, Some(readers_done.clone()), {
            let st = state.clone();
            move |line| {
                let mut guard = lock_unpoison(&st);
                guard.push_output(line);
            }
        });

        let st_wait = state.clone();
        let notify_wait = done_notify.clone();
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
            {
                let mut guard = lock_unpoison(&st_wait);
                guard.done = true;
                guard.finished_at = Some(Instant::now());
            }
            let _n = lock_unpoison(&notify_wait.0);
            notify_wait.1.notify_all();
        });

        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        let mut wait_lock = lock_unpoison(&done_notify.0);
        loop {
            {
                let guard = lock_unpoison(&state);
                if guard.done {
                    let code = guard.exit_code.unwrap_or(-1);
                    let rendered = guard.rendered_output();
                    let mut text = format!("Command exited with status {code}.\n");
                    if !rendered.is_empty() {
                        text.push_str(&rendered);
                    } else {
                        text.push_str("(no output)");
                    }
                    drop(guard);
                    drop(wait_lock);
                    lock_unpoison(&self.bg_tasks).remove(&bg_id);
                    return (text, None);
                }
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                let guard = lock_unpoison(&state);
                let preview = guard.rendered_output();
                return (
                    format!(
                        "Command still running in background (CommandId: {bg_id}). Use `command_status` to check progress.\nOutput so far:\n{preview}"
                    ),
                    None,
                );
            };
            let (wl, _) = match done_notify.1.wait_timeout(wait_lock, rem) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            wait_lock = wl;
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
            let notify = lock_unpoison(&state).done_notify.clone();
            let deadline = Instant::now() + Duration::from_secs(wait_secs);
            let mut wl = lock_unpoison(&notify.0);
            while !lock_unpoison(&state).done {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                if rem.is_zero() {
                    break;
                }
                let (next_wl, _) = match notify.1.wait_timeout(wl, rem) {
                    Ok(pair) => pair,
                    Err(poisoned) => poisoned.into_inner(),
                };
                wl = next_wl;
            }
        }
        let g = lock_unpoison(&state);
        let st = if g.done { "done" } else { "running" };
        let rendered = g.rendered_output();
        format!(
            "CommandId: {id}\nStatus: {st}\nExitCode: {}\nOutput:\n{rendered}",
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
        Some((
            g.done,
            g.exit_code,
            truncate_chars(&g.rendered_output(), 24_000),
        ))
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
