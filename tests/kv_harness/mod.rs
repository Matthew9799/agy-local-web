//! Comprehensive KV-prefix invariance testing framework for `agy-local-web`.
//!
//! Provides two backends sharing one assertion vocabulary:
//! 1. [`MockLlamaServer`] (default CI mode): an in-process, parallel-safe,
//!    stateful `llama.cpp` server simulator supporting `/health`, `/props`,
//!    `/v1/models`, `/slots`, `/slots/0?action=save|restore`, and streaming/non-
//!    streaming `/v1/chat/completions`. Renders `[messages, tools, reasoning]`
//!    through a Jinja-faithful flat token stream (placing `# Tools` inside the
//!    system block, matching Qwen/Gemma/Muse templates) and computes real
//!    slot-0 Longest Common Prefix (`cache_n`) with hybrid-checkpoint cliff
//!    emulation (`[KV-BUG-6]`) and exact token-mismatch diagnostics.
//! 2. [`LiveLlamaConfig`] (optional real-server mode via `AGY_KV_TEST_LLAMA_URL`):
//!    runs the end-to-end conversation/tool matrix through `AgentManager`
//!    against a dedicated testing `llama-server` and verifies real `cache_n`
//!    and `kv_diag` telemetry.

#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Scripted assistant response for one `/v1/chat/completions` streaming call.
#[derive(Clone, Debug)]
pub enum MockReply {
    /// Plain assistant text (optional `reasoning_content` emitted first).
    Text {
        content: String,
        reasoning: Option<String>,
    },
    /// One or more OpenAI-format tool calls (`(id, name, json_args)`), with
    /// optional leading content/reasoning.
    ToolCalls {
        calls: Vec<(String, String, Value)>,
        content: Option<String>,
        reasoning: Option<String>,
    },
}

impl MockReply {
    pub fn text(s: impl Into<String>) -> Self {
        Self::Text {
            content: s.into(),
            reasoning: None,
        }
    }

    pub fn reasoning_and_text(reasoning: impl Into<String>, content: impl Into<String>) -> Self {
        Self::Text {
            content: content.into(),
            reasoning: Some(reasoning.into()),
        }
    }

    pub fn tool_call(id: impl Into<String>, name: impl Into<String>, args: Value) -> Self {
        Self::ToolCalls {
            calls: vec![(id.into(), name.into(), args)],
            content: None,
            reasoning: None,
        }
    }

    pub fn tool_calls(calls: Vec<(&str, &str, Value)>) -> Self {
        Self::ToolCalls {
            calls: calls
                .into_iter()
                .map(|(id, n, a)| (id.to_string(), n.to_string(), a))
                .collect(),
            content: None,
            reasoning: None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum SlotEvent {
    Save {
        slot_id: u32,
        filename: String,
        n_saved: usize,
    },
    Restore {
        slot_id: u32,
        filename: String,
        n_restored: usize,
        ok: bool,
    },
}

#[derive(Clone, Debug)]
pub struct KvRequestRecord {
    pub seq: usize,
    pub is_golden_bake: bool,
    pub id_slot: Option<u64>,
    pub cache_prompt: Option<bool>,
    pub prompt_tokens: usize,
    pub cache_n: usize,
    pub raw_lcp: usize,
    pub re_prefilled: usize,
    pub hit_pct: f64,
    pub sys_tools_prefix_matched: bool,
    pub slot_before_len: usize,
    pub sys_sha: String,
    pub tools_sha: String,
    pub tools_count: usize,
    pub tool_choice: Option<String>,
    pub reasoning_desc: String,
    pub msg_count: usize,
    pub first_mismatch_idx: Option<usize>,
    pub first_mismatch_detail: String,
    pub messages: Vec<Value>,
}

#[derive(Default)]
struct SlotState {
    tokens: Vec<String>,
    /// Index of the `<|im_end|>` closing the system+tools block in `tokens`.
    sys_block_end: usize,
    id_task: u64,
}

struct MockState {
    model_id: String,
    slot0: SlotState,
    slot1: SlotState,
    saved_slots: HashMap<String, (Vec<String>, usize)>,
    script: VecDeque<MockReply>,
    subagent_script: VecDeque<MockReply>,
    records: Vec<KvRequestRecord>,
    slot_events: Vec<SlotEvent>,
    next_task_id: u64,
    /// When true, simulates hybrid SSM/Attention (e.g. Qwen3.5/Muse) behavior
    /// where any divergence inside the `<|im_start|>system ... <|im_end|>`
    /// block invalidates the entire baked golden checkpoint (`cache_n = 0`).
    hybrid_sys_cliff: bool,
}

/// Stateful, in-process `llama.cpp` KV-cache simulator.
#[derive(Clone)]
pub struct MockLlamaServer {
    pub root_url: String,
    pub base_url: String,
    pub model_id: String,
    state: Arc<Mutex<MockState>>,
}

impl MockLlamaServer {
    pub async fn start() -> Self {
        Self::start_with_model("mock-llama-kv").await
    }

    pub async fn start_with_model(model_id: &str) -> Self {
        let state = Arc::new(Mutex::new(MockState {
            model_id: model_id.to_string(),
            slot0: SlotState::default(),
            slot1: SlotState::default(),
            saved_slots: HashMap::new(),
            script: VecDeque::new(),
            subagent_script: VecDeque::new(),
            records: Vec::new(),
            slot_events: Vec::new(),
            next_task_id: 100,
            hybrid_sys_cliff: true,
        }));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock llama server");
        let addr: SocketAddr = listener.local_addr().unwrap();
        let st = state.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let st_conn = st.clone();
                tokio::spawn(async move {
                    handle_http_connection(&mut stream, &st_conn).await;
                });
            }
        });

        let root_url = format!("http://{addr}");
        let base_url = format!("{root_url}/v1");
        Self {
            root_url,
            base_url,
            model_id: model_id.to_string(),
            state,
        }
    }

