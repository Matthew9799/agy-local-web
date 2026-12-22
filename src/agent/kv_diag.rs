//! Structured KV-cache / prefill prefix diagnostics.
//!
//! Tracks a compact per-conversation fingerprint of the exact request prefix
//! sent on every LLM call (system message, tool schemas, reasoning/template
//! options, model id, slot pinning, and per-message SHA-256 hashes). Any
//! mutation to previously sent bytes is caught immediately with the exact
//! function, turn, step, message index, and byte/hash diff so a KV-cache miss
//! can be attributed definitively to either an app-side prefix rewrite or an
//! engine-side eviction/reset.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::util::lock_unpoison;

const MAX_TRACKED_CONVS: usize = 128;

#[derive(Clone, Debug)]
struct MsgStamp {
    role: String,
    byte_len: usize,
    sha12: String,
    head: String,
}

#[derive(Clone, Debug)]
pub struct RequestFingerprint {
    pub cid: String,
    pub turn_gen: u64,
    pub step_iter: u32,
    pub model_id: String,
    pub pin_slot_zero: bool,
    pub sys_sha: String,
    pub sys_len: usize,
    pub tools_sha: String,
    pub tools_count: usize,
    pub tools_len: usize,
    pub reasoning_sha: String,
    pub reasoning_desc: String,
    pub msg_count: usize,
    pub total_msg_bytes: usize,
    msg_stamps: Vec<MsgStamp>,
    pub last_prompt_tokens: i64,
    pub last_cache_n: i64,
    seq: u64,
}

#[derive(Clone, Debug, Default)]
pub struct PrefixDiff {
    pub has_prev_for_cid: bool,
    pub same_cid_as_prev_slot_req: bool,
    pub prev_slot_cid: String,
    pub prev_turn_gen: u64,
    pub prev_step_iter: u32,
    pub prev_prompt_tokens: i64,
    pub prev_cache_n: i64,
    pub prev_msg_count: usize,
    pub mutated_fields: Vec<String>,
    pub first_diff_msg_idx: Option<usize>,
    pub diff_detail: String,
}

impl PrefixDiff {
    pub fn is_mutated(&self) -> bool {
        !self.mutated_fields.is_empty() || self.first_diff_msg_idx.is_some()
    }
}

struct DiagState {
    by_cid: HashMap<String, RequestFingerprint>,
    last_slot_cid: String,
    seq: u64,
}

fn state() -> &'static Mutex<DiagState> {
    static STATE: OnceLock<Mutex<DiagState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(DiagState {
            by_cid: HashMap::new(),
            last_slot_cid: String::new(),
            seq: 0,
        })
    })
}

pub fn short_sha256_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(12);
    for b in &digest[..6] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn short_sha256_str(s: &str) -> String {
    short_sha256_bytes(s.as_bytes())
}

