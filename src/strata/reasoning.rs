use super::urls::{REASONING_ORDER, PROBE_CACHE_TTL};
use std::net::{SocketAddr, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;
use anyhow::Result;
use regex::Regex;
use serde_json::{json, Value};
use crate::cache::{cache_delete, cache_get, cache_set};
pub fn parse_reasoning_levels_from_template(chat_template: &str) -> (Vec<String>, String) {
    if chat_template.trim().is_empty() {
        return (Vec::new(), String::new());
    }
    static RE_IN: OnceLock<Regex> = OnceLock::new();
    static RE_MAP: OnceLock<Regex> = OnceLock::new();
    static RE_TOK: OnceLock<Regex> = OnceLock::new();
    static RE_SUP: OnceLock<Regex> = OnceLock::new();
    static RE_DEF1: OnceLock<Regex> = OnceLock::new();
    static RE_DEF2: OnceLock<Regex> = OnceLock::new();

    let re_in = RE_IN.get_or_init(|| {
        Regex::new(r"(?i)reasoning_effort\s+(?:not\s+)?in\s*[\(\[]\s*([^\)\]]+)[\)\]]").unwrap()
    });
    let re_map = RE_MAP.get_or_init(|| {
        Regex::new(r"(?i)reasoning_effort(?:_map|_budget|_levels)?\s*=\s*\{([^}]+)\}").unwrap()
    });
    let re_tok = RE_TOK.get_or_init(|| Regex::new(r#"['"]([a-zA-Z0-9_-]+)['"]"#).unwrap());
    let re_sup = RE_SUP.get_or_init(|| {
        Regex::new(r#"(?i)supported\s+efforts?\s+(?:are|include)\s+([a-zA-Z0-9_,\s-]+?)(?:\.|'|")"#)
            .unwrap()
    });
    let re_def1 = RE_DEF1.get_or_init(|| {
        Regex::new(r#"(?i)reasoning_effort\s+if\s+reasoning_effort\s+is\s+not\s+none\s+else\s+['"]([a-zA-Z0-9_-]+)['"]"#).unwrap()
    });
    let re_def2 = RE_DEF2.get_or_init(|| {
        Regex::new(r#"(?i)reasoning_effort\s*\|\s*default\(\s*['"]([a-zA-Z0-9_-]+)['"]"#).unwrap()
    });

    let mut found = Vec::new();
    for cap in re_in.captures_iter(chat_template) {
        for tok in re_tok.captures_iter(&cap[1]) {
            let low = tok[1].trim().to_lowercase();
            if !low.is_empty() && !found.contains(&low) {
                found.push(low);
            }
        }
    }
    if found.is_empty() {
        for cap in re_map.captures_iter(chat_template) {
            for tok in re_tok.captures_iter(&cap[1]) {
                let low = tok[1].trim().to_lowercase();
                if REASONING_ORDER.contains(&low.as_str()) && !found.contains(&low) {
                    found.push(low);
                }
            }
        }
    }
    if found.is_empty() {
        if let Some(cap) = re_sup.captures(chat_template) {
            for raw in cap[1].split(|c: char| c == ',' || c == '/' || c.is_whitespace()) {
                let low = raw.trim().to_lowercase();
                if REASONING_ORDER.contains(&low.as_str()) && !found.contains(&low) {
                    found.push(low);
                }
            }
        }
    }

    let mut ordered = found;
    ordered.sort_by_key(|x| {
        REASONING_ORDER
            .iter()
            .position(|&r| r == x.as_str())
            .unwrap_or(999)
    });

    let mut default_lvl = String::new();
    if let Some(cap) = re_def1
        .captures(chat_template)
        .or_else(|| re_def2.captures(chat_template))
    {
        let cand = cap[1].trim().to_lowercase();
        if ordered.is_empty() || ordered.contains(&cand) {
            default_lvl = cand;
        }
    }
    if default_lvl.is_empty() && !ordered.is_empty() {
        default_lvl = if ordered.iter().any(|x| x == "medium") {
            "medium".to_string()
        } else if ordered.iter().any(|x| x == "high") {
            "high".to_string()
        } else {
            ordered[0].clone()
        };
    }
    (ordered, default_lvl)
}

pub fn template_supports_thinking_toggle(chat_template: &str) -> bool {
    let low = chat_template.to_ascii_lowercase();
    low.contains("enable_thinking")
}

pub fn effective_api_key(key: &str) -> Option<&str> {
    let t = key.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") {
        None
    } else {
        Some(t)
    }
}

pub fn is_placeholder_api_key(key: &str) -> bool {
    effective_api_key(key).is_none()
}

pub fn key_is_usable(key: &str) -> bool {
    effective_api_key(key).is_some()
}

