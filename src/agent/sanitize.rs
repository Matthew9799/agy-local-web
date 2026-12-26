//! Stream prefix filtering and defense-in-depth scrubbing for leaked tool calls, thinking tags, and chat title metadata.

use crate::tools::truncate_chars;

use super::live_turn::LiveTurn;

/// Defang delimiter-escape tags, fake harness/system XML tags, and forged
/// line-start runtime notices inside untrusted data (tool output, stored
/// notes, personas, resume notes, attached files, referenced chats).
/// Preserves code lines verbatim so exact `edit_file` matching stays intact.
pub fn neutralize_harness_tags(body: &str) -> String {
    static DEFANG_TAG_RX: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static DEFANG_NOTICE_RX: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let tag_rx = DEFANG_TAG_RX.get_or_init(|| {
        regex::Regex::new(
            r"(?i)<\s*(/?)\s*(agy_harness_notice|untrusted_tool_output(?:_[a-z0-9]+)?|untrusted_mcp_output|tool_call|function|parameter|system|trust_hierarchy|calibration|communication|mandatory_notes|session_context|session_metadata|persona|resume_note|durable_lessons|shared_skills|initial_user_request|preserved_user_messages|compacted_work_summary)\b",
        )
        .unwrap()
    });
    let notice_rx = DEFANG_NOTICE_RX.get_or_init(|| {
        regex::Regex::new(
            r"(?im)^([ \t]*)(System notice:|\[PLAN RE-ANCHOR\]|\[LOOP-RECOVERY NOTICE\]|\[LOOP RECOVERY\]|\[Plan sync\b|\[Progress check\b|Circuit breaker(?: warning)?:)",
        )
        .unwrap()
    });
    let step1 = tag_rx.replace_all(body, "< $1$2");
    notice_rx.replace_all(&step1, "$1> $2").into_owned()
}

/// Neutralize `<agy_harness_notice>` tags inside direct user chat messages
/// (`PATCH-1`) so user input cannot spoof Level-1 platform harness notices
/// while leaving normal user prose/code untouched.
pub fn neutralize_user_harness_tags(user_text: &str) -> String {
    static USER_HARNESS_RX: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let rx = USER_HARNESS_RX
        .get_or_init(|| regex::Regex::new(r"(?i)<\s*(/?)\s*agy_harness_notice\b").unwrap());
    rx.replace_all(user_text, "< $1agy_harness_notice")
        .into_owned()
}

/// Wrap an authoritative runtime harness notice in the reserved Level-1
/// `<agy_harness_notice>` channel (defanged from all user & untrusted inputs).
pub fn format_harness_notice(body: &str) -> String {
    format!(
        "<agy_harness_notice>\n{}\n</agy_harness_notice>",
        body.trim()
    )
}

/// Spotlighting wrapper for untrusted external/file/shell/MCP outputs sent to the LLM.
/// Defangs delimiter-escape and fake tool/system/harness XML tags while keeping body
/// lines intact so exact text matching for `edit_file` still works verbatim.
pub fn wrap_untrusted_output(source: &str, body: &str) -> String {
    wrap_untrusted_output_with_nonce(source, body, None)
}

/// Nonce-aware spotlighting wrapper (`M08`/`M09`). Passing a session-scoped nonce on
/// remote profiles defeats memorized static closing tags while preserving intra-session
/// KV cache reuse; local quantized profiles keep `nonce = None` for golden-slot reuse.
pub fn wrap_untrusted_output_with_nonce(source: &str, body: &str, nonce: Option<&str>) -> String {
    let safe_body = neutralize_harness_tags(body);
    let safe_src: String = source
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    match nonce.filter(|n| !n.is_empty()) {
        Some(n) => {
            let safe_nonce: String = n
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(16)
                .collect();
            if safe_nonce.is_empty() {
                format!(
                    "<untrusted_tool_output source=\"{safe_src}\">\n{safe_body}\n</untrusted_tool_output>"
                )
            } else {
                let tag = format!("untrusted_tool_output_{safe_nonce}");
                let safe_nonce_body =
                    match regex::Regex::new(&format!("(?i){}", regex::escape(&tag))) {
                        Ok(rx) => rx
                            .replace_all(&safe_body, "untrusted_tool_output_redacted")
                            .into_owned(),
                        Err(_) => safe_body.replace(&tag, "untrusted_tool_output_redacted"),
                    };
                format!("<{tag} source=\"{safe_src}\">\n{safe_nonce_body}\n</{tag}>")
            }
        }
        None => format!(
            "<untrusted_tool_output source=\"{safe_src}\">\n{safe_body}\n</untrusted_tool_output>"
        ),
    }
}

