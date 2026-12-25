//! Shell quoting, host-namespace wrapping, persistent terminals, and background command pool.

pub(crate) const BG_OUTPUT_CAP: usize = 120_000;
pub(crate) const MAX_PERSISTENT_TERMS: usize = 32;

/// v5.5.3: hard enforcement of the file-CRUD policy — detect shell commands that
/// perform file create/read/update/delete operations so `run_command` can reject
/// them with a pointer to the dedicated file tools (which the UI diff tracker
/// requires). Conservative: only fires on unambiguous CRUD shapes.
///
/// REVIEW FIX v5.5.9 (P3-6) — SCOPE CLARIFICATION: this is a *policy* heuristic
/// for steering the agent toward the dedicated file tools (UI diff tracking),
/// NOT a security boundary. A determined caller can trivially bypass it (base64,
/// `python -c`, alternate verbs). Security confinement is enforced elsewhere
/// (path canonicalization, workspace roots); do not rely on this denylist to
/// contain hostile input.
/// v5.6.7: split a command into (code, spans) where `code` is the command text with
/// every single-quoted, double-quoted, and heredoc body replaced by spaces (byte-for-byte
/// length preserved so indices stay valid), and the returned spans list the quoted
/// regions that were masked. Masking keeps the scanner from treating `>` inside a string
/// literal, a Python/awk one-liner, or a heredoc body as real redirection.
pub(crate) fn mask_quoted_and_heredocs(cmd: &str) -> String {
    let bytes = cmd.as_bytes();
    let mut out = vec![b' '; bytes.len()];
    // v5.6.7: byte ranges masked by heredoc bodies. The default (`_`) branch must not
    // re-copy these positions from the original command text, or the masking is undone.
    let mut masked_ranges: Vec<(usize, usize)> = Vec::new();
    // Copy non-special regions verbatim; blank out quoted spans and heredoc bodies.
    let mut i = 0usize;
    while i < bytes.len() {
        // Skip bytes already masked by a heredoc body so quotes or `<<` inside
        // the heredoc cannot affect scanning of later commands.
        if let Some(&(_, end)) = masked_ranges.iter().find(|&&(s, e)| i >= s && i < e) {
            i = end;
            continue;
        }
        // v5.6.7: heredoc detection MUST run before quote masking — an opener like
        // `<<'EOF'` or `<<"EOF"` contains quote characters, and masking them first
        // would swallow the `<<` operator so the body never gets masked.
        if bytes[i] == b'<'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'<'
            && !(i + 2 < bytes.len() && bytes[i + 2] == b'<')
        {
            let mut j = i + 2;
            // Allow an optional `-` (indent-suppressing heredoc) and whitespace.
            if j < bytes.len() && bytes[j] == b'-' {
                out[j] = b' ';
                j += 1;
            }
            while j < bytes.len() && (bytes[j] as char).is_whitespace() {
                out[j] = b' ';
                j += 1;
            }
            // Consume the delimiter word, including any surrounding quotes.
            let start = j;
            while j < bytes.len()
                && !matches!(
                    bytes[j],
                    b' ' | b'\t' | b'\n' | b'\r' | b'|' | b';' | b'&' | b'>' | b'<' | b'('
                )
            {
                out[j] = b' ';
                j += 1;
            }
            let raw_delim = &cmd[start..j.min(cmd.len())];
            let delim: &str = raw_delim.trim_matches(|c| c == '\'' || c == '"' || c == '\\');
            if !delim.is_empty() {
                // Skip to the end of the line holding the `<<DELIM` opener.
                let mut k = i;
                while k < bytes.len() && bytes[k] != b'\n' {
                    k += 1;
                }
                // Mask every following line until one equals the delimiter.
                let body_start = if k < bytes.len() { k + 1 } else { bytes.len() };
                let mut line_start = body_start;
                let mut body_end = body_start;
                while line_start < bytes.len() {
                    let mut line_end = line_start;
                    while line_end < bytes.len() && bytes[line_end] != b'\n' {
                        line_end += 1;
                    }
                    let line = cmd[line_start..line_end].trim();
                    if line == delim {
                        break;
                    }
                    for b in &mut out[line_start..line_end] {
                        *b = b' ';
                    }
                    body_end = line_end;
                    line_start = line_end + 1;
                }
                if body_end > body_start {
                    masked_ranges.push((body_start, body_end));
                }
            }
            i = j;
            continue;
        }
        match bytes[i] {
            b'\'' | b'"' => {
                let quote = bytes[i];
                out[i] = b' ';
                i += 1;
                while i < bytes.len() {
                    if quote == b'"' && bytes[i] == b'\\' && i + 1 < bytes.len() {
                        out[i] = b' ';
                        out[i + 1] = b' ';
                        i += 2;
                        continue;
                    }
                    out[i] = b' ';
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'<' => {
                // A lone `<` (input redirect / process substitution): mask it so it
                // can never be mistaken for output redirection. Heredocs are already
                // handled above, so this branch only sees single-`<` cases.
                out[i] = b' ';
                i += 1;
            }
            _ => {
                out[i] = bytes[i];
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Container/image runtime binaries. Their `rm`/`rmi` operands name Docker objects
/// (containers, images), never workspace files, so they can never defeat the UI's
/// file-change tracking and must not be blocked by the file-CRUD policy.
const CONTAINER_RUNTIME_BINS: &[&str] = &["docker", "podman", "nerdctl", "docker-compose"];

/// True when the token at `idx` is a container-runtime invocation (allowing a leading
/// env assignment or `sudo`). Used to exempt `docker rm`/`docker rmi` from the
/// individual-file-removal rule.
fn is_container_runtime_token(toks: &[&str], idx: usize) -> bool {
    let base = toks[idx].rsplit('/').next().unwrap_or(toks[idx]);
    CONTAINER_RUNTIME_BINS.contains(&base)
}

fn skip_container_runtime_invocation(toks: &[&str], mut idx: usize) -> usize {
    idx += 1;
    while idx < toks.len() && toks[idx].starts_with('-') {
        let flag = toks[idx];
        idx += 1;
        if !flag.contains('=')
            && matches!(
                flag,
                "-H" | "--host"
                    | "-c"
                    | "--context"
                    | "--config"
                    | "-l"
                    | "--log-level"
                    | "-f"
                    | "--file"
                    | "-p"
                    | "--project-name"
                    | "--env-file"
                    | "--project-directory"
                    | "--profile"
            )
            && idx < toks.len()
        {
            idx += 1;
        }
    }
    if idx < toks.len() {
        let sub = toks[idx];
        if !matches!(sub, "|" | "&&" | "||" | ";") {
            idx += 1;
            if matches!(
                sub,
                "compose" | "container" | "image" | "volume" | "network" | "system" | "builder"
            ) && idx < toks.len()
                && !toks[idx].starts_with('-')
                && !matches!(toks[idx], "|" | "&&" | "||" | ";")
            {
                idx += 1;
            }
        }
    }
    idx
}

fn is_scratch_temp_target(target: &str) -> bool {
    let t = target.trim();
    t.starts_with("/tmp/")
        || t == "/tmp"
        || t.starts_with("/var/tmp/")
        || t.starts_with("$TMPDIR/")
        || t.starts_with("${TMPDIR}/")
}

pub(crate) fn detect_shell_file_crud(cmd: &str) -> Option<&'static str> {
    // v5.6.7: scan the masked text (quotes/heredoc bodies blanked) so `>` inside a
    // string literal or inline script is not mistaken for redirection.
    let masked = mask_quoted_and_heredocs(cmd);
    // v5.6.7: substring rules run on the MASKED text too, so `sed -i` / `tee ` inside
    // a quoted argument or heredoc body is not mistaken for a real write.
    let t = masked.as_str();
    let writes = [
        "sed -i",
        "sed -i ",
        "perl -i",
        "perl -pi",
        "echo >",
        "echo >>",
        "printf >",
        "tee ",
        "dd of=",
        "truncate -s",
    ];
    for w in writes {
        if t.contains(w) {
            return Some("in-place file modification (sed -i / perl -i / echo> / tee / dd)");
        }
    }
    // Redirection writes: `> file` or `>> file` to a real path. Allows /dev/null,
    // process substitution `>(...)`/`<(...)`, and heredocs `<<EOF`.
    // v5.6.7: a leading fd assignment (`1>`, `2>`) is skipped so `1>/dev/null` is
    // recognised as the allowed /dev/null target rather than a write to file `1`.
    let bytes = masked.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'>' && i + 1 < bytes.len() {
            // Skip an fd prefix directly attached to `>` (e.g. `1>`, `2>>`).
            let mut k = i;
            while k > 0 && bytes[k - 1].is_ascii_digit() {
                k -= 1;
            }
            let mut j = i + 1;
            if bytes[j] == b'>' {
                j += 1;
            }
            while j < bytes.len() && (bytes[j] as char).is_whitespace() {
                j += 1;
            }
            let target: String = bytes[j.min(bytes.len())..]
                .iter()
                .take_while(|c| {
                    !matches!(c, b' ' | b'\t' | b'&' | b'|' | b';' | b'\n' | b'<' | b'>')
                })
                .map(|c| *c as char)
                .collect();
            if !target.is_empty()
                && !target.starts_with('&')
                && !target.starts_with("/dev/")
                && !target.starts_with('(')
                && !is_scratch_temp_target(&target)
            {
                return Some("shell output redirection to a file (> / >>)");
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    // rm / mv / cp against files (allow rm -rf on non-file targets is still flagged;
    // directory removal via run_command is the documented escape hatch ONLY for
    // recursive trees, but rm of individual files must use delete_file).
    // v5.6.7: tokenise the MASKED text so `cp` appearing inside a quoted string or
    // heredoc body is not treated as a file copy.
    let cp_toks: Vec<&str> = masked.split_whitespace().collect();
    let mut i = 0usize;
    while i < cp_toks.len() {
        let base = cp_toks[i].rsplit('/').next().unwrap_or(cp_toks[i]);
        if is_container_runtime_token(&cp_toks, i) {
            i = skip_container_runtime_invocation(&cp_toks, i);
            continue;
        }
        if base == "cp" {
            let non_flags: Vec<&str> = cp_toks[i + 1..]
                .iter()
                .take_while(|t| !matches!(**t, "|" | "&&" | "||" | ";"))
                .copied()
                .filter(|t| !t.starts_with('-'))
                .collect();
            let dest_is_scratch = non_flags
                .last()
                .map(|d| is_scratch_temp_target(d))
                .unwrap_or(false);
            if !dest_is_scratch {
                return Some("file copy (cp) — use `read_file` + `create_file`");
            }
        }
        i += 1;
    }
    let toks: Vec<&str> = masked.split_whitespace().collect();
    let mut i = 0usize;
    while i < toks.len() {
        let base = toks[i].rsplit('/').next().unwrap_or(toks[i]);
        // v5.6.7: container runtimes manage Docker objects, not workspace files.
        if is_container_runtime_token(&toks, i) {
            i = skip_container_runtime_invocation(&toks, i);
            continue;
        }
        // v5.6.7: `rm -r/-rf/--recursive/-fr` targets a tree, which the file tools
        // cannot do; it stays allowed. Checked per-invocation (not by substring) so
        // an unrelated command containing the text "rm -rf" does not suppress it.
        let is_tree_rm = toks[i + 1..].iter().take(4).any(|a| {
            matches!(
                *a,
                "-r" | "-rf" | "-fr" | "-R" | "-rF" | "--recursive" | "--recursive=ask"
            )
        });
        if base == "rm" && !is_tree_rm {
            // Block when ANY non-flag argument looks like an individual workspace file.
            for arg in toks[i + 1..]
                .iter()
                .take_while(|t| !matches!(**t, "|" | "&&" | "||" | ";"))
            {
                if arg.starts_with('-') || is_scratch_temp_target(arg) {
                    continue;
                }
                let abase = arg.rsplit('/').next().unwrap_or(arg);
                if abase.contains('.') && !arg.ends_with('/') {
                    return Some("individual file removal (rm file) — use `delete_file`");
                }
            }
        }
        if base == "mv" {
            let non_flags: Vec<&str> = toks[i + 1..]
                .iter()
                .take_while(|t| !matches!(**t, "|" | "&&" | "||" | ";"))
                .copied()
                .filter(|t| !t.starts_with('-'))
                .collect();
            let all_scratch =
                !non_flags.is_empty() && non_flags.iter().all(|a| is_scratch_temp_target(a));
            if !all_scratch {
                return Some("file move/rename (mv) — use `create_file` + `delete_file`");
            }
        }
        i += 1;
    }
    None
}

pub(crate) fn kill_pgid_or_pid(pid: u32, sig: libc::c_int) {
    // Reject PID 0, PID 1 (init), and values overflowing pid_t (i32) so
    // negating `p` can never pass `0` (own process group) or `-1` (all procs).
    if pid <= 1 || pid > i32::MAX as u32 {
        return;
    }
    let p = pid as libc::pid_t;
    // SAFETY: `p` is validated to be in `2..=i32::MAX`, so `-p` targets only
    // the spawned child's dedicated process group created via `setpgid(0, 0)`.
    unsafe {
        if libc::kill(-p, sig) != 0 {
            let _ = libc::kill(p, sig);
        }
    }
}
