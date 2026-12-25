//! Tier 3 — Late-bound session envelope (`VOLATILE` / per-session, strictly
//! after the Tier 1 + Tier 2 + Tier 2.5 cacheable prefix so cross-session and
//! golden KV reuse stay intact).

use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

use crate::db::Database;
use crate::skills::build_skills_prompt_block;

fn neutralize_resume_note(txt: &str) -> String {
    static RN_RX: OnceLock<Regex> = OnceLock::new();
    let rx = RN_RX.get_or_init(|| Regex::new(r"(?i)<\s*(/?)\s*resume_note\b[^>]*>").unwrap());
    rx.replace_all(txt, "< $1resume_note>").into_owned()
}

fn neutralize_persona(txt: &str) -> String {
    static P_RX: OnceLock<Regex> = OnceLock::new();
    let rx = P_RX.get_or_init(|| Regex::new(r"(?i)<\s*(/?)\s*persona\b[^>]*>").unwrap());
    rx.replace_all(txt, "< $1persona>").into_owned()
}

pub(super) fn build_session_envelope(
    db: &Database,
    cid: &str,
    conv: &Value,
    workspace: &str,
    read_only: bool,
    subagent_role: &str,
    reflection_block: &str,
) -> Vec<String> {
    let mut sections = Vec::new();
    let r_level = conv["reasoning_level"]
        .as_str()
        .unwrap_or("medium")
        .to_ascii_lowercase();
    let mode = if read_only { "read-only" } else { "read-write" };
    let mut ctx_lines = vec![
        format!("workspace: {workspace}"),
        format!("mode: {mode}"),
        format!("reasoning_level: {r_level}"),
    ];
    if !subagent_role.is_empty() {
        ctx_lines.push(format!(
            "subagent_role: {subagent_role} — stay strictly within assigned scope, verify findings with tools, and return a concise structured report (exact paths, lines, outputs, recommendations)."
        ));
    }
    ctx_lines.push(
        "note: Runtime metadata above is internal context; cite it only when relevant.".to_string(),
    );
    sections.push(format!(
        "<session_context>\n{}\n</session_context>",
        ctx_lines.join("\n")
    ));

    let pid = conv["persona_id"].as_str().unwrap_or("");
    if !pid.is_empty() {
        if let Some(p) = db.get_persona(pid) {
            let sp = p["instructions"]
                .as_str()
                .or_else(|| p["system_prompt"].as_str())
                .unwrap_or("")
                .trim();
            if !sp.is_empty() {
                let safe = neutralize_persona(sp);
                sections.push(format!("<persona>\n{safe}\n</persona>"));
            }
        }
    }

    if !cid.is_empty() {
        if let Some(note) = db.agent_note_get(cid) {
            let txt = note["note"].as_str().unwrap_or("").trim();
            if !txt.is_empty() {
                let safe = neutralize_resume_note(txt);
                sections.push(format!("<resume_note>\n{safe}\n</resume_note>"));
            }
        }
    }

    if subagent_role.is_empty() && !reflection_block.is_empty() {
        let inner = reflection_block
            .strip_prefix("<durable_lessons>\n")
            .and_then(|s| s.strip_suffix("\n</durable_lessons>"))
            .map(|body| {
                format!(
                    "<durable_lessons>\n{}\n</durable_lessons>",
                    body.replace(['<', '>'], "")
                )
            })
            .unwrap_or_else(|| reflection_block.to_string());
        sections.push(inner);
    }

    let skills_block = build_skills_prompt_block(db, 12_000);
    if !skills_block.is_empty() {
        sections.push(skills_block);
    }

    sections
}