/// Cap oversized LLM-facing tool output while keeping ~65% head + ~35% tail,
/// an explicit omitted-character notice, AND up to 20 high-signal diagnostic
/// lines extracted from the omitted middle with original 1-based line numbers
/// (`M21`/`M30` + Mistral Vibe log-retention principle). Leaves outputs within
/// `max_chars` byte-identical. UI previews keep their own path.
pub fn cap_llm_tool_output(body: &str, max_chars: usize) -> String {
    let total = body.chars().count();
    if max_chars == 0 || total <= max_chars {
        return body.to_string();
    }
    let head_chars = (max_chars * 13) / 20;
    let tail_chars = max_chars
        .saturating_sub(head_chars)
        .max(max_chars / 4)
        .min(total.saturating_sub(head_chars));
    let head: String = body.chars().take(head_chars).collect();
    let tail: String = body
        .chars()
        .skip(total.saturating_sub(tail_chars))
        .collect();
    let omitted = total.saturating_sub(head_chars + tail_chars);
    let head_end_byte = floor_char_boundary(body, head.len());
    let tail_start_byte = body.len().saturating_sub(tail.len());
    let mut diag_lines: Vec<String> = Vec::new();
    if head_end_byte < tail_start_byte {
        let start_line_no = body[..head_end_byte].matches('\n').count() + 1;
        let middle = &body[head_end_byte..tail_start_byte];
        let mut seen = std::collections::HashSet::new();
        for (offset, raw_line) in middle.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let low = line.to_ascii_lowercase();
            let is_signal = low.contains("error[")
                || low.contains("error:")
                || low.contains("fail ")
                || low.contains("failed")
                || low.contains("panicked at")
                || low.contains("traceback")
                || low.contains("exception:")
                || low.contains("syntaxerror")
                || low.contains("cannot find")
                || low.contains("assertion");
            if is_signal {
                let clipped = truncate_chars(line, 180);
                if seen.insert(clipped.clone()) {
                    diag_lines.push(format!("  L{}: {clipped}", start_line_no + offset));
                    if diag_lines.len() >= 20 {
                        break;
                    }
                }
            }
        }
    }
    let diag_block = if diag_lines.is_empty() {
        String::new()
    } else {
        format!("\nOmitted-middle diagnostics:\n{}", diag_lines.join("\n"))
    };
    format!(
        "{head}\n\n[... output truncated for context hygiene: {omitted} chars omitted out of {total} total ...]{diag_block}\n\n{tail}"
    )
}

/// Return the largest prefix of `s` that ends on a UTF-8 char boundary at or before `pos`.
pub fn floor_char_boundary(s: &str, pos: usize) -> usize {
    let mut p = pos.min(s.len());
    while p > 0 && !s.is_char_boundary(p) {
        p -= 1;
    }
    p
}

/// True when `text` contains a (possibly partial) leaked tool-call XML fragment.
pub fn contains_leaked_tool_markup(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    low.contains("tool_call")
        || low.contains("<function=")
        || low.contains("<parameter=")
        || low.contains("<atem:function_calls")
        || low.contains("</atem:function_calls")
        || low.contains("<atem:invoke")
        || low.contains("</atem:invoke")
        || low.contains("<atem:parameter")
        || low.contains("</atem:parameter")
        || low.contains("<|eot|>")
}