    /// Enqueue one scripted assistant reply for the next streaming chat call.
    pub fn push_reply(&self, reply: MockReply) {
        self.state.lock().unwrap().script.push_back(reply);
    }

    /// Enqueue multiple scripted assistant replies in order.
    pub fn push_replies(&self, replies: impl IntoIterator<Item = MockReply>) {
        let mut g = self.state.lock().unwrap();
        for r in replies {
            g.script.push_back(r);
        }
    }

    /// Enqueue scripted replies specifically for unpinned (`id_slot: None`)
    /// subagent calls so concurrent subagents never race the parent's script.
    pub fn push_subagent_replies(&self, replies: impl IntoIterator<Item = MockReply>) {
        let mut g = self.state.lock().unwrap();
        for r in replies {
            g.subagent_script.push_back(r);
        }
    }

    /// Snapshot only unpinned (subagent) chat requests.
    pub fn unpinned_steps(&self) -> Vec<KvRequestRecord> {
        self.state
            .lock()
            .unwrap()
            .records
            .iter()
            .filter(|r| !r.is_golden_bake && r.id_slot.is_none())
            .cloned()
            .collect()
    }

    /// Snapshot all recorded `/v1/chat/completions` requests.
    pub fn records(&self) -> Vec<KvRequestRecord> {
        self.state.lock().unwrap().records.clone()
    }

    /// Only streaming (non-golden-bake) chat step records.
    pub fn chat_steps(&self) -> Vec<KvRequestRecord> {
        self.state
            .lock()
            .unwrap()
            .records
            .iter()
            .filter(|r| !r.is_golden_bake)
            .cloned()
            .collect()
    }

    /// Only slot-0 pinned chat step records (excludes unpinned subagent calls).
    pub fn slot0_steps(&self) -> Vec<KvRequestRecord> {
        self.state
            .lock()
            .unwrap()
            .records
            .iter()
            .filter(|r| !r.is_golden_bake && r.id_slot == Some(0))
            .cloned()
            .collect()
    }

    /// Only golden-bake records (`stream: false`, `max_tokens: 1`, 1 system msg).
    pub fn golden_bakes(&self) -> Vec<KvRequestRecord> {
        self.state
            .lock()
            .unwrap()
            .records
            .iter()
            .filter(|r| r.is_golden_bake)
            .cloned()
            .collect()
    }

    /// Snapshot all `/slots/:id?action=save|restore` events.
    pub fn slot_events(&self) -> Vec<SlotEvent> {
        self.state.lock().unwrap().slot_events.clone()
    }

    /// Current token count resident in slot 0.
    pub fn slot0_len(&self) -> usize {
        self.state.lock().unwrap().slot0.tokens.len()
    }

