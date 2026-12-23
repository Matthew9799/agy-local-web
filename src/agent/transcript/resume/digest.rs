//! Compaction digest of the compacted middle section. Split 1:1 from `resume.rs` (v5.23.0).

use serde_json::Value;

use super::preserved::{
    is_framework_injected_user_message, neutralize_compaction_tags,
    strip_preserved_user_messages_block,
};
use crate::tools::truncate_chars;

pub fn build_compaction_digest(middle: &[Value]) -> String {
    let mut digest_parts: Vec<String> = Vec::new();
    let mut action_log: Vec<String> = Vec::new();
    for m in middle {
        let role = m["role"].as_str().unwrap_or("");
        let content = m["content"].as_str().unwrap_or("").trim();
        match role {
            "user" => {
                if content.is_empty() {
                    continue;
                }
                if content.starts_with("[MID-TURN COMPACTED CONTEXT SNAPSHOT]")
                    || content.starts_with("[COMPACTED STATE SNAPSHOT]")
                {
                    let work_only = strip_preserved_user_messages_block(content);
                    if !work_only.is_empty() {
                        digest_parts.push(format!(
                            "prior_compacted_work: {}",
                            truncate_chars(&work_only, 2_000)
                        ));
                    }
                } else if is_framework_injected_user_message(content) {
                    action_log.push(format!("user: {}", truncate_chars(content, 160)));
                } else {
                    let safe_content = neutralize_compaction_tags(content);
                    digest_parts.push(format!("<user_message>\n{safe_content}\n</user_message>"));
                }
            }
            "assistant" => {
                if !content.is_empty() {
                    digest_parts.push(format!("assistant: {}", truncate_chars(content, 500)));
                }
                if let Some(tcs) = m["tool_calls"].as_array() {
                    for tc in tcs {
                        let name = tc["function"]["name"].as_str().unwrap_or("tool");
                        let raw_args = tc["function"]["arguments"].as_str().unwrap_or("").trim();
                        if raw_args.is_empty() || raw_args == "{}" {
                            action_log.push(format!("call {name}"));
                        } else {
                            let one_line = raw_args.replace(['\n', '\r'], " ");
                            action_log
                                .push(format!("call {name}({})", truncate_chars(&one_line, 160)));
                        }
                    }
                }
            }
            "tool" => {
                let len = content.chars().count();
                if content.starts_with("Error:")
                    || content.starts_with("Denied")
                    || content.contains("ExitCode:")
                {
                    let first_line = content.lines().next().unwrap_or("").trim();
                    action_log.push(format!(
                        "tool_result({len} chars, {})",
                        truncate_chars(first_line, 120)
                    ));
                } else {
                    action_log.push(format!("tool_result({len} chars)"));
                }
            }
            _ => {}
        }
    }
    if !action_log.is_empty() {
        let log = action_log.join("; ");
        digest_parts.push(format!(
            "<action_log>\n{}\n</action_log>",
            truncate_chars(&log, 4_000)
        ));
    }
    digest_parts.join("\n\n")
}
