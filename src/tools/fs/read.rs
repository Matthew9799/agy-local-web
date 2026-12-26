//! `read_file` / `view_file` tool handler: streaming line reads, binary guard,
//! PDF/DOCX/XLSX/PPTX text extraction, and per-line length clamping.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use serde_json::Value;

use super::super::path::extract_raw_path;
use super::super::truncate_chars;
use super::common::{open_nofollow_read, parse_pos_line, MAX_READ_FILE_BYTES};

const BINARY_SNIFF_BYTES: usize = 8192;
const MAX_LINE_CHARS: usize = 2_000;
const MAX_OUTPUT_BYTES: usize = 45_000;

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn format_lines_window(
    text: &str,
    s_line: usize,
    e_line: usize,
    display_path: &str,
    label_suffix: &str,
) -> String {
    let mut total = 0usize;
    let mut out = String::new();
    let mut truncated = false;
    for (idx, raw_line) in text.lines().enumerate() {
        let lineno = idx + 1;
        total = lineno;
        if !truncated && lineno >= s_line && lineno <= e_line {
            if !out.is_empty() {
                out.push('\n');
            }
            let line_chars = raw_line.chars().count();
            if line_chars > MAX_LINE_CHARS {
                let clipped = truncate_chars(raw_line, MAX_LINE_CHARS);
                out.push_str(&format!(
                    "{lineno}: {clipped} ...[line truncated, {line_chars} chars]"
                ));
            } else {
                out.push_str(&format!("{lineno}: {raw_line}"));
            }
            if out.len() > MAX_OUTPUT_BYTES {
                out = truncate_utf8_bytes(&out, MAX_OUTPUT_BYTES);
                out.push_str("\n...[truncated]...");
                truncated = true;
            }
        }
    }
    let last_shown = e_line.min(total);
    let trunc_note = if truncated {
        "\n[Truncated at 45,000 bytes; call read_file with a narrower StartLine/EndLine range to continue.]"
            .to_string()
    } else if last_shown < total {
        format!(
            "\n[More lines remain ({last_shown}/{total}); call read_file with StartLine={} to continue.]",
            last_shown + 1
        )
    } else {
        String::new()
    };
    format!(
        "Showing lines {}-{} of {total} ({display_path}{label_suffix})\n{out}{trunc_note}",
        s_line, last_shown
    )
}

pub fn read_file_tool(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
) -> String {
    read_file_tool_for_conv(args, workspace, allow_outside_reads, db_dir, None)
}

pub fn read_file_tool_for_conv(
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    db_dir: Option<&Path>,
    current_cid: Option<&str>,
) -> String {
    let raw = extract_raw_path(args).unwrap_or("");
    let rp = match crate::tools::resolve_workspace_path_for_conv(
        raw,
        workspace,
        allow_outside_reads,
        false,
        db_dir,
        current_cid,
    ) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let Ok(sym_meta) = std::fs::symlink_metadata(&rp) else {
        return format!("Error: file not found: {}", rp.display());
    };
    if !sym_meta.is_file() {
        return format!("Error: not a regular file: {}", rp.display());
    }
    let Ok(mut f) = open_nofollow_read(&rp) else {
        return format!("Error: file not found: {}", rp.display());
    };
    let Ok(meta) = f.metadata() else {
        return format!("Error reading {}", rp.display());
    };
    if !meta.is_file() {
        return format!("Error: not a regular file: {}", rp.display());
    }
    let file_len = meta.len();
    if file_len > MAX_READ_FILE_BYTES {
        return format!(
            "Error: {} exceeds maximum readable file size ({} bytes).",
            rp.display(),
            MAX_READ_FILE_BYTES
        );
    }
    let s_line = parse_pos_line(args, &["StartLine", "start_line"], 1);
    let mut e_line = parse_pos_line(args, &["EndLine", "end_line"], s_line.saturating_add(399));
    if e_line < s_line {
        e_line = s_line.saturating_add(399);
    }
    e_line = e_line.min(s_line.saturating_add(799));

    let ext = rp
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "pdf" | "docx" | "xlsx" | "pptx") {
        drop(f);
        let extracted = crate::extract::extract_document_text(&rp, &ext, 120_000);
        if extracted.trim().is_empty() {
            return format!(
                "Error: could not extract readable text from {} ({} bytes, .{ext}).",
                rp.display(),
                file_len
            );
        }
        return format_lines_window(
            &extracted,
            s_line,
            e_line,
            &rp.display().to_string(),
            &format!(" — extracted .{ext} text"),
        );
    }

    // Sniff initial 8 KiB to reject binary files cleanly without loading the whole file.
    let mut sniff = [0u8; BINARY_SNIFF_BYTES];
    let n = match f.read(&mut sniff) {
        Ok(n) => n,
        Err(_) => return format!("Error reading {}", rp.display()),
    };
    if sniff[..n].contains(&0) {
        let mime = mime_guess::from_path(&rp)
            .first_or_octet_stream()
            .as_ref()
            .to_string();
        return format!(
            "Error: {} appears to be a binary file ({file_len} bytes, {mime}). `read_file` supports text files and PDF/DOCX/XLSX/PPTX documents.",
            rp.display()
        );
    }

    // Stream lines via BufReader so reading lines 1-50 of a multi-MB file never allocates the whole file.
    let chained = std::io::Cursor::new(sniff[..n].to_vec()).chain(f.take(MAX_READ_FILE_BYTES));
    let mut reader = BufReader::new(chained);
    let mut line_buf = Vec::new();
    let mut total = 0usize;
    let mut out = String::new();
    let mut truncated = false;
    loop {
        line_buf.clear();
        let read_n = match reader.read_until(b'\n', &mut line_buf) {
            Ok(0) => break,
            Ok(k) => k,
            Err(_) => return format!("Error reading {}", rp.display()),
        };
        let _ = read_n;
        total += 1;
        if !truncated && total >= s_line && total <= e_line {
            if line_buf.ends_with(b"\n") {
                line_buf.pop();
            }
            if line_buf.ends_with(b"\r") {
                line_buf.pop();
            }
            let line = String::from_utf8_lossy(&line_buf);
            if !out.is_empty() {
                out.push('\n');
            }
            let line_chars = line.chars().count();
            if line_chars > MAX_LINE_CHARS {
                let clipped = truncate_chars(&line, MAX_LINE_CHARS);
                out.push_str(&format!(
                    "{total}: {clipped} ...[line truncated, {line_chars} chars]"
                ));
            } else {
                out.push_str(&format!("{total}: {line}"));
            }
            if out.len() > MAX_OUTPUT_BYTES {
                out = truncate_utf8_bytes(&out, MAX_OUTPUT_BYTES);
                out.push_str("\n...[truncated]...");
                truncated = true;
            }
        }
    }

    let last_shown = e_line.min(total);
    let trunc_note = if truncated {
        "\n[Truncated at 45,000 bytes; call read_file with a narrower StartLine/EndLine range to continue.]"
            .to_string()
    } else if last_shown < total {
        format!(
            "\n[More lines remain ({last_shown}/{total}); call read_file with StartLine={} to continue.]",
            last_shown + 1
        )
    } else {
        String::new()
    };
    format!(
        "Showing lines {}-{} of {total} ({})\n{out}{trunc_note}",
        s_line,
        last_shown,
        rp.display()
    )
}