    /// Configure an `agy_local_web::db::Database` to point at this mock server
    /// with golden prefill + slot caching enabled.
    pub fn configure_db(&self, db: &agy_local_web::db::Database) {
        db.set_setting(
            "llm_connection",
            &json!({
                "type": "llama_cpp",
                "base_url": self.base_url,
                "model": self.model_id,
            }),
        )
        .expect("set llm_connection");
        db.set_setting("llama_slot_caching", &json!(true)).unwrap();
        db.set_setting("llama_golden_prefill", &json!(true))
            .unwrap();
        db.set_setting("llama_golden_blocking", &json!(true))
            .unwrap();
        agy_local_web::config::invalidate_config_cache();
    }
}

/// Assertions tailored to KV-prefix invariance with pinpoint mismatch diagnostics.
pub struct KvAssertions;

impl KvAssertions {
    /// Assert that a fresh chat's Turn-1 Step-1 reused the entire baked golden
    /// system+tools prefix (`>= baked_tokens - 1` and `sys_tools_prefix_matched`).
    pub fn assert_golden_hit(bake: &KvRequestRecord, step: &KvRequestRecord, label: &str) {
        assert!(
            step.sys_tools_prefix_matched,
            "[{label}] Turn-1 missed golden system+tools prefix!\n  baked_tokens={} prompt_tokens={} cache_n={} raw_lcp={}\n  sys_sha: bake={} step={}\n  tools_sha: bake={} step={}\n  mismatch: {}",
            bake.prompt_tokens,
            step.prompt_tokens,
            step.cache_n,
            step.raw_lcp,
            bake.sys_sha,
            step.sys_sha,
            bake.tools_sha,
            step.tools_sha,
            step.first_mismatch_detail,
        );
        // The baked sequence ends right after `<|im_end|>` of the system block
        // (plus assistant generation marker on bake), so all system+tools tokens
        // up to `<|im_end|>` must match cleanly.
        let expected_min = bake.prompt_tokens.saturating_sub(4);
        assert!(
            step.cache_n >= expected_min,
            "[{label}] Turn-1 golden KV cache_n too low: got {} < expected_min {} (baked={}, pt={}, hit_pct={:.1}%)\n  mismatch: {}",
            step.cache_n,
            expected_min,
            bake.prompt_tokens,
            step.prompt_tokens,
            step.hit_pct,
            step.first_mismatch_detail,
        );
        assert_eq!(
            step.sys_sha, bake.sys_sha,
            "[{label}] messages[0] system SHA drifted from golden bake!"
        );
        assert_eq!(
            step.tools_sha, bake.tools_sha,
            "[{label}] tools SHA drifted from golden bake!"
        );
        assert_eq!(step.id_slot, Some(0), "[{label}] main turn must pin slot 0");
        assert_eq!(
            step.cache_prompt,
            Some(true),
            "[{label}] main turn must set cache_prompt=true"
        );
    }

    /// Assert that `curr` preserved 100% of `prev`'s prompt prefix on slot 0
    /// (zero prefix mutation across steps or turns).
    pub fn assert_strict_continuation(prev: &KvRequestRecord, curr: &KvRequestRecord, label: &str) {
        assert!(
            curr.sys_tools_prefix_matched,
            "[{label}] system+tools prefix broke between seq {} and seq {}!\n  mismatch: {}",
            prev.seq, curr.seq, curr.first_mismatch_detail,
        );
        assert_eq!(
            curr.sys_sha, prev.sys_sha,
            "[{label}] messages[0] mutated between seq {} and seq {}!",
            prev.seq, curr.seq
        );
        assert_eq!(
            curr.tools_sha, prev.tools_sha,
            "[{label}] tools mutated between seq {} and seq {}! (count {} -> {})",
            prev.seq, curr.seq, prev.tools_count, curr.tools_count
        );
        assert_eq!(
            curr.reasoning_desc, prev.reasoning_desc,
            "[{label}] reasoning params mutated between seq {} and seq {}: {} -> {}",
            prev.seq, curr.seq, prev.reasoning_desc, curr.reasoning_desc
        );
        // Every token of `prev`'s prompt must remain cached in `curr` (allowing
        // 2-token generation-prompt tail boundary `<|im_start|>assistant`).
        let min_cache = prev.prompt_tokens.saturating_sub(3);
        assert!(
            curr.cache_n >= min_cache,
            "[{label}] KV prefix broke! prev_pt={} curr_pt={} curr_cache_n={} (hit={:.1}%)\n  mismatch: {}",
            prev.prompt_tokens,
            curr.prompt_tokens,
            curr.cache_n,
            curr.hit_pct,
            curr.first_mismatch_detail,
        );
        // Message array prefix invariance: every message in `prev.messages` must
        // appear byte-identically at the same index in `curr.messages`.
        assert!(
            curr.messages.len() >= prev.messages.len(),
            "[{label}] message array shrank from {} to {} without compaction!",
            prev.messages.len(),
            curr.messages.len()
        );
        for (i, pm) in prev.messages.iter().enumerate() {
            assert_eq!(
                &curr.messages[i], pm,
                "[{label}] message[{i}] mutated between seq {} and seq {}!",
                prev.seq, curr.seq
            );
        }
    }
}

