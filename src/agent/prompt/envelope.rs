//! Tier 3 — Late-bound session envelope (`VOLATILE` / per-session, strictly
//! after the Tier 1 + Tier 2 + Tier 2.4 + Tier 2.5 cacheable prefix so
//! cross-session and golden KV reuse stay intact).

use serde_json::Value;

use crate::db::Database;
use crate::skills::build_skills_prompt_block;

use super::super::sanitize::neutralize_harness_tags;
use super::profiles::max_resume_note_chars;
use super::PromptBuildOptions;

fn detect_git_branch(workspace: &str) -> Option<String> {
    let mut cur = Some(std::path::Path::new(workspace));
    let mut hops = 0usize;
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        let head_path = if dot_git.is_dir() {
            Some(dot_git.join("HEAD"))
        } else if dot_git.is_file() {
            std::fs::read_to_string(&dot_git).ok().and_then(|s| {
                s.trim()
                    .strip_prefix("gitdir:")
                    .map(|p| dir.join(p.trim()).join("HEAD"))
            })
        } else {
            None
        };
        if let Some(hp) = head_path {
            if let Ok(head) = std::fs::read_to_string(&hp) {
                let t = head.trim();
                if let Some(branch) = t.strip_prefix("ref: refs/heads/") {
                    return Some(branch.to_string());
                }
                if t.len() >= 7 {
                    return Some(format!("detached@{}", &t[..7]));
                }
            }
            return None;
        }
        if hops >= 5 {
            break;
        }
        cur = dir.parent();
        hops += 1;
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_session_envelope(
    db: &Database,
    cid: &str,
    conv: &Value,
    workspace: &str,
    read_only: bool,
    subagent_role: &str,
    reflection_block: &str,
    opts: PromptBuildOptions<'_>,
) -> Vec<String> {
    let mut sections = Vec::new();
    let r_level = conv["reasoning_level"]
        .as_str()
        .unwrap_or("medium")
        .to_ascii_lowercase();
    let mode = if read_only { "read-only" } else { "read-write" };
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let mut ctx_lines = vec![
        format!("date: {today}"),
        format!("os: {}", std::env::consts::OS),
        format!("workspace: {workspace}"),
        format!("mode: {mode}"),
        format!("reasoning_level: {r_level}"),
    ];
    if let Some(branch) = detect_git_branch(workspace) {
        let clean_branch =
            crate::agent::neutralize_harness_tags(&branch.replace(['\r', '\n'], " "));
        ctx_lines.push(format!("git_branch_at_start: {clean_branch}"));
    }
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

    // Volatile Turn-1-only metadata tag strictly AFTER the cache boundary
    // (`[KV-BUG-2]`) so golden slot 0 and Turn 1 vs Turn 2+ static prefixes
    // remain byte-identical across all profiles.
    if subagent_role.is_empty() && opts.allow_ai_title {
        sections.push(super::modules::SESSION_METADATA_ENVELOPE.to_string());
    }

    let pid = conv["persona_id"].as_str().unwrap_or("");
    if !pid.is_empty() {
        if let Some(p) = db.get_persona(pid) {
            let sp = p["instructions"]
                .as_str()
                .or_else(|| p["system_prompt"].as_str())
                .unwrap_or("")
                .trim();
            if !sp.is_empty() {
                let safe = neutralize_harness_tags(sp);
                sections.push(format!("<persona>\n{safe}\n</persona>"));
            }
        }
    }

    if !cid.is_empty() {
        if let Some(note) = db.agent_note_get(cid) {
            let txt = note["note"].as_str().unwrap_or("").trim();
            if !txt.is_empty() {
                let cap = max_resume_note_chars(opts.profile);
                let total_chars = txt.chars().count();
                let bounded = if total_chars > cap {
                    let tail: String = txt.chars().skip(total_chars - cap).collect();
                    format!("[... earlier resume note truncated to latest {cap} chars ...]\n{tail}")
                } else {
                    txt.to_string()
                };
                let safe = neutralize_harness_tags(&bounded);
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
                    neutralize_harness_tags(&body.replace(['<', '>'], ""))
                )
            })
            .unwrap_or_else(|| neutralize_harness_tags(reflection_block));
        sections.push(inner);
    }

    if subagent_role.is_empty() {
        let skills_block = build_skills_prompt_block(db, 4_000);
        if !skills_block.is_empty() {
            sections.push(skills_block);
        }
    }

    sections
}