/// Remove leaked `<atem:function_calls>...</atem:function_calls>` blocks,
/// orphaned `<atem:...>`/`</atem:...>` tool tags, and trailing `<|eot|>` tokens
/// outside fenced code blocks.
pub fn strip_leaked_atem_outside_fences(raw: &str) -> String {
    static BLOCK_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static TAG_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let block_re = BLOCK_RE.get_or_init(|| {
        regex::Regex::new(r"(?is)<atem:function_calls\b[^>]*>.*?(?:</atem:function_calls>|$)")
            .unwrap()
    });
    let tag_re = TAG_RE.get_or_init(|| {
        regex::Regex::new(r"(?is)</?atem:(?:function_calls|invoke|parameter)\b[^>]*>|<\|eot\|>")
            .unwrap()
    });
    let mut out = String::with_capacity(raw.len());
    let mut in_fence = false;
    let mut fence_ch = '`';
    let mut fence_len = 0usize;
    let mut seg = String::new();
    let flush = |buf: &mut String, dest: &mut String| {
        if buf.is_empty() {
            return;
        }
        let s = block_re.replace_all(buf, "");
        let s = tag_re.replace_all(&s, "");
        dest.push_str(&s);
        buf.clear();
    };
    for line in raw.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some(fc @ ('`' | '~')) = trimmed.chars().next() {
            let count = trimmed.chars().take_while(|&c| c == fc).count();
            if count >= 3 {
                if !in_fence {
                    flush(&mut seg, &mut out);
                    in_fence = true;
                    fence_ch = fc;
                    fence_len = count;
                    out.push_str(line);
                    continue;
                } else if fc == fence_ch && count >= fence_len && trimmed[count..].trim().is_empty()
                {
                    in_fence = false;
                    out.push_str(line);
                    continue;
                }
            }
        }
        if in_fence {
            out.push_str(line);
        } else {
            seg.push_str(line);
        }
    }
    flush(&mut seg, &mut out);
    out.trim().to_string()
}

pub fn strip_leaked_tool_call_from_turn(g: &mut LiveTurn) {
    let low = g.content.to_ascii_lowercase();
    if let Some(pos) = low.rfind("<tool_call>") {
        let pos = floor_char_boundary(&g.content, pos);
        g.content.truncate(pos);
        let trimmed_len = floor_char_boundary(g.content.trim_end(), g.content.trim_end().len());
        g.content.truncate(trimmed_len);
    } else if let Some(pos) = low.rfind("<function=") {
        let pos = floor_char_boundary(&g.content, pos);
        g.content.truncate(pos);
        let trimmed_len = floor_char_boundary(g.content.trim_end(), g.content.trim_end().len());
        g.content.truncate(trimmed_len);
    } else if let Some(pos) = low.rfind("<atem:function_calls") {
        let pos = floor_char_boundary(&g.content, pos);
        g.content.truncate(pos);
        let trimmed_len = floor_char_boundary(g.content.trim_end(), g.content.trim_end().len());
        g.content.truncate(trimmed_len);
    }
    if contains_leaked_tool_markup(&g.content) {
        g.content = strip_leaked_atem_outside_fences(&g.content);
    }
}