/// Configuration for running against a real reserved `llama.cpp` test server.
pub struct LiveLlamaConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

impl LiveLlamaConfig {
    /// Load from `AGY_KV_TEST_LLAMA_URL` (+ optional `AGY_KV_TEST_LLAMA_API_KEY`
    /// and `AGY_KV_TEST_LLAMA_MODEL`). Returns `None` if not configured.
    pub fn from_env() -> Option<Self> {
        let base_url = std::env::var("AGY_KV_TEST_LLAMA_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())?;
        let api_key = std::env::var("AGY_KV_TEST_LLAMA_API_KEY")
            .unwrap_or_default()
            .trim()
            .to_string();
        let model = std::env::var("AGY_KV_TEST_LLAMA_MODEL")
            .unwrap_or_else(|_| "auto".to_string())
            .trim()
            .to_string();
        Some(Self {
            base_url,
            api_key,
            model,
        })
    }
}

// ---------------------------------------------------------------------------
// Internal HTTP & Jinja-faithful tokenizer / KV simulator
// ---------------------------------------------------------------------------

fn short_sha256(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let out = h.finalize();
    hex::encode(&out[..6])
}

/// Deterministic, whitespace/punctuation-preserving pseudo-tokenizer (~1 token
/// per word/symbol) so prefix diffs pinpoint exact diverging words/tags.
fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(text.len() / 4 + 8);
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            if !ch.is_whitespace() || ch == '\n' {
                out.push(ch.to_string());
            }
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Render an OpenAI chat-completions payload through a Qwen/Gemma/Muse-style
/// Jinja chat template: `# Tools` is rendered INSIDE the `<|im_start|>system`
/// block immediately after `messages[0].content`, so any byte change in
/// `messages[0]` or any tool order/schema change shifts the entire tool block.
///
/// Returns `(tokens, sys_block_end_idx)`.
fn render_llama_jinja(body: &Value) -> (Vec<String>, usize) {
    let mut toks = Vec::with_capacity(2048);
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let tools = body["tools"].as_array().cloned().unwrap_or_default();

    // Reasoning controls affect the rendered prompt / template flags.
    let reasoning_tag = format!(
        "<|reasoning:effort={}|enable={}|>",
        body["reasoning_effort"].as_str().unwrap_or("default"),
        body["chat_template_kwargs"]["enable_thinking"]
            .as_bool()
            .map(|b| b.to_string())
            .unwrap_or_else(|| "default".to_string()),
    );
    toks.push("<|bos|>".to_string());
    toks.push(reasoning_tag);

    let mut idx = 0;
    toks.push("<|im_start|>".to_string());
    toks.push("system".to_string());
    toks.push("\n".to_string());
    if let Some(first) = messages.first() {
        if first["role"].as_str() == Some("system") {
            toks.extend(tokenize(&content_to_text(&first["content"])));
            idx = 1;
        }
    }
    if !tools.is_empty() {
        toks.push("\n".to_string());
        toks.push("#Tools".to_string());
        toks.push("\n".to_string());
        // Exact order preserved (serde_json serializes arrays in exact order).
        let tools_json = serde_json::to_string(&tools).unwrap_or_default();
        toks.extend(tokenize(&tools_json));
    }
    toks.push("<|im_end|>".to_string());
    toks.push("\n".to_string());
    let sys_block_end = toks.len();

    for m in &messages[idx..] {
        let role = m["role"].as_str().unwrap_or("user");
        toks.push("<|im_start|>".to_string());
        toks.push(role.to_string());
        toks.push("\n".to_string());
        if let Some(rc) = m["reasoning_content"].as_str().filter(|s| !s.is_empty()) {
            toks.push("<think>".to_string());
            toks.extend(tokenize(rc));
            toks.push("</think>".to_string());
        }
        toks.extend(tokenize(&content_to_text(&m["content"])));
        if let Some(tcs) = m["tool_calls"].as_array() {
            for tc in tcs {
                toks.push("<tool_call>".to_string());
                toks.extend(tokenize(tc["function"]["name"].as_str().unwrap_or("")));
                toks.extend(tokenize(tc["function"]["arguments"].as_str().unwrap_or("")));
                toks.push("</tool_call>".to_string());
            }
        }
        toks.push("<|im_end|>".to_string());
        toks.push("\n".to_string());
    }

    // Generation prompt suffix.
    toks.push("<|im_start|>".to_string());
    toks.push("assistant".to_string());
    toks.push("\n".to_string());
    (toks, sys_block_end)
}

fn content_to_text(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(arr) = v.as_array() {
        let mut out = String::new();
        for item in arr {
            if let Some(t) = item["text"].as_str() {
                out.push_str(t);
            } else if let Some(url) = item["image_url"]["url"].as_str() {
                out.push_str(&format!("<img:{}>", short_sha256(url.as_bytes())));
            }
        }
        return out;
    }
    String::new()
}

fn longest_common_prefix(a: &[String], b: &[String]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

fn format_mismatch(prev: &[String], curr: &[String], lcp: usize) -> String {
    if lcp >= prev.len() && lcp >= curr.len() {
        return "none (exact match)".to_string();
    }
    let start = lcp.saturating_sub(6);
    let prev_end = (lcp + 8).min(prev.len());
    let curr_end = (lcp + 8).min(curr.len());
    let prev_ctx = prev[start..prev_end].join(" ");
    let curr_ctx = curr[start..curr_end].join(" ");
    format!("idx={lcp} prev=[{prev_ctx}] vs curr=[{curr_ctx}]")
}

async fn read_http_request(
    stream: &mut tokio::net::TcpStream,
) -> Option<(String, String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(16 * 1024);
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 2 * 1024 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut content_len: usize = 0;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
    }
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = buf[header_end..buf.len().min(header_end + content_len)].to_vec();
    Some((method, path, body))
}

async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Error",
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn handle_http_connection(stream: &mut tokio::net::TcpStream, state: &Arc<Mutex<MockState>>) {
    let Some((method, path, raw_body)) = read_http_request(stream).await else {
        return;
    };
    let (route, query) = path.split_once('?').unwrap_or((&path, ""));
    let body_val: Value = serde_json::from_slice(&raw_body).unwrap_or(json!({}));

    if method == "GET" && route == "/health" {
        write_http_response(stream, 200, "application/json", r#"{"status":"ok"}"#).await;
        return;
    }

    if method == "GET" && route == "/props" {
        let resp = json!({
            "default_generation_settings": {"n_ctx": 131072},
            "total_slots": 2,
            "endpoint_slots": true,
            "is_sleeping": false,
            "chat_template": "{{ messages }}"
        });
        write_http_response(stream, 200, "application/json", &resp.to_string()).await;
        return;
    }

    if method == "GET" && (route == "/v1/models" || route == "/models") {
        let model = state.lock().unwrap().model_id.clone();
        let resp = json!({
            "data": [{"id": model, "meta": {"n_ctx_train": 131072}}]
        });
        write_http_response(stream, 200, "application/json", &resp.to_string()).await;
        return;
    }

    if method == "GET" && route == "/slots" {
        let resp = {
            let g = state.lock().unwrap();
            json!([
                {
                    "id": 0,
                    "id_task": g.slot0.id_task,
                    "n_ctx": 131072,
                    "is_processing": false,
                    "n_prompt_tokens": g.slot0.tokens.len(),
                    "slot_save_path": "/mock/slots"
                },
                {
                    "id": 1,
                    "id_task": g.slot1.id_task,
                    "n_ctx": 131072,
                    "is_processing": false,
                    "n_prompt_tokens": g.slot1.tokens.len(),
                    "slot_save_path": "/mock/slots"
                }
            ])
        };
        write_http_response(stream, 200, "application/json", &resp.to_string()).await;
        return;
    }

    if method == "POST" && route.starts_with("/slots/") {
        let slot_id: u32 = route.trim_start_matches("/slots/").parse().unwrap_or(0);
        let filename = body_val["filename"].as_str().unwrap_or("").to_string();
        if query.contains("action=save") {
            let resp = {
                let mut g = state.lock().unwrap();
                let (toks, sys_end) = if slot_id == 0 {
                    (g.slot0.tokens.clone(), g.slot0.sys_block_end)
                } else {
                    (g.slot1.tokens.clone(), g.slot1.sys_block_end)
                };
                let n = toks.len();
                if !filename.is_empty() {
                    g.saved_slots.insert(filename.clone(), (toks, sys_end));
                }
                g.slot_events.push(SlotEvent::Save {
                    slot_id,
                    filename: filename.clone(),
                    n_saved: n,
                });
                json!({
                    "id_slot": slot_id,
                    "filename": filename,
                    "n_saved": n,
                    "n_written": n * 1024,
                    "timings": {"save_ms": 1.0}
                })
            };
            write_http_response(stream, 200, "application/json", &resp.to_string()).await;
            return;
        }
        if query.contains("action=restore") {
            let res = {
                let mut g = state.lock().unwrap();
                if let Some((toks, sys_end)) = g.saved_slots.get(&filename).cloned() {
                    let n = toks.len();
                    g.next_task_id += 1;
                    let tid = g.next_task_id;
                    if slot_id == 0 {
                        g.slot0.tokens = toks;
                        g.slot0.sys_block_end = sys_end;
                        g.slot0.id_task = tid;
                    } else {
                        g.slot1.tokens = toks;
                        g.slot1.sys_block_end = sys_end;
                        g.slot1.id_task = tid;
                    }
                    g.slot_events.push(SlotEvent::Restore {
                        slot_id,
                        filename: filename.clone(),
                        n_restored: n,
                        ok: true,
                    });
                    Ok(json!({
                        "id_slot": slot_id,
                        "filename": filename,
                        "n_restored": n,
                        "n_read": n * 1024,
                        "timings": {"restore_ms": 1.0}
                    }))
                } else {
                    g.slot_events.push(SlotEvent::Restore {
                        slot_id,
                        filename: filename.clone(),
                        n_restored: 0,
                        ok: false,
                    });
                    Err(json!({"error": "slot file not found"}))
                }
            };
            match res {
                Ok(v) => write_http_response(stream, 200, "application/json", &v.to_string()).await,
                Err(v) => {
                    write_http_response(stream, 400, "application/json", &v.to_string()).await
                }
            }
            return;
        }
    }

    if method == "POST" && route.ends_with("/chat/completions") {
        let stream_mode = body_val["stream"].as_bool().unwrap_or(false);
        let id_slot = body_val["id_slot"].as_u64();
        let cache_prompt = body_val["cache_prompt"].as_bool();
        let messages = body_val["messages"].as_array().cloned().unwrap_or_default();
        let tools = body_val["tools"].as_array().cloned().unwrap_or_default();
        let is_golden_bake = !stream_mode
            && body_val["max_tokens"].as_u64() == Some(1)
            && messages.len() == 1
            && messages[0]["role"].as_str() == Some("system");

        let (rendered, sys_end) = render_llama_jinja(&body_val);
        let prompt_tokens = rendered.len();

        let sys_str = messages
            .first()
            .filter(|m| m["role"].as_str() == Some("system"))
            .map(|m| content_to_text(&m["content"]))
            .unwrap_or_default();
        let sys_sha = short_sha256(sys_str.as_bytes());
        let tools_bytes = serde_json::to_vec(&tools).unwrap_or_default();
        let tools_sha = short_sha256(&tools_bytes);
        let tool_choice = body_val["tool_choice"].as_str().map(str::to_string);
        let reasoning_desc = format!(
            "effort={}|enable={}",
            body_val["reasoning_effort"].as_str().unwrap_or("default"),
            body_val["chat_template_kwargs"]["enable_thinking"]
                .as_bool()
                .map(|b| b.to_string())
                .unwrap_or_else(|| "default".to_string())
        );

        let (reply, cache_n, model_id) = {
            let mut g = state.lock().unwrap();
            let hybrid_cliff = g.hybrid_sys_cliff;
            let use_slot0 = id_slot == Some(0);
            let slot_before_len = if use_slot0 {
                g.slot0.tokens.len()
            } else {
                g.slot1.tokens.len()
            };
            let prev_sys_end = if use_slot0 {
                g.slot0.sys_block_end
            } else {
                g.slot1.sys_block_end
            };
            let raw_lcp = if cache_prompt == Some(false) {
                0
            } else if use_slot0 {
                longest_common_prefix(&g.slot0.tokens, &rendered)
            } else {
                longest_common_prefix(&g.slot1.tokens, &rendered)
            };
            let sys_tools_matched =
                prev_sys_end > 0 && raw_lcp >= prev_sys_end && prev_sys_end == sys_end;
            let eff_cache_n = if prev_sys_end > 0 && hybrid_cliff && !sys_tools_matched {
                0
            } else {
                raw_lcp
            };
            let mismatch_detail = if use_slot0 {
                format_mismatch(&g.slot0.tokens, &rendered, raw_lcp)
            } else {
                format_mismatch(&g.slot1.tokens, &rendered, raw_lcp)
            };
            let first_mismatch_idx = if raw_lcp < prompt_tokens {
                Some(raw_lcp)
            } else {
                None
            };

            let reply = if is_golden_bake {
                MockReply::text(".")
            } else if !stream_mode {
                // Non-streaming helper calls (e.g., compaction summary) do not
                // consume the main turn's scripted streaming replies.
                MockReply::text(
                    "### Active Constraints & Exclusions\n- Preserve prior requirements.\n### Completed Work & Verified Outputs\n- Earlier turns completed.\n### Modified Files & Exact Identifiers\n- None.\n### Open Items & Blockers\n- Continue active request.",
                )
            } else if id_slot.is_none() && !g.subagent_script.is_empty() {
                g.subagent_script
                    .pop_front()
                    .unwrap_or_else(|| MockReply::text("Subagent OK."))
            } else {
                g.script
                    .pop_front()
                    .unwrap_or_else(|| MockReply::text("OK."))
            };

            // Build generated assistant suffix so next turn's KV includes the
            // assistant reply cached in the slot (just like real llama-server).
            let mut post_tokens = rendered;
            if !is_golden_bake {
                match &reply {
                    MockReply::Text { content, reasoning } => {
                        if let Some(r) = reasoning.as_deref().filter(|s| !s.is_empty()) {
                            post_tokens.push("<think>".to_string());
                            post_tokens.extend(tokenize(r));
                            post_tokens.push("</think>".to_string());
                        }
                        post_tokens.extend(tokenize(content));
                    }
                    MockReply::ToolCalls {
                        calls,
                        content,
                        reasoning,
                    } => {
                        if let Some(r) = reasoning.as_deref().filter(|s| !s.is_empty()) {
                            post_tokens.push("<think>".to_string());
                            post_tokens.extend(tokenize(r));
                            post_tokens.push("</think>".to_string());
                        }
                        if let Some(c) = content.as_deref().filter(|s| !s.is_empty()) {
                            post_tokens.extend(tokenize(c));
                        }
                        for (_id, name, args) in calls {
                            post_tokens.push("<tool_call>".to_string());
                            post_tokens.extend(tokenize(name));
                            post_tokens.extend(tokenize(&args.to_string()));
                            post_tokens.push("</tool_call>".to_string());
                        }
                    }
                }
                post_tokens.push("<|im_end|>".to_string());
                post_tokens.push("\n".to_string());
            } else {
                // On golden bake, trim the trailing `<|im_start|>assistant\n` so
                // slot 0 holds `[BOS, reasoning, <|im_start|>system, ..., <|im_end|>\n]`,
                // matching real llama.cpp's saved golden prefix boundary.
                post_tokens.truncate(sys_end);
            }

            g.next_task_id += 1;
            let tid = g.next_task_id;
            if use_slot0 {
                g.slot0.tokens = post_tokens;
                g.slot0.sys_block_end = sys_end;
                g.slot0.id_task = tid;
            } else {
                g.slot1.tokens = post_tokens;
                g.slot1.sys_block_end = sys_end;
                g.slot1.id_task = tid;
            }

            let seq = g.records.len() + 1;
            let re_prefilled = prompt_tokens.saturating_sub(eff_cache_n);
            let hit_pct = if prompt_tokens > 0 {
                (eff_cache_n as f64 / prompt_tokens as f64) * 100.0
            } else {
                0.0
            };
            g.records.push(KvRequestRecord {
                seq,
                is_golden_bake,
                id_slot,
                cache_prompt,
                prompt_tokens,
                cache_n: eff_cache_n,
                raw_lcp,
                re_prefilled,
                hit_pct,
                sys_tools_prefix_matched: sys_tools_matched,
                slot_before_len,
                sys_sha,
                tools_sha,
                tools_count: tools.len(),
                tool_choice,
                reasoning_desc,
                msg_count: messages.len(),
                first_mismatch_idx,
                first_mismatch_detail: mismatch_detail,
                messages,
            });
            (reply, eff_cache_n, g.model_id.clone())
        };

        if !stream_mode {
            let content = match &reply {
                MockReply::Text { content, .. } => content.clone(),
                MockReply::ToolCalls { content, .. } => content.clone().unwrap_or_default(),
            };
            let resp = json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion",
                "model": model_id,
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": content},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": prompt_tokens, "completion_tokens": 1},
                "timings": {"cache_n": cache_n, "predicted_per_second": 50.0}
            });
            write_http_response(stream, 200, "application/json", &resp.to_string()).await;
            return;
        }

