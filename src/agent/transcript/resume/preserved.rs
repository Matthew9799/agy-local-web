//! Preserved-user-message extraction and framework-injection detection. Split 1:1 from `resume.rs` (v5.23.0).

use std::collections::HashSet;

use serde_json::Value;

use crate::agent::prompt::INITIAL_REQUEST_MARKER;

pub fn is_framework_injected_user_message(content: &str) -> bool {
    let trimmed = content.trim();
    trimmed.is_empty()
        || trimmed.starts_with("<agy_harness_notice>")
        || trimmed.starts_with("<prior_conversation_history>")
        || trimmed.contains("The user is resuming an existing conversation")
        || trimmed.starts_with("[LOOP-RECOVERY NOTICE]")
        || trimmed.starts_with("[BOOKKEEPING]")
        || trimmed.starts_with("[MID-TURN COMPACTED CONTEXT SNAPSHOT]")
        || trimmed.starts_with("[COMPACTED STATE SNAPSHOT]")
        || trimmed.starts_with("System notice:")
        || trimmed.starts_with("[PLAN RE-ANCHOR]")
        || trimmed.starts_with(INITIAL_REQUEST_MARKER)
        || trimmed.starts_with("<preserved_user_messages>")
}

pub(super) fn parse_embedded_user_messages(text: &str) -> Vec<String> {
    static OPEN_RX: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let rx = OPEN_RX.get_or_init(|| regex::Regex::new(r"<user_message(?:\s[^>]*)?>").unwrap());
    // Scope extraction to `<preserved_user_messages>...</preserved_user_messages>`
    // when present so prose headers above the block can never spoof a tag.
    let scoped = if let Some(start) = text.find("<preserved_user_messages>") {
        let after_start = &text[start + "<preserved_user_messages>".len()..];
        if let Some(end) = after_start.find("</preserved_user_messages>") {
            &after_start[..end]
        } else {
            after_start
        }
    } else {
        text
    };
    let mut out = Vec::new();
    let mut rest = scoped;
    while let Some(m) = rx.find(rest) {
        let after_open = &rest[m.end()..];
        let Some(end) = after_open.find("</user_message>") else {
            break;
        };
        let inner = after_open[..end].trim();
        if !inner.is_empty() {
            out.push(inner.to_string());
        }
        rest = &after_open[end + "</user_message>".len()..];
    }
    out
}

pub(super) fn unwrap_initial_request(content: &str) -> &str {
    let trimmed = content.trim();
    if let Some(rest) = trimmed.strip_prefix(INITIAL_REQUEST_MARKER) {
        if let Some(inner) = rest.strip_suffix("</initial_user_request>") {
            return inner.trim();
        }
        return rest.trim();
    }
    trimmed
}

/// Extract all real user messages from `middle` in chronological order,
/// carrying forward any `<user_message>` blocks already preserved by earlier
/// compactions so multi-compaction chains never drop user prompts.
pub fn extract_preserved_user_messages(middle: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for m in middle {
        if m["role"].as_str() != Some("user") {
            continue;
        }
        let content = m["content"].as_str().unwrap_or("").trim();
        if content.is_empty() {
            continue;
        }
        if content.starts_with("[MID-TURN COMPACTED CONTEXT SNAPSHOT]")
            || content.starts_with("[COMPACTED STATE SNAPSHOT]")
            || content.starts_with("<preserved_user_messages>")
        {
            for u in parse_embedded_user_messages(content) {
                if seen.insert(u.clone()) {
                    out.push(u);
                }
            }
            continue;
        }
        if !is_framework_injected_user_message(content) && seen.insert(content.to_string()) {
            out.push(content.to_string());
        }
    }
    out
}

pub(super) fn strip_preserved_user_messages_block(content: &str) -> String {
    if let (Some(start), Some(end)) = (
        content.find("<preserved_user_messages>"),
        content.rfind("</preserved_user_messages>"),
    ) {
        if end >= start {
            let after = end + "</preserved_user_messages>".len();
            if after <= content.len() {
                return format!("{}{}", content[..start].trim(), content[after..].trim())
                    .trim()
                    .to_string();
            }
        }
    }
    content.trim().to_string()
}

pub fn neutralize_compaction_tags(s: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)<(/?(?:user_message|preserved_user_messages|compacted_work_summary))(\s|>)",
        )
        .unwrap()
    });
    re.replace_all(s, "&lt;$1$2").into_owned()
}