/// Remove COMPLETE leaked `<tool_call>...</tool_call>` and `<atem:...>` blocks from accumulated turn content.
pub fn strip_complete_leaked_calls_from_turn(g: &mut LiveTurn) {
    let mut content = std::mem::take(&mut g.content);
    loop {
        let low = content.to_ascii_lowercase();
        let Some(open_rel) = low.find("<tool_call>") else {
            break;
        };
        let search_from = open_rel + "<tool_call>".len();
        let Some(close_after) = low[search_from..].find("</tool_call>") else {
            break;
        };
        let close_rel = search_from + close_after;
        let open = floor_char_boundary(&content, open_rel);
        let close = floor_char_boundary(&content, close_rel);
        let end = floor_char_boundary(&content, (close + "</tool_call>".len()).min(content.len()));
        if open >= end {
            break;
        }
        content.drain(open..end);
    }
    if content.to_ascii_lowercase().contains("atem:")
        || content.to_ascii_lowercase().contains("<|eot|>")
    {
        content = strip_leaked_atem_outside_fences(&content);
    }
    let trimmed_end = floor_char_boundary(content.trim_end(), content.trim_end().len());
    content.truncate(trimmed_end);
    g.content = content;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MetaTagKind {
    Title,
    Meta,
    Strip,
}

const STREAM_META_PREFIXES: &[(&str, MetaTagKind, usize)] = &[
    ("[[chat_title:", MetaTagKind::Title, 320),
    ("[[chat_title]]", MetaTagKind::Strip, 64),
    ("[[chat_meta:", MetaTagKind::Meta, 320),
    ("[[chat_meta]]", MetaTagKind::Strip, 64),
    ("[[plan_steps:", MetaTagKind::Strip, 1536),
    ("[[plan_steps ", MetaTagKind::Strip, 1536),
    ("[[plan:", MetaTagKind::Strip, 1536),
    ("[[plan ", MetaTagKind::Strip, 1536),
    ("[[plan=", MetaTagKind::Strip, 1536),
    ("[[plan]]", MetaTagKind::Strip, 64),
    ("[[steps:", MetaTagKind::Strip, 1536),
    ("[[steps ", MetaTagKind::Strip, 1536),
    ("[[steps]]", MetaTagKind::Strip, 64),
];

const SCRUB_META_PREFIXES: &[&str] = &[
    "[[chat_title",
    "[[chat_meta",
    "[[plan_steps:",
    "[[plan_steps ",
    "[[plan:",
    "[[plan ",
    "[[plan=",
    "[[plan]]",
    "[[steps:",
    "[[steps ",
    "[[steps]]",
];

fn find_next_meta_tag(low: &str) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for prefix in SCRUB_META_PREFIXES {
        if let Some(pos) = low.find(prefix) {
            match best {
                Some((best_pos, _)) if pos >= best_pos => {}
                _ => best = Some((pos, prefix.len())),
            }
        }
    }
    best
}

/// Locate the closing delimiter of a `[[CHAT_META: ...]]`, `[[CHAT_TITLE: ...]]`,
/// `[[PLAN: ...]]`, or `[[STEPS: ...]]` tag body (`s` starts right after the prefix).
///
/// Accepts the standard `]]` closer anywhere, and also tolerates a single `]`
/// when a model drops one closing bracket at the end of a line (e.g.
/// `[[CHAT_META: title="..." | summary="..."]\nSummary...`), or at EOF when
/// `streaming` is false. In `streaming` mode, a trailing single `]` waits for
/// the next chunk so a split `]` + `]` across SSE deltas is never misread.
///
/// Returns `(inner_end_byte_idx, close_delim_byte_len)`.
pub(in crate::agent) fn find_meta_tag_close(
    s: &str,
    streaming: bool,
    has_leading_bt: bool,
) -> Option<(usize, usize)> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b']' {
            if i + 1 < b.len() && b[i + 1] == b']' {
                return Some((i, 2));
            }
            let mut k = i + 1;
            if has_leading_bt && k < b.len() && b[k] == b'`' {
                k += 1;
            }
            while k < b.len() && matches!(b[k], b' ' | b'\t') {
                k += 1;
            }
            if k < b.len() {
                if matches!(b[k], b'\r' | b'\n') {
                    return Some((i, 1));
                }
            } else if !streaming {
                return Some((i, 1));
            }
        }
        i += 1;
    }
    None
}

/// Fast check for leaked `[[CHAT_TITLE:...]]`, `[[CHAT_META:...]]`, or `[[PLAN:...]]` tags.
pub fn contains_leaked_meta_tag(raw: &str) -> bool {
    raw.contains("[[") && find_next_meta_tag(&raw.to_ascii_lowercase()).is_some()
}