        // Streaming SSE response (chunk reasoning in ~100-char slices so the
        // streaming ThinkingLoopDetector scans realistically mid-stream).
        let mut sse = String::new();
        let emit_reasoning = |sse: &mut String, r: &str| {
            let chars: Vec<char> = r.chars().collect();
            for chunk in chars.chunks(100) {
                let piece: String = chunk.iter().collect();
                let c = json!({
                    "choices": [{"index": 0, "delta": {"reasoning_content": piece}}]
                });
                sse.push_str(&format!("data: {c}\n\n"));
            }
        };
        match reply {
            MockReply::Text { content, reasoning } => {
                if let Some(r) = reasoning {
                    emit_reasoning(&mut sse, &r);
                }
                let c = json!({
                    "choices": [{"index": 0, "delta": {"content": content}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": prompt_tokens, "completion_tokens": 12},
                    "timings": {"cache_n": cache_n, "predicted_per_second": 60.0}
                });
                sse.push_str(&format!("data: {c}\n\n"));
            }
            MockReply::ToolCalls {
                calls,
                content,
                reasoning,
            } => {
                if let Some(r) = reasoning {
                    emit_reasoning(&mut sse, &r);
                }
                if let Some(txt) = content {
                    let c = json!({
                        "choices": [{"index": 0, "delta": {"content": txt}}]
                    });
                    sse.push_str(&format!("data: {c}\n\n"));
                }
                let tc_arr: Vec<Value> = calls
                    .into_iter()
                    .enumerate()
                    .map(|(i, (id, name, args))| {
                        json!({
                            "index": i,
                            "id": id,
                            "type": "function",
                            "function": {"name": name, "arguments": args.to_string()}
                        })
                    })
                    .collect();
                let c1 = json!({
                    "choices": [{"index": 0, "delta": {"tool_calls": tc_arr}}]
                });
                let c2 = json!({
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                    "usage": {"prompt_tokens": prompt_tokens, "completion_tokens": 16},
                    "timings": {"cache_n": cache_n, "predicted_per_second": 60.0}
                });
                sse.push_str(&format!("data: {c1}\n\ndata: {c2}\n\n"));
            }
        }
        sse.push_str("data: [DONE]\n\n");
        write_http_response(stream, 200, "text/event-stream", &sse).await;
        return;
    }

    write_http_response(stream, 404, "application/json", r#"{"error":"not found"}"#).await;
}

/// Start a tiny in-process HTTP JSON-RPC MCP server advertising `tool_names`
/// (deliberately in the given unsorted order so `[KV-BUG-1]` + `[KV-BUG-4]`
/// canonical sorting & golden-bake discovery are exercised end-to-end).
pub async fn start_mock_mcp_http(tool_names: Vec<&'static str>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock mcp");
    let addr: SocketAddr = listener.local_addr().unwrap();
    let names: Arc<Vec<String>> = Arc::new(tool_names.into_iter().map(str::to_string).collect());

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let names_c = names.clone();
            tokio::spawn(async move {
                let Some((method, _path, raw_body)) = read_http_request(&mut stream).await else {
                    return;
                };
                if method == "DELETE" {
                    write_http_response(&mut stream, 200, "application/json", "{}").await;
                    return;
                }
                let req: Value = serde_json::from_slice(&raw_body).unwrap_or(json!({}));
                let id = req.get("id").cloned().unwrap_or(json!(1));
                let m = req["method"].as_str().unwrap_or("");
                let resp_val = match m {
                    "initialize" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "mock-mcp", "version": "1.0"}
                        }
                    }),
                    "tools/list" => {
                        let tools: Vec<Value> = names_c
                            .iter()
                            .map(|n| {
                                json!({
                                    "name": n,
                                    "description": format!("Mock MCP tool {n}"),
                                    "inputSchema": {
                                        "type": "object",
                                        "properties": {"query": {"type": "string"}}
                                    }
                                })
                            })
                            .collect();
                        json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools}})
                    }
                    "tools/call" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"content": [{"type": "text", "text": "mock mcp result"}]}
                    }),
                    _ => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
                };
                let body = resp_val.to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: mock-mcp-sess-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });

    format!("http://{addr}/mcp")
}
