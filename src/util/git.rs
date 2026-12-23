//! Hardened, env-cleared `git` invocations shared by `tools/diff/shell_state`
//! and `server/workspace/git`. Extracted 1:1 from those two callers (v5.23.0).

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

/// Build a `git` command with a scrubbed environment (PATH/HOME/LANG/LC_ALL/
/// TMPDIR/TZ only), no system/global config, no terminal prompt, and the
/// hardening `-c` flags. `dir` is passed as `-C <dir>`.
pub fn safe_git_command(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.env_clear();
    for var in ["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR", "TZ"] {
        if let Ok(val) = std::env::var(var) {
            c.env(var, val);
        }
    }
    c.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.pager=cat",
            "-c",
            "protocol.allow=never",
            "-c",
            "diff.external=",
            "--no-optional-locks",
            "-C",
        ])
        .arg(dir);
    c
}

/// Build a `tokio::process::Command` equivalent of `safe_git_command` for
/// async callers (same env scrubbing and hardening `-c` flags).
pub fn safe_git_command_async(dir: &std::path::Path) -> tokio::process::Command {
    let mut c = tokio::process::Command::new("git");
    c.env_clear();
    for var in ["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR", "TZ"] {
        if let Ok(val) = std::env::var(var) {
            c.env(var, val);
        }
    }
    c.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.pager=cat",
            "-c",
            "protocol.allow=never",
            "-c",
            "diff.external=",
            "--no-optional-locks",
            "-C",
        ])
        .arg(dir);
    c
}

/// Run `git <args>` in `dir`, capping stdout at `max_bytes` (killing the
/// child and returning `None` on overflow or non-zero exit).
pub fn run_git_stdout_capped(dir: &Path, args: &[&str], max_bytes: usize) -> Option<Vec<u8>> {
    let mut child = safe_git_command(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let mut bytes = Vec::new();
    let read_res = stdout.take((max_bytes + 1) as u64).read_to_end(&mut bytes);
    if read_res.is_err() || bytes.len() > max_bytes {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let status = child.wait().ok()?;
    if !status.success() {
        return None;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::safe_git_command;
    use std::path::Path;

    #[test]
    fn safe_git_command_hardens_env_and_args() {
        let cmd = safe_git_command(Path::new("/tmp"));
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|a| a == "core.fsmonitor=false"));
        assert!(args.iter().any(|a| a == "core.hooksPath=/dev/null"));
        assert!(args.iter().any(|a| a == "protocol.allow=never"));
        assert!(args.iter().any(|a| a == "diff.external="));
        assert!(args.iter().any(|a| a == "--no-optional-locks"));
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(envs
            .iter()
            .any(|(k, v)| k == "GIT_CONFIG_NOSYSTEM" && v.as_deref() == Some("1")));
        assert!(envs
            .iter()
            .any(|(k, v)| k == "GIT_CONFIG_GLOBAL" && v.as_deref() == Some("/dev/null")));
        assert!(envs
            .iter()
            .any(|(k, v)| k == "GIT_TERMINAL_PROMPT" && v.as_deref() == Some("0")));
    }
}