/// Stateful zero-latency stream prefix filter for `[[CHAT_TITLE: ...]]`,
/// `[[CHAT_META: title="..." ...]]`, and leaked `[[PLAN: ...]]` / `[[STEPS: ...]]` tags.
pub struct StreamMetaParser {
    enabled: bool,
    decided: bool,
    stripped_any: bool,
    buf: String,
}

impl StreamMetaParser {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            decided: !enabled,
            stripped_any: false,
            buf: String::new(),
        }
    }

    pub fn push(&mut self, delta: &str) -> (Option<(String, String)>, String) {
        if !self.enabled || self.decided {
            return (None, delta.to_string());
        }
        self.buf.push_str(delta);
        self.drain(true)
    }

    fn drain(&mut self, streaming: bool) -> (Option<(String, String)>, String) {
        let mut parsed_meta: Option<(String, String)> = None;

        loop {
            if self.stripped_any {
                let nl_trimmed = self.buf.trim_start_matches(['\r', '\n']);
                if nl_trimmed.len() != self.buf.len() {
                    self.buf = nl_trimmed.to_string();
                }
            }
            let trimmed = self.buf.trim_start();
            if trimmed.is_empty() {
                if !streaming || self.buf.len() >= 24 {
                    self.decided = true;
                    return (parsed_meta, std::mem::take(&mut self.buf));
                }
                return (parsed_meta, String::new());
            }

            // Tolerate a model wrapping the metadata tag in a single backtick
            // (e.g. `` `[[CHAT_META: ...]]` ``) without interfering with normal
            // inline code spans.
            let has_leading_bt = trimmed.starts_with('`');
            let candidate = if has_leading_bt {
                &trimmed[1..]
            } else {
                trimmed
            };
            if has_leading_bt && candidate.is_empty() {
                if streaming && self.buf.len() < 48 {
                    return (parsed_meta, String::new());
                }
                self.decided = true;
                return (parsed_meta, std::mem::take(&mut self.buf));
            }

            let max_prefix_chars = STREAM_META_PREFIXES
                .iter()
                .map(|(p, _, _)| p.len())
                .max()
                .unwrap_or(13);
            let low_head: String = candidate
                .chars()
                .take(max_prefix_chars)
                .map(|c| c.to_ascii_lowercase())
                .collect();

            let matched = STREAM_META_PREFIXES
                .iter()
                .find(|(p, _, _)| low_head.starts_with(p));
            let Some((prefix, kind, max_len)) = matched else {
                let could_match = STREAM_META_PREFIXES
                    .iter()
                    .any(|(p, _, _)| p.starts_with(&low_head));
                if streaming && could_match && self.buf.len() < 48 {
                    return (parsed_meta, String::new());
                }
                self.decided = true;
                return (parsed_meta, std::mem::take(&mut self.buf));
            };

            let prefix_byte_len: usize = candidate
                .chars()
                .take(prefix.len())
                .map(|c| c.len_utf8())
                .sum();
            if prefix.ends_with("]]") {
                let mut after = &candidate[prefix_byte_len..];
                if has_leading_bt {
                    if let Some(stripped) = after.strip_prefix('`') {
                        after = stripped;
                    }
                }
                self.buf = after.trim_start_matches(['\r', '\n']).to_string();
                self.stripped_any = true;
                continue;
            }
            if let Some((rel_end, close_len)) =
                find_meta_tag_close(&candidate[prefix_byte_len..], streaming, has_leading_bt)
            {
                let inner = &candidate[prefix_byte_len..prefix_byte_len + rel_end];
                match kind {
                    MetaTagKind::Title if parsed_meta.is_none() => {
                        parsed_meta = Some((format_clean_chat_title(inner), String::new()));
                    }
                    MetaTagKind::Meta if parsed_meta.is_none() => {
                        let (t, s) = parse_chat_meta_tag(inner);
                        parsed_meta = Some((format_clean_chat_title(&t), s));
                    }
                    MetaTagKind::Title | MetaTagKind::Meta | MetaTagKind::Strip => {}
                }
                let mut after = &candidate[prefix_byte_len + rel_end + close_len..];
                if has_leading_bt {
                    if let Some(stripped) = after.strip_prefix('`') {
                        after = stripped;
                    }
                }
                self.buf = after.trim_start_matches(['\r', '\n']).to_string();
                self.stripped_any = true;
                continue;
            }
            if !streaming || self.buf.len() > *max_len {
                self.decided = true;
                return (parsed_meta, std::mem::take(&mut self.buf));
            }
            return (parsed_meta, String::new());
        }
    }

    pub fn finish(&mut self) -> String {
        if self.buf.is_empty() {
            String::new()
        } else if !self.enabled || self.decided {
            self.decided = true;
            std::mem::take(&mut self.buf)
        } else {
            self.drain(false).1
        }
    }
}