fn preview_head(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars().take(96) {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn msg_stamp(m: &Value) -> MsgStamp {
    let role = m["role"].as_str().unwrap_or("").to_string();
    let bytes = serde_json::to_vec(m).unwrap_or_default();
    let content_preview = m["content"].as_str().map(preview_head).unwrap_or_else(|| {
        if let Some(tcs) = m["tool_calls"].as_array() {
            format!("tool_calls({})", tcs.len())
        } else {
            String::new()
        }
    });
    MsgStamp {
        role,
        byte_len: bytes.len(),
        sha12: short_sha256_bytes(&bytes),
        head: content_preview,
    }
}

/// Build a compact fingerprint of the outgoing OpenAI chat-completions request.
#[allow(clippy::too_many_arguments)]
pub fn build_fingerprint(
    cid: &str,
    turn_gen: u64,
    step_iter: u32,
    model_id: &str,
    pin_slot_zero: bool,
    messages: &[Value],
    tools: &[Value],
    reasoning_desc: &str,
) -> RequestFingerprint {
    let sys_content = messages
        .first()
        .filter(|m| m["role"].as_str() == Some("system"))
        .and_then(|m| m["content"].as_str())
        .unwrap_or("");
    let tools_bytes = serde_json::to_vec(tools).unwrap_or_default();
    let reasoning_bytes = format!("{model_id}|slot0={pin_slot_zero}|{reasoning_desc}");
    let msg_stamps: Vec<MsgStamp> = messages.iter().map(msg_stamp).collect();
    let total_msg_bytes: usize = msg_stamps.iter().map(|s| s.byte_len).sum();
    RequestFingerprint {
        cid: cid.to_string(),
        turn_gen,
        step_iter,
        model_id: model_id.to_string(),
        pin_slot_zero,
        sys_sha: short_sha256_str(sys_content),
        sys_len: sys_content.len(),
        tools_sha: short_sha256_bytes(&tools_bytes),
        tools_count: tools.len(),
        tools_len: tools_bytes.len(),
        reasoning_sha: short_sha256_str(&reasoning_bytes),
        reasoning_desc: reasoning_desc.to_string(),
        msg_count: msg_stamps.len(),
        total_msg_bytes,
        msg_stamps,
        last_prompt_tokens: 0,
        last_cache_n: 0,
        seq: 0,
    }
}

/// Record the outgoing request fingerprint and diff it against the previous
/// request sent for the same `cid`.
pub fn record_and_diff_request(mut fp: RequestFingerprint) -> PrefixDiff {
    let mut g = lock_unpoison(state());
    g.seq = g.seq.wrapping_add(1);
    fp.seq = g.seq;

    let prev_slot_cid = g.last_slot_cid.clone();
    let same_cid_as_prev_slot_req = prev_slot_cid == fp.cid;
    if fp.pin_slot_zero {
        g.last_slot_cid = fp.cid.clone();
    }

    let mut diff = PrefixDiff {
        same_cid_as_prev_slot_req,
        prev_slot_cid,
        ..Default::default()
    };

    if let Some(prev) = g.by_cid.get(&fp.cid) {
        diff.has_prev_for_cid = true;
        diff.prev_turn_gen = prev.turn_gen;
        diff.prev_step_iter = prev.step_iter;
        diff.prev_prompt_tokens = prev.last_prompt_tokens;
        diff.prev_cache_n = prev.last_cache_n;
        diff.prev_msg_count = prev.msg_count;

        if prev.model_id != fp.model_id {
            diff.mutated_fields
                .push(format!("model:{}->{}", prev.model_id, fp.model_id));
        }
        if prev.pin_slot_zero != fp.pin_slot_zero {
            diff.mutated_fields.push(format!(
                "pin_slot_zero:{}->{}",
                prev.pin_slot_zero, fp.pin_slot_zero
            ));
        }
        if prev.sys_sha != fp.sys_sha {
            diff.mutated_fields.push(format!(
                "system:{}({})->{}({})",
                prev.sys_sha, prev.sys_len, fp.sys_sha, fp.sys_len
            ));
        }
        if prev.tools_sha != fp.tools_sha {
            diff.mutated_fields.push(format!(
                "tools:{}({}/{})->{}({}/{})",
                prev.tools_sha,
                prev.tools_count,
                prev.tools_len,
                fp.tools_sha,
                fp.tools_count,
                fp.tools_len
            ));
        }
        if prev.reasoning_sha != fp.reasoning_sha {
            diff.mutated_fields.push(format!(
                "reasoning:[{}]->[{}]",
                prev.reasoning_desc, fp.reasoning_desc
            ));
        }

        let common = prev.msg_stamps.len().min(fp.msg_stamps.len());
        for i in 0..common {
            let p = &prev.msg_stamps[i];
            let c = &fp.msg_stamps[i];
            if p.sha12 != c.sha12 {
                diff.first_diff_msg_idx = Some(i);
                diff.diff_detail = format!(
                    "msg[{i}] mutated: prev(role={},len={},sha={},head='{}') vs cur(role={},len={},sha={},head='{}')",
                    p.role, p.byte_len, p.sha12, p.head, c.role, c.byte_len, c.sha12, c.head
                );
                break;
            }
        }
        if diff.first_diff_msg_idx.is_none() && fp.msg_stamps.len() < prev.msg_stamps.len() {
            diff.first_diff_msg_idx = Some(fp.msg_stamps.len());
            diff.diff_detail = format!(
                "messages truncated: prev_count={} -> cur_count={}",
                prev.msg_stamps.len(),
                fp.msg_stamps.len()
            );
        }
    }

    if g.by_cid.len() >= MAX_TRACKED_CONVS && !g.by_cid.contains_key(&fp.cid) {
        if let Some(oldest_k) = g
            .by_cid
            .iter()
            .min_by_key(|(_, v)| v.seq)
            .map(|(k, _)| k.clone())
        {
            g.by_cid.remove(&oldest_k);
        }
    }
    g.by_cid.insert(fp.cid.clone(), fp);
    diff
}

/// Attach observed server usage to the latest fingerprint for `cid`.
pub fn record_step_usage(cid: &str, prompt_tokens: i64, cache_n: i64) {
    let mut g = lock_unpoison(state());
    if let Some(entry) = g.by_cid.get_mut(cid) {
        if prompt_tokens > 0 {
            entry.last_prompt_tokens = prompt_tokens;
        }
        entry.last_cache_n = cache_n;
    }
}

/// Drop cached fingerprint for `cid` (called on reset/delete).
pub fn clear_conv(cid: &str) {
    let mut g = lock_unpoison(state());
    g.by_cid.remove(cid);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prefix_diff_detects_append_only_vs_mutation() {
        let cid = "diag_test_append";
        clear_conv(cid);
        let tools = vec![json!({"type": "function", "function": {"name": "a"}})];
        let m1 = vec![
            json!({"role": "system", "content": "SYS"}),
            json!({"role": "user", "content": "hi"}),
        ];
        let fp1 = build_fingerprint(cid, 1, 1, "m", true, &m1, &tools, "effort=medium");
        let d1 = record_and_diff_request(fp1);
        assert!(!d1.has_prev_for_cid);
        assert!(!d1.is_mutated());

        // Append-only next step -> zero mutations.
        let mut m2 = m1.clone();
        m2.push(json!({"role": "assistant", "content": "hello"}));
        let fp2 = build_fingerprint(cid, 1, 2, "m", true, &m2, &tools, "effort=medium");
        let d2 = record_and_diff_request(fp2);
        assert!(d2.has_prev_for_cid);
        assert!(!d2.is_mutated());

        // Mutate historical message[1] -> caught with exact index.
        let mut m3 = m2.clone();
        m3[1]["content"] = json!("CHANGED");
        let fp3 = build_fingerprint(cid, 1, 3, "m", true, &m3, &tools, "effort=medium");
        let d3 = record_and_diff_request(fp3);
        assert!(d3.is_mutated());
        assert_eq!(d3.first_diff_msg_idx, Some(1));
        assert!(d3.diff_detail.contains("msg[1] mutated"));

        // Mutate reasoning opts -> caught in mutated_fields.
        let fp4 = build_fingerprint(cid, 2, 1, "m", true, &m3, &tools, "effort=none");
        let d4 = record_and_diff_request(fp4);
        assert!(d4
            .mutated_fields
            .iter()
            .any(|f| f.starts_with("reasoning:")));
        clear_conv(cid);
    }
}