/// v5.3.8+: defense-in-depth removal of leaked `[[CHAT_TITLE: ...]]`,
/// `[[CHAT_META: ...]]`, and `[[PLAN: ...]]` / `[[STEPS: ...]]` tags from COMPLETE assistant text.
pub fn strip_chat_meta_tags(raw: &str) -> String {
    if !raw.contains("[[") {
        return raw.to_string();
    }
    let low_all = raw.to_ascii_lowercase();
    if find_next_meta_tag(&low_all).is_none() {
        return raw.to_string();
    }
    let b = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < b.len() {
        let low = &low_all[i..];
        let Some((tag_end_rel, plen)) = find_next_meta_tag(low) else {
            out.push_str(&raw[i..]);
            return out;
        };
        let tag_start = i + tag_end_rel;
        let tag_close_end = if low[tag_end_rel..tag_end_rel + plen].ends_with("]]") {
            tag_start + plen
        } else {
            let Some((rel_close, close_len)) =
                find_meta_tag_close(&raw[tag_start + plen..], false, false)
            else {
                out.push_str(&raw[i..]);
                return out;
            };
            tag_start + plen + rel_close + close_len
        };
        let only_ws_before = raw[i..tag_start]
            .bytes()
            .all(|c| matches!(c, b'\r' | b'\n' | b' ' | b'\t'));
        if only_ws_before {
            let mut k = tag_close_end;
            while k < b.len() && matches!(b[k], b'\r' | b'\n' | b' ' | b'\t') {
                k += 1;
            }
            i = k;
        } else {
            out.push_str(&raw[i..tag_start]);
            if raw[tag_close_end..].trim().is_empty() {
                let trimmed_len = out.trim_end().len();
                out.truncate(trimmed_len);
                return out;
            }
            i = tag_close_end;
        }
    }
    out
}

pub fn format_clean_chat_title(raw: &str) -> String {
    let mut s = clean_push_text(raw, 80);
    let low = s.to_ascii_lowercase();
    if let Some(rest) = low
        .strip_prefix("title:")
        .or_else(|| low.strip_prefix("chat title:"))
    {
        let off = s.len() - rest.len();
        s = s[off..].trim().to_string();
    }
    s = s
        .trim_matches(['"', '\'', '`', '*', '_', '-', ' '])
        .trim_end_matches(['.', ':', ';', '!', '?'])
        .trim()
        .to_string();
    if s.is_empty() {
        return String::new();
    }

    let formatted: Vec<String> = s
        .split_whitespace()
        .map(|w| {
            let lower = w.to_ascii_lowercase();
            match lower.as_str() {
                "ffmpeg" => return "FFmpeg".to_string(),
                "docker" => return "Docker".to_string(),
                "sqlite" => return "SQLite".to_string(),
                "github" => return "GitHub".to_string(),
                "openai" => return "OpenAI".to_string(),
                "rocm" => return "ROCm".to_string(),
                "gpu" | "cpu" | "ram" | "vram" | "api" | "ssh" | "cli" | "ui" | "ux" | "sse"
                | "mcp" | "llm" | "ai" | "sql" | "json" | "yaml" | "toml" | "html" | "css"
                | "js" | "ts" | "http" | "https" | "dns" | "tls" | "ssl" | "os" | "cuda"
                | "gguf" => return lower.to_ascii_uppercase(),
                _ => {}
            }
            let has_inner_upper = w.chars().skip(1).any(|c| c.is_ascii_uppercase());
            if has_inner_upper {
                return w.to_string();
            }
            let mut chars = w.chars();
            match chars.next() {
                Some(first) if first.is_ascii_lowercase() => {
                    format!("{}{}", first.to_ascii_uppercase(), chars.as_str())
                }
                _ => w.to_string(),
            }
        })
        .collect();

    let joined = formatted.join(" ");
    if joined.chars().count() <= 56 {
        return joined;
    }
    let mut out = String::new();
    for word in formatted {
        let next_len = if out.is_empty() {
            word.chars().count()
        } else {
            out.chars().count() + 1 + word.chars().count()
        };
        if next_len > 56 {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&word);
    }
    if out.is_empty() {
        truncate_chars(&joined, 56)
    } else {
        out
    }
}

pub fn parse_chat_meta_tag(raw: &str) -> (String, String) {
    let mut title = String::new();
    let mut summary = String::new();
    let extract_val = |s: &str| -> String {
        let t = s.trim().trim_matches(|c| {
            matches!(
                c,
                '`' | '"' | '\'' | '\u{201c}' | '\u{201d}' | '\u{2018}' | '\u{2019}'
            )
        });
        clean_push_text(t, 140)
    };
    for part in raw.split('|') {
        let p = part.trim();
        let low = p.to_ascii_lowercase();
        if let Some(rest) = low
            .strip_prefix("title=")
            .or_else(|| low.strip_prefix("title:"))
        {
            let offset = p.len() - rest.len();
            title = clean_push_text(&extract_val(&p[offset..]), 56);
        } else if let Some(rest) = low
            .strip_prefix("summary=")
            .or_else(|| low.strip_prefix("summary:"))
        {
            let offset = p.len() - rest.len();
            summary = extract_val(&p[offset..]);
        }
    }
    (title, summary)
}

pub fn strip_thinking_blocks(raw: &str) -> String {
    let low = raw.to_ascii_lowercase();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < low.len() {
        if low[i..].starts_with("<think>") {
            match low[i + 7..].find("</think>") {
                Some(rel) => i = i + 7 + rel + 8,
                None => break,
            }
            continue;
        }
        if low[i..].starts_with("</think>") {
            i += 8;
            continue;
        }
        let next_open = low[i..].find("<think>");
        let next_close = low[i..].find("</think>");
        let next = match (next_open, next_close) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        match next {
            Some(rel) => {
                out.push_str(&raw[i..i + rel]);
                i += rel;
            }
            None => {
                out.push_str(&raw[i..]);
                break;
            }
        }
    }
    out.trim().to_string()
}

pub fn clean_push_text(raw: &str, max_len: usize) -> String {
    let stripped = strip_thinking_blocks(&strip_chat_meta_tags(raw));
    let joined = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = joined.trim_matches(|c| c == '"' || c == '\'' || c == '`');
    if trimmed.chars().count() <= max_len {
        return trimmed.to_string();
    }
    let mut s = truncate_chars(trimmed, max_len.saturating_sub(1));
    s.push('…');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_leaked_atem_preserves_fenced_code() {
        let raw = "Before\n</atem:parameter>\n<atem:parameter name=\"content\"></atem:parameter>\n</atem:invoke>\n</atem:function_calls><|eot|>\n```xml\n<atem:parameter name=\"keep\">x</atem:parameter>\n```\nAfter";
        assert!(contains_leaked_tool_markup(raw));
        let out = strip_leaked_atem_outside_fences(raw);
        assert!(!out.contains("</atem:invoke>"));
        assert!(!out.contains("<|eot|>"));
        assert!(out.contains("Before"));
        assert!(out.contains("After"));
        assert!(out.contains(r#"<atem:parameter name="keep">x</atem:parameter>"#));
    }
}
