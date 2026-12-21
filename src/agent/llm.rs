//! OpenAI and Gemini streaming adapters, one-shot completions, and in-context bookkeeping calls.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};

use crate::db::Database;
use crate::tools::truncate_chars;
use crate::util::lock_unpoison;

use super::live_turn::{wait_turn_cancel, LiveTurn};
use super::sanitize::{strip_thinking_blocks, StreamMetaParser};
use super::AgentManager;

pub fn get_gemini_api_key(db: &Database) -> String {
    if let Some(cfg) = db.get_setting("llm_connection") {
        if cfg["type"].as_str() == Some("gemini") {
            if let Some(k) = cfg["api_key"].as_str() {
                if !k.trim().is_empty() {
                    return k.trim().to_string();
                }
            }
        }
    }
    if let Some(v) = db
        .get_setting("gemini_api_key")
        .and_then(|v| v.as_str().map(str::to_string))
    {
        if !v.trim().is_empty() {
            return v.trim().to_string();
        }
    }
    std::env::var("GEMINI_API_KEY")
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// v5.1.3: RAII guard that marks a background one-shot LLM helper call as in-flight.
struct HelperLlmGuard<'a>(&'a AtomicUsize);

impl<'a> HelperLlmGuard<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for HelperLlmGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug, Default)]
pub struct ReasoningRequestOpts {
    pub reasoning_effort: Option<String>,
    pub enable_thinking: Option<bool>,
}

pub fn resolve_reasoning_opts(conv_level: &str, caps: &Value) -> Option<ReasoningRequestOpts> {
    let level = conv_level.trim().to_ascii_lowercase();
    if level.is_empty() {
        return None;
    }
    let levels: Vec<String> = caps["reasoning_levels"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_ascii_lowercase()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let rejected: Vec<String> = caps["reasoning_effort_rejected"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_ascii_lowercase()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let supports_toggle = caps["supports_thinking_toggle"].as_bool() == Some(true);
    let native_effort = caps["native_reasoning_effort"].as_bool().unwrap_or(true);

    if !native_effort && supports_toggle {
        return Some(ReasoningRequestOpts {
            reasoning_effort: None,
            enable_thinking: Some(level != "off" && level != "none"),
        });
    }

    if !levels.is_empty() {
        if level == "off" || level == "none" {
            if levels.iter().any(|l| l == "none") && !rejected.iter().any(|r| r == "none") {
                return Some(ReasoningRequestOpts {
                    reasoning_effort: Some("none".to_string()),
                    enable_thinking: if supports_toggle { Some(false) } else { None },
                });
            }
            if levels.iter().any(|l| l == "off") && !rejected.iter().any(|r| r == "off") {
                return Some(ReasoningRequestOpts {
                    reasoning_effort: Some("off".to_string()),
                    enable_thinking: if supports_toggle { Some(false) } else { None },
                });
            }
            if supports_toggle {
                return Some(ReasoningRequestOpts {
                    reasoning_effort: None,
                    enable_thinking: Some(false),
                });
            }
            return None;
        }
        if levels.iter().any(|l| l == &level) && !rejected.iter().any(|r| r == &level) {
            return Some(ReasoningRequestOpts {
                reasoning_effort: Some(level),
                enable_thinking: if supports_toggle { Some(true) } else { None },
            });
        }
        return None;
    }
    if supports_toggle {
        return Some(ReasoningRequestOpts {
            reasoning_effort: None,
            enable_thinking: Some(level != "off" && level != "none"),
        });
    }
    None
}

pub fn apply_reasoning_opts(body: &mut Value, opts: &ReasoningRequestOpts) {
    if let Some(ref eff) = opts.reasoning_effort {
        body["reasoning_effort"] = json!(eff);
    }
    if let Some(et) = opts.enable_thinking {
        body["chat_template_kwargs"] = json!({"enable_thinking": et});
    }
}

pub(super) fn build_gemini_thinking_config(model: &str, reasoning_level: &str) -> Option<Value> {
    let m = model.trim().to_ascii_lowercase();
    let lvl = reasoning_level.trim().to_ascii_lowercase();
    if lvl.is_empty() {
        return None;
    }
    if m.starts_with("gemini-3") {
        let level_str = match lvl.as_str() {
            "off" | "none" | "minimal" => "MINIMAL",
            "low" => "LOW",
            "high" | "xhigh" | "max" => "HIGH",
            _ => "MEDIUM",
        };
        return Some(json!({
            "thinkingLevel": level_str,
            "includeThoughts": level_str != "MINIMAL",
        }));
    }
    if m.starts_with("gemini-2.5") {
        let is_flash = m.contains("flash");
        let budget = match lvl.as_str() {
            "off" | "none" => {
                if is_flash {
                    0
                } else {
                    128
                }
            }
            "low" | "minimal" => 1024,
            "high" | "xhigh" | "max" => 24576,
            _ => 8192,
        };
        return Some(json!({
            "thinkingBudget": budget,
            "includeThoughts": budget > 0,
        }));
    }
    None
}

pub(super) struct StepOutcome {
    pub text: String,
    pub tool_calls: Vec<Value>,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_n: i64,
    pub predicted_per_second: Option<f64>,
    pub finish_reason: String,
}

pub(super) struct StreamStepMetaCtx {
    pub enabled: bool,
    pub allow_ai_title: bool,
    pub meta_from_llm: bool,
    /// v5.10.12: visible-content loop already reported this step (mirrors the
    /// `loop_reported` flag used for thinking deltas).
    pub content_loop_reported: bool,
}

fn parse_gemini_candidate_text(v: &Value) -> Option<String> {
    let parts = v["candidates"][0]["content"]["parts"].as_array()?;
    let out: String = parts
        .iter()
        .filter(|p| !p.get("thought").and_then(|t| t.as_bool()).unwrap_or(false))
        .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    let cleaned = strip_thinking_blocks(&out);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn build_gemini_payload(messages: &[Value], tools: &[Value]) -> Value {
    let mut system_parts = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    let mut tc_names: HashMap<String, String> = HashMap::new();
    for m in messages {
        if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) {
            for tc in tcs {
                if let (Some(id), Some(name)) = (tc["id"].as_str(), tc["function"]["name"].as_str())
                {
                    if !id.is_empty() && !name.is_empty() {
                        tc_names.insert(id.to_string(), name.to_string());
                    }
                }
            }
        }
    }
    let push_content = |contents: &mut Vec<Value>, gem_role: &str, mut new_parts: Vec<Value>| {
        if new_parts.is_empty() {
            return;
        }
        if let Some(last) = contents.last_mut() {
            if last["role"].as_str() == Some(gem_role) {
                if let Some(arr) = last.get_mut("parts").and_then(|v| v.as_array_mut()) {
                    arr.append(&mut new_parts);
                    return;
                }
            }
        }
        contents.push(json!({"role": gem_role, "parts": new_parts}));
    };
    for m in messages {
        let role = m["role"].as_str().unwrap_or("user");
        if role == "system" {
            if let Some(s) = m["content"].as_str() {
                system_parts.push(json!({"text": s}));
            }
            continue;
        }
        if role == "tool" {
            let cid = m["tool_call_id"].as_str().unwrap_or("");
            let name = tc_names
                .get(cid)
                .map(|s| s.as_str())
                .unwrap_or(if cid.is_empty() { "tool" } else { cid });
            push_content(
                &mut contents,
                "user",
                vec![
                    json!({"functionResponse": {"name": name, "response": {"output": m["content"]}}}),
                ],
            );
            continue;
        }
        let gem_role = if role == "assistant" { "model" } else { "user" };
        let mut parts = Vec::new();
        if let Some(s) = m["content"].as_str() {
            if !s.is_empty() {
                parts.push(json!({"text": s}));
            }
        }
        if let Some(tcs) = m["tool_calls"].as_array() {
            for tc in tcs {
                let fname = tc["function"]["name"].as_str().unwrap_or("tool");
                let fargs: Value =
                    serde_json::from_str(tc["function"]["arguments"].as_str().unwrap_or("{}"))
                        .unwrap_or_else(|_| json!({}));
                parts.push(json!({"functionCall": {"name": fname, "args": fargs}}));
            }
        }
        push_content(&mut contents, gem_role, parts);
    }

    let mut payload = json!({"contents": contents});
    if !system_parts.is_empty() {
        payload["systemInstruction"] = json!({"parts": system_parts});
    }
    if !tools.is_empty() {
        let decls: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "name": t["function"]["name"],
                    "description": t["function"]["description"],
                    "parameters": t["function"]["parameters"],
                })
            })
            .collect();
        payload["tools"] = json!([{"functionDeclarations": decls}]);
    }
    payload
}

fn sanitize_gemini_model_id(model: &str) -> Result<String, String> {
    let m = model.trim();
    if m.is_empty()
        || m.contains("..")
        || !m
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!("Invalid Gemini model identifier: {m}"));
    }
    Ok(m.to_string())
}

const MAX_TOOL_ARGS_BYTES: usize = 4 * 1024 * 1024;
const ERROR_BODY_MAX_BYTES: usize = 64 * 1024;
const ERROR_BODY_TIMEOUT_SECS: u64 = 15;
const REQUEST_SEND_TIMEOUT_SECS: u64 = 600;

fn format_inband_sse_error(provider: &str, err: &Value) -> String {
    let detail = err
        .get("message")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| err.to_string());
    format!("{provider} error: {}", truncate_chars(&detail, 500))
}

/// Read a non-2xx HTTP error body with a 15s deadline, 64 KiB cap, and turn
/// cancel select. Returns `None` when the turn was cancelled mid-read.
async fn read_error_body_capped(
    resp: reqwest::Response,
    turn: &Arc<Mutex<LiveTurn>>,
) -> Option<String> {
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(ERROR_BODY_TIMEOUT_SECS);
    while buf.len() < ERROR_BODY_MAX_BYTES {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let rem = deadline - now;
        tokio::select! {
            _ = wait_turn_cancel(turn) => return None,
            res = tokio::time::timeout(rem, stream.next()) => {
                match res {
                    Ok(Some(Ok(chunk))) => {
                        let take = (ERROR_BODY_MAX_BYTES - buf.len()).min(chunk.len());
                        buf.extend_from_slice(&chunk[..take]);
                        if take < chunk.len() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Incremental `<think>` / `</think>` tag splitter safe across arbitrary SSE
/// chunk boundaries. ASCII case-insensitive; byte indices match UTF-8 offsets
/// because `to_ascii_lowercase()` never changes byte lengths.
struct ThinkTagSplitter {
    in_think: bool,
    buf: String,
}

impl ThinkTagSplitter {
    fn new() -> Self {
        Self {
            in_think: false,
            buf: String::new(),
        }
    }

    fn push(
        &mut self,
        chunk: &str,
        mut on_thought: impl FnMut(&str),
        mut on_visible: impl FnMut(&str),
    ) {
        if chunk.is_empty() {
            return;
        }
        self.buf.push_str(chunk);
        while !self.buf.is_empty() {
            let (tag, next_state) = if self.in_think {
                ("</think>", false)
            } else {
                ("<think>", true)
            };
            let low = self.buf.to_ascii_lowercase();
            if let Some(pos) = low.find(tag) {
                if pos > 0 {
                    let seg = &self.buf[..pos];
                    if self.in_think {
                        on_thought(seg);
                    } else {
                        on_visible(seg);
                    }
                }
                self.buf.drain(..pos + tag.len());
                self.in_think = next_state;
                continue;
            }
            let hold_from = low.rfind('<').filter(|&lt| {
                let tail = &low[lt..];
                tail.len() < tag.len() && tag.starts_with(tail)
            });
            if let Some(lt) = hold_from {
                if lt > 0 {
                    let seg = &self.buf[..lt];
                    if self.in_think {
                        on_thought(seg);
                    } else {
                        on_visible(seg);
                    }
                    self.buf.drain(..lt);
                }
                break;
            }
            if self.in_think {
                on_thought(&self.buf);
            } else {
                on_visible(&self.buf);
            }
            self.buf.clear();
        }
    }

    fn flush(&mut self, mut on_thought: impl FnMut(&str), mut on_visible: impl FnMut(&str)) {
        if self.buf.is_empty() {
            return;
        }
        let rem = std::mem::take(&mut self.buf);
        if self.in_think {
            on_thought(&rem);
        } else {
            on_visible(&rem);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_openai_sse_payload(
    mgr: &AgentManager,
    cid: &str,
    turn: &Arc<Mutex<LiveTurn>>,
    meta_ctx: &mut StreamStepMetaCtx,
    meta_parser: &mut StreamMetaParser,
    think_splitter: &mut ThinkTagSplitter,
    line: &str,
    text: &mut String,
    prompt_tokens: &mut i64,
    completion_tokens: &mut i64,
    cache_n: &mut i64,
    predicted_per_second: &mut Option<f64>,
    finish_reason: &mut String,
    saw_done: &mut bool,
    loop_reported: &mut bool,
    tool_acc: &mut HashMap<usize, (String, String, String)>,
) -> Result<bool, String> {
    if !line.starts_with("data:") {
        return Ok(false);
    }
    let payload = line[5..].trim();
    if payload == "[DONE]" {
        *saw_done = true;
        return Ok(true);
    }
    let Ok(v) = serde_json::from_str::<Value>(payload) else {
        tracing::warn!(cid = %cid, len = payload.len(), "dropping malformed OpenAI SSE JSON chunk");
        return Ok(false);
    };
    if let Some(err) = v.get("error") {
        if !err.is_null() {
            return Err(format_inband_sse_error("LLM", err));
        }
    }
    if let Some(usage) = v.get("usage") {
        *prompt_tokens = usage["prompt_tokens"].as_i64().unwrap_or(*prompt_tokens);
        *completion_tokens = usage["completion_tokens"]
            .as_i64()
            .unwrap_or(*completion_tokens);
        if let Some(cached) = usage["prompt_tokens_details"]["cached_tokens"].as_i64() {
            *cache_n = cached;
        }
    }
    if let Some(timings) = v.get("timings") {
        if let Some(cn) = timings["cache_n"].as_i64() {
            *cache_n = cn;
        }
        if let Some(pps) = timings["predicted_per_second"].as_f64() {
            *predicted_per_second = Some(pps);
        }
    }
    let Some(choice) = v.get("choices").and_then(|c| c.get(0)) else {
        return Ok(false);
    };
    if let Some(fr) = choice.get("finish_reason").and_then(|x| x.as_str()) {
        if !fr.is_empty() {
            *finish_reason = fr.to_string();
        }
    }
    let delta = &choice["delta"];
    if let Some(rc) = delta
        .get("reasoning_content")
        .or_else(|| delta.get("reasoning"))
        .and_then(|x| x.as_str())
    {
        if !rc.is_empty() {
            mgr.push_thought_delta(cid, turn, rc, loop_reported);
        }
    }
    if let Some(c) = delta.get("content").and_then(|x| x.as_str()) {
        if !c.is_empty() {
            think_splitter.push(
                c,
                |t| mgr.push_thought_delta(cid, turn, t, loop_reported),
                |vis| mgr.apply_stream_text_chunk(cid, turn, meta_ctx, meta_parser, vis, text),
            );
        }
    }
    if let Some(tcs) = delta.get("tool_calls").and_then(|x| x.as_array()) {
        const MAX_TOOL_CALLS_PER_STEP: usize = 64;
        for tc in tcs {
            let idx = if let Some(i) = tc.get("index").and_then(|x| x.as_u64()) {
                i as usize
            } else if let Some(id) = tc
                .get("id")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
            {
                if let Some((&existing_idx, _)) = tool_acc.iter().find(|(_, (eid, _, _))| eid == id)
                {
                    existing_idx
                } else {
                    let mut next = tool_acc.len();
                    while tool_acc.contains_key(&next) {
                        next += 1;
                    }
                    next
                }
            } else if let Some(&last_idx) = tool_acc.keys().max() {
                // Continuation fragment omitting both index and id belongs to the last active call.
                last_idx
            } else {
                0
            };
            if !tool_acc.contains_key(&idx) && tool_acc.len() >= MAX_TOOL_CALLS_PER_STEP {
                return Err(format!(
                    "Tool call count exceeded maximum of {MAX_TOOL_CALLS_PER_STEP} per step"
                ));
            }
            let entry = tool_acc
                .entry(idx)
                .or_insert_with(|| (format!("call_{}", idx + 1), String::new(), String::new()));
            if let Some(id) = tc.get("id").and_then(|x| x.as_str()) {
                if !id.is_empty() {
                    entry.0 = id.to_string();
                }
            }
            if let Some(n) = tc["function"]["name"].as_str() {
                if !n.is_empty() && entry.1 != n {
                    entry.1.push_str(n);
                }
            }
            if let Some(a) = tc["function"]["arguments"].as_str() {
                if entry.2.len().saturating_add(a.len()) > MAX_TOOL_ARGS_BYTES {
                    return Err(format!(
                        "Tool call `{}` arguments exceeded {} MiB limit",
                        entry.1,
                        MAX_TOOL_ARGS_BYTES / (1024 * 1024)
                    ));
                }
                entry.2.push_str(a);
            }
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
fn parse_gemini_sse_payload(
    mgr: &AgentManager,
    cid: &str,
    turn: &Arc<Mutex<LiveTurn>>,
    meta_ctx: &mut StreamStepMetaCtx,
    meta_parser: &mut StreamMetaParser,
    line: &str,
    text: &mut String,
    tool_calls: &mut Vec<Value>,
    prompt_tokens: &mut i64,
    completion_tokens: &mut i64,
    cache_n: &mut i64,
    finish_reason: &mut String,
    loop_reported: &mut bool,
) -> Result<bool, String> {
    if !line.starts_with("data:") {
        return Ok(false);
    }
    let payload = line[5..].trim();
    let Ok(v) = serde_json::from_str::<Value>(payload) else {
        tracing::warn!(cid = %cid, len = payload.len(), "dropping malformed Gemini SSE JSON chunk");
        return Ok(false);
    };
    if let Some(err) = v.get("error") {
        if !err.is_null() {
            return Err(format_inband_sse_error("Gemini", err));
        }
    }
    if let Some(block_reason) = v["promptFeedback"]["blockReason"].as_str() {
        let br = block_reason.trim();
        if !br.is_empty() && !br.eq_ignore_ascii_case("BLOCK_REASON_UNSPECIFIED") {
            return Err(format!("Gemini prompt blocked: {br}"));
        }
    }
    if let Some(um) = v.get("usageMetadata") {
        *prompt_tokens = um["promptTokenCount"].as_i64().unwrap_or(*prompt_tokens);
        *completion_tokens = um["candidatesTokenCount"]
            .as_i64()
            .unwrap_or(*completion_tokens);
        *cache_n = um["cachedContentTokenCount"].as_i64().unwrap_or(*cache_n);
    }
    if let Some(fr) = v["candidates"][0]["finishReason"].as_str() {
        let fr_t = fr.trim();
        if fr_t.eq_ignore_ascii_case("STOP") {
            *finish_reason = "stop".to_string();
        } else if fr_t.eq_ignore_ascii_case("MAX_TOKENS") {
            *finish_reason = "length".to_string();
        } else if !fr_t.is_empty() && !fr_t.eq_ignore_ascii_case("FINISH_REASON_UNSPECIFIED") {
            return Err(format!("Gemini stopped with finishReason: {fr_t}"));
        }
    }
    if let Some(parts) = v["candidates"][0]["content"]["parts"].as_array() {
        for p in parts {
            let is_thought = p.get("thought").and_then(|x| x.as_bool()).unwrap_or(false);
            if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                if !t.is_empty() {
                    if is_thought {
                        mgr.push_thought_delta(cid, turn, t, loop_reported);
                    } else {
                        mgr.apply_stream_text_chunk(cid, turn, meta_ctx, meta_parser, t, text);
                    }
                }
            }
            if let Some(fc) = p.get("functionCall") {
                let fname = fc["name"].as_str().unwrap_or("tool");
                let fargs = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                let args_str = fargs.to_string();
                if args_str.len() > MAX_TOOL_ARGS_BYTES {
                    return Err(format!(
                        "Gemini tool call `{fname}` arguments exceeded {} MiB limit",
                        MAX_TOOL_ARGS_BYTES / (1024 * 1024)
                    ));
                }
                let call_id = format!(
                    "call_gm_{}",
                    &uuid::Uuid::new_v4().simple().to_string()[..10]
                );
                tool_calls.push(json!({
                    "id": call_id,
                    "type": "function",
                    "function": {"name": fname, "arguments": args_str},
                }));
            }
        }
    }
    Ok(false)
}

impl AgentManager {
    pub(super) fn push_thought_delta(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        rc: &str,
        reported: &mut bool,
    ) {
        if rc.is_empty() {
            return;
        }
        let mut g = lock_unpoison(turn);
        g.thinking.push_str(rc);
        g.emit("thought", json!({"delta": rc}));
        // v5.11.0: detection disabled by default (see loop_detector.rs).
        if !super::loop_detector::loop_detection_enabled() {
            return;
        }
        g.loop_detector.feed(rc);
        // Gate the (O(window) periodic + O(k^2) fuzzy-sentence) scan on a
        // character budget: rescanning on every tiny SSE delta dominated the
        // hot path on long turns.
        if !*reported && g.loop_detector.scan_due() {
            if let Some(info) = g.loop_detector.scan() {
                Self::report_loop_detected(&mut g, cid, &info);
                *reported = true;
            }
        }
    }

    /// Mark a detected loop: arm the hidden restart notice for the next step
    /// and emit the `loop_detected` SSE event (shared by the incremental and
    /// stream-end scans).
    fn report_loop_detected(
        g: &mut std::sync::MutexGuard<'_, LiveTurn>,
        cid: &str,
        info: &super::loop_detector::LoopScanInfo,
    ) {
        g.loop_notice_pending = true;
        tracing::warn!(
            cid = cid,
            cycle = info.cycle,
            repeats = info.repeats,
            confidence = info.confidence,
            "thinking loop detected — emitting loop_detected + arming restart notice"
        );
        g.emit(
            "loop_detected",
            json!({
                "active": true,
                "cycle": info.cycle,
                "repeats": info.repeats,
                "confidence": info.confidence,
                "sample": info.sample,
                "detail": "Thinking output is repeating itself — recovery notice queued for the next step.",
            }),
        );
    }

    /// v5.10.12: feed a VISIBLE content delta into the content loop detector
    /// and arm the same hidden restart notice as the thinking detector when a
    /// repetition loop is detected. The thinking detector never sees `content`
    /// deltas, so a model repeating the same pre-tool header across steps was
    /// invisible to it. Returns true when a loop was reported (so the caller
    /// can stop re-scanning the same episode).
    /// NOTE (v5.10.13): the user report that surfaced this turned out to be a
    /// frontend double-render of the overlay, not model repetition — the
    /// detector is kept as a genuine safety net for real content loops.
    /// Feed a VISIBLE content delta into the content loop detector, taking the
    /// turn lock exactly ONCE. Callers must NOT already hold the lock — the
    /// previous shape called this helper while `g` was still alive, which
    /// deadlocked every test that streamed visible text (std::sync::Mutex is
    /// non-reentrant). Returns true when a loop was reported.
    fn feed_content_loop_detector_locked(
        g: &mut std::sync::MutexGuard<'_, LiveTurn>,
        cid: &str,
        visible: &str,
        reported: &mut bool,
    ) -> bool {
        // v5.11.0: detection disabled by default (see loop_detector.rs).
        if !super::loop_detector::loop_detection_enabled() {
            return false;
        }
        if visible.is_empty() || *reported {
            return *reported;
        }
        g.content_loop_detector.feed(visible);
        if g.content_loop_detector.scan_due() {
            if let Some(info) = g.content_loop_detector.scan() {
                Self::report_loop_detected(g, cid, &info);
                *reported = true;
                return true;
            }
        }
        *reported
    }

    fn apply_stream_text_chunk(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        meta_ctx: &mut StreamStepMetaCtx,
        meta_parser: &mut StreamMetaParser,
        raw_chunk: &str,
        text: &mut String,
    ) {
        let (parsed_meta, visible) = meta_parser.push(raw_chunk);
        if let Some((m_title, m_summary)) = parsed_meta {
            let eff_title = if !m_title.is_empty() && meta_ctx.allow_ai_title {
                m_title.as_str()
            } else {
                ""
            };
            if (!eff_title.is_empty() || !m_summary.is_empty()) && !meta_ctx.meta_from_llm {
                self.apply_live_chat_meta(cid, turn, eff_title, &m_summary);
                meta_ctx.meta_from_llm = true;
            }
        }
        if !visible.is_empty() {
            text.push_str(&visible);
            let mut g = lock_unpoison(turn);
            // v5.17.3 sticky: `LiveTurn::content` mirrors the client's
            // visible burst. The first text chunk of a NEW step replaces
            // the previous burst, so reset the overlay before appending
            // this step's first chunk; later chunks of the same step
            // append. `text` (the per-step StepOutcome) is untouched.
            // Steps that emit no text never reach here, so the previous
            // burst stays in the overlay (and on screen) — sticky.
            if !g.step_text_started {
                g.content.clear();
                g.step_text_started = true;
            }
            g.content.push_str(&visible);
            g.emit("text", json!({"delta": visible}));
            // v5.10.12: visible content gets its own loop detection — the
            // thinking detector only ever sees `reasoning_content` deltas.
            // Feed under the SAME guard (no second lock) — see
            // feed_content_loop_detector_locked.
            Self::feed_content_loop_detector_locked(
                &mut g,
                cid,
                &visible,
                &mut meta_ctx.content_loop_reported,
            );
        }
    }

    fn flush_meta_tail(
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        meta_parser: &mut StreamMetaParser,
        text: &mut String,
        content_loop_reported: &mut bool,
    ) {
        let rem = meta_parser.finish();
        if !rem.is_empty() {
            text.push_str(&rem);
            let mut g = lock_unpoison(turn);
            // v5.17.3 sticky: same first-chunk reset as
            // apply_stream_text_chunk — a step whose only visible text is
            // a buffered meta tail still replaces the previous burst.
            if !g.step_text_started {
                g.content.clear();
                g.step_text_started = true;
            }
            g.content.push_str(&rem);
            g.emit("text", json!({"delta": rem}));
            Self::feed_content_loop_detector_locked(&mut g, cid, &rem, content_loop_reported);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn stream_openai_step(
        &self,
        cid: &str,
        base_url: &str,
        api_key: &str,
        extra_headers: &Value,
        model: &str,
        messages: &[Value],
        tools: &[Value],
        turn: &Arc<Mutex<LiveTurn>>,
        meta_ctx: &mut StreamStepMetaCtx,
        reasoning_opts: Option<&ReasoningRequestOpts>,
        pin_slot_zero: bool,
    ) -> Result<StepOutcome, String> {
        let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
        let (validated_url, addrs) =
            crate::util::validate_outbound_url_resolved_addrs(&url, false, false)
                .await
                .map_err(|e| format!("Blocked LLM endpoint URL: {e}"))?;
        let host_non_ip = validated_url.host_str().is_some_and(|h| {
            h.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_err()
        });
        if host_non_ip && addrs.is_empty() {
            return Err(
                "Failed to resolve LLM endpoint host (refusing unpinned fallback)".to_string(),
            );
        }
        let pinned_holder;
        let stream_client: &reqwest::Client = if !addrs.is_empty() && host_non_ip {
            pinned_holder = crate::util::build_pinned_client(
                &validated_url,
                &addrs,
                Duration::from_secs(20),
                None,
            )?;
            &pinned_holder
        } else {
            &self.http
        };
        let extra_hdrs_map = crate::util::json_string_map(extra_headers);
        let eff_key = crate::strata::effective_api_key(api_key);
        let build_req = |with_reasoning: bool| {
            let mut body = json!({
                "model": model,
                "messages": messages,
                "stream": true,
                "stream_options": {"include_usage": true},
            });
            if !tools.is_empty() {
                body["tools"] = json!(tools);
                body["tool_choice"] = json!("auto");
                body["parallel_tool_calls"] = json!(true);
            }
            if pin_slot_zero {
                // llama.cpp golden-prefill: keep every step of a non-subagent
                // turn on slot 0 (the slot the golden prefix was restored
                // into) and ask the server to reuse the cached prefix. Without
                // this, the first turn's unpinned request can land on a slot
                // the golden restore did not warm, paying a full re-prefill
                // even when the prefix was baked. `cache_prompt` is the
                // server default, but set it explicitly so the intent is
                // unambiguous and survives a server-side default change.
                body["id_slot"] = json!(0);
                body["cache_prompt"] = json!(true);
            }
            if with_reasoning {
                if let Some(opts) = reasoning_opts {
                    apply_reasoning_opts(&mut body, opts);
                }
            }
            let mut req = stream_client.post(validated_url.as_str()).json(&body);
            if let Some(k) = eff_key {
                req = req.bearer_auth(k);
            }
            crate::strata::apply_validated_extra_headers(req, &extra_hdrs_map, eff_key.is_some())
        };

        let req = build_req(reasoning_opts.is_some());
        let send_timeout = Duration::from_secs(REQUEST_SEND_TIMEOUT_SECS);
        let mut resp = tokio::select! {
            _ = wait_turn_cancel(turn) => {
                return Ok(StepOutcome {
                    text: String::new(),
                    tool_calls: Vec::new(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    cache_n: 0,
                    predicted_per_second: None,
                    finish_reason: "cancelled".to_string(),
                });
            }
            res = tokio::time::timeout(send_timeout, req.send()) => match res {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return Err(format!("LLM request failed: {}", e.without_url())),
                Err(_) => return Err(format!("LLM request timed out after {REQUEST_SEND_TIMEOUT_SECS}s")),
            },
        };
        if reasoning_opts.is_some() && matches!(resp.status().as_u16(), 400 | 422) {
            tracing::warn!(
                status = resp.status().as_u16(),
                "LLM rejected reasoning options; retrying without reasoning_effort/chat_template_kwargs"
            );
            let retry_req = build_req(false);
            resp = tokio::select! {
                _ = wait_turn_cancel(turn) => {
                    return Ok(StepOutcome {
                        text: String::new(),
                        tool_calls: Vec::new(),
                        prompt_tokens: 0,
                        completion_tokens: 0,
                        cache_n: 0,
                        predicted_per_second: None,
                        finish_reason: "cancelled".to_string(),
                    });
                }
                res = tokio::time::timeout(send_timeout, retry_req.send()) => match res {
                    Ok(Ok(r)) => r,
                    Ok(Err(e)) => return Err(format!("LLM retry failed: {}", e.without_url())),
                    Err(_) => return Err(format!("LLM retry timed out after {REQUEST_SEND_TIMEOUT_SECS}s")),
                },
            };
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let Some(err_txt) = read_error_body_capped(resp, turn).await else {
                return Ok(StepOutcome {
                    text: String::new(),
                    tool_calls: Vec::new(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    cache_n: 0,
                    predicted_per_second: None,
                    finish_reason: "cancelled".to_string(),
                });
            };
            return Err(format!(
                "LLM HTTP {status}: {}",
                truncate_chars(&err_txt, 500)
            ));
        }

        let mut stream = resp.bytes_stream();
        let mut raw_buf: Vec<u8> = Vec::new();
        let mut text = String::new();
        let mut prompt_tokens = 0i64;
        let mut completion_tokens = 0i64;
        let mut cache_n = 0i64;
        let mut predicted_per_second: Option<f64> = None;
        let mut finish_reason = String::new();
        let mut saw_done = false;
        let mut received_any = false;
        let mut tool_acc: HashMap<usize, (String, String, String)> = HashMap::new();
        let mut meta_parser = StreamMetaParser::new(meta_ctx.enabled);
        let mut think_splitter = ThinkTagSplitter::new();
        let mut loop_reported = false;

        let stream_deadline = tokio::time::Instant::now() + Duration::from_secs(3600);
        'stream: loop {
            if tokio::time::Instant::now() >= stream_deadline {
                return Err("Stream exceeded maximum total duration (3600s)".to_string());
            }
            let idle_dur = if received_any {
                Duration::from_secs(180)
            } else {
                Duration::from_secs(600)
            };
            let chunk = tokio::select! {
                _ = wait_turn_cancel(turn) => {
                    think_splitter.flush(
                        |t| self.push_thought_delta(cid, turn, t, &mut loop_reported),
                        |vis| self.apply_stream_text_chunk(cid, turn, meta_ctx, &mut meta_parser, vis, &mut text),
                    );
                    Self::flush_meta_tail(cid, turn, &mut meta_parser, &mut text, &mut meta_ctx.content_loop_reported);
                    return Ok(StepOutcome {
                        text,
                        tool_calls: Vec::new(),
                        prompt_tokens,
                        completion_tokens,
                        cache_n,
                        predicted_per_second,
                        finish_reason: "cancelled".to_string(),
                    });
                }
                res = tokio::time::timeout(idle_dur, stream.next()) => match res {
                    Ok(c) => c,
                    Err(_) => {
                        return Err(format!("Stream idle timeout after {}s", idle_dur.as_secs()));
                    }
                },
            };
            let Some(item) = chunk else {
                if !raw_buf.is_empty() {
                    let line = String::from_utf8_lossy(&raw_buf).trim().to_string();
                    raw_buf.clear();
                    parse_openai_sse_payload(
                        self,
                        cid,
                        turn,
                        meta_ctx,
                        &mut meta_parser,
                        &mut think_splitter,
                        &line,
                        &mut text,
                        &mut prompt_tokens,
                        &mut completion_tokens,
                        &mut cache_n,
                        &mut predicted_per_second,
                        &mut finish_reason,
                        &mut saw_done,
                        &mut loop_reported,
                        &mut tool_acc,
                    )?;
                }
                break;
            };
            received_any = true;
            let bytes = item.map_err(|e| format!("Stream read error: {}", e.without_url()))?;
            const MAX_SSE_LINE_BYTES: usize = 16 * 1024 * 1024;
            if raw_buf.len().saturating_add(bytes.len()) > MAX_SSE_LINE_BYTES {
                return Err("SSE stream line exceeded 16 MiB limit".to_string());
            }
            raw_buf.extend_from_slice(&bytes);

            let mut consumed = 0usize;
            while let Some(rel_nl) = raw_buf[consumed..].iter().position(|&b| b == b'\n') {
                let nl = consumed + rel_nl;
                let line = String::from_utf8_lossy(&raw_buf[consumed..nl])
                    .trim()
                    .to_string();
                consumed = nl + 1;
                if parse_openai_sse_payload(
                    self,
                    cid,
                    turn,
                    meta_ctx,
                    &mut meta_parser,
                    &mut think_splitter,
                    &line,
                    &mut text,
                    &mut prompt_tokens,
                    &mut completion_tokens,
                    &mut cache_n,
                    &mut predicted_per_second,
                    &mut finish_reason,
                    &mut saw_done,
                    &mut loop_reported,
                    &mut tool_acc,
                )? {
                    raw_buf.drain(..consumed);
                    break 'stream;
                }
            }
            if consumed > 0 {
                raw_buf.drain(..consumed);
            }
        }

        if !saw_done && finish_reason.is_empty() && (!text.is_empty() || !tool_acc.is_empty()) {
            finish_reason = "truncated".to_string();
        }

        think_splitter.flush(
            |t| self.push_thought_delta(cid, turn, t, &mut loop_reported),
            |vis| {
                self.apply_stream_text_chunk(cid, turn, meta_ctx, &mut meta_parser, vis, &mut text)
            },
        );
        Self::flush_meta_tail(
            cid,
            turn,
            &mut meta_parser,
            &mut text,
            &mut meta_ctx.content_loop_reported,
        );

        // Stream boundary: one last scan including the final (now-complete)
        // fragment, so a loop that only reaches its repeat count on the last
        // sentence is still caught before the step ends.
        if super::loop_detector::loop_detection_enabled() {
            let mut g = lock_unpoison(turn);
            if !loop_reported {
                if let Some(info) = g.loop_detector.scan_final() {
                    Self::report_loop_detected(&mut g, cid, &info);
                }
            }
            if !meta_ctx.content_loop_reported {
                if let Some(info) = g.content_loop_detector.scan_final() {
                    Self::report_loop_detected(&mut g, cid, &info);
                }
            }
        }

        let mut indices: Vec<usize> = tool_acc.keys().copied().collect();
        indices.sort_unstable();
        let tool_calls: Vec<Value> = indices
            .into_iter()
            .map(|idx| {
                let (id, name, args) = tool_acc.remove(&idx).unwrap();
                json!({
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": if args.is_empty() { "{}".to_string() } else { args }},
                })
            })
            .collect();

        // v5.17.3 sticky: no end-of-step reset here. `LiveTurn::content`
        // keeps the last burst until the next step's first visible chunk
        // replaces it in apply_stream_text_chunk (per-step
        // `step_text_started` reset in the runner loop), so a tool-only
        // step leaves the previous burst in the overlay — and on screen.
        // `last_step_text` still feeds the persisted final reply.

        Ok(StepOutcome {
            text,
            tool_calls,
            prompt_tokens,
            completion_tokens,
            cache_n,
            predicted_per_second,
            finish_reason,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn stream_gemini_step(
        &self,
        cid: &str,
        model: &str,
        api_key: &str,
        messages: &[Value],
        tools: &[Value],
        turn: &Arc<Mutex<LiveTurn>>,
        meta_ctx: &mut StreamStepMetaCtx,
        reasoning_level: &str,
    ) -> Result<StepOutcome, String> {
        let mut payload = build_gemini_payload(messages, tools);
        let has_thinking_cfg =
            if let Some(tc) = build_gemini_thinking_config(model, reasoning_level) {
                if !payload
                    .get("generationConfig")
                    .map(|v| v.is_object())
                    .unwrap_or(false)
                {
                    payload["generationConfig"] = json!({});
                }
                payload["generationConfig"]["thinkingConfig"] = tc;
                true
            } else {
                false
            };
        let safe_model = sanitize_gemini_model_id(model)?;
        let url = format!(
            "{}/v1beta/models/{safe_model}:streamGenerateContent?alt=sse",
            crate::engines::gemini_api_base_url()
        );
        let (validated_url, addrs) =
            crate::util::validate_outbound_url_resolved_addrs(&url, false, false)
                .await
                .map_err(|e| format!("Blocked Gemini endpoint URL: {e}"))?;
        let host_non_ip = validated_url.host_str().is_some_and(|h| {
            h.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_err()
        });
        if host_non_ip && addrs.is_empty() {
            return Err("Failed to resolve Gemini API host".to_string());
        }
        let pinned_holder;
        let gemini_client: &reqwest::Client = if !addrs.is_empty() && host_non_ip {
            pinned_holder = crate::util::build_pinned_client(
                &validated_url,
                &addrs,
                Duration::from_secs(20),
                None,
            )?;
            &pinned_holder
        } else {
            &self.http
        };
        let req = gemini_client
            .post(validated_url.as_str())
            .header("x-goog-api-key", api_key)
            .json(&payload);
        let send_timeout = Duration::from_secs(REQUEST_SEND_TIMEOUT_SECS);
        let mut resp = tokio::select! {
            _ = wait_turn_cancel(turn) => {
                return Ok(StepOutcome {
                    text: String::new(),
                    tool_calls: Vec::new(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    cache_n: 0,
                    predicted_per_second: None,
                    finish_reason: "cancelled".to_string(),
                });
            }
            res = tokio::time::timeout(send_timeout, req.send()) => match res {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return Err(format!("Gemini request failed: {}", e.without_url())),
                Err(_) => return Err(format!("Gemini request timed out after {REQUEST_SEND_TIMEOUT_SECS}s")),
            },
        };
        if has_thinking_cfg && resp.status().as_u16() == 400 {
            tracing::warn!(
                model = model,
                "Gemini rejected thinkingConfig (HTTP 400); retrying without thinkingConfig"
            );
            if let Some(gc) = payload
                .get_mut("generationConfig")
                .and_then(|v| v.as_object_mut())
            {
                gc.remove("thinkingConfig");
                if gc.is_empty() {
                    payload
                        .as_object_mut()
                        .map(|o| o.remove("generationConfig"));
                }
            }
            let retry_req = gemini_client
                .post(validated_url.as_str())
                .header("x-goog-api-key", api_key)
                .json(&payload);
            resp = tokio::select! {
                _ = wait_turn_cancel(turn) => {
                    return Ok(StepOutcome {
                        text: String::new(),
                        tool_calls: Vec::new(),
                        prompt_tokens: 0,
                        completion_tokens: 0,
                        cache_n: 0,
                        predicted_per_second: None,
                        finish_reason: "cancelled".to_string(),
                    });
                }
                res = tokio::time::timeout(send_timeout, retry_req.send()) => match res {
                    Ok(Ok(r)) => r,
                    Ok(Err(e)) => return Err(format!("Gemini retry failed: {}", e.without_url())),
                    Err(_) => return Err(format!("Gemini retry timed out after {REQUEST_SEND_TIMEOUT_SECS}s")),
                },
            };
        }
        if !resp.status().is_success() {
            let st = resp.status();
            let Some(err) = read_error_body_capped(resp, turn).await else {
                return Ok(StepOutcome {
                    text: String::new(),
                    tool_calls: Vec::new(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    cache_n: 0,
                    predicted_per_second: None,
                    finish_reason: "cancelled".to_string(),
                });
            };
            return Err(format!("Gemini HTTP {st}: {}", truncate_chars(&err, 500)));
        }

        let mut stream = resp.bytes_stream();
        let mut raw_buf: Vec<u8> = Vec::new();
        let mut text = String::new();
        let mut tool_calls = Vec::new();
        let mut prompt_tokens = 0i64;
        let mut completion_tokens = 0i64;
        let mut cache_n = 0i64;
        let mut finish_reason = String::new();
        let mut received_any = false;
        let mut loop_reported = false;
        let mut meta_parser = StreamMetaParser::new(meta_ctx.enabled);

        let stream_deadline = tokio::time::Instant::now() + Duration::from_secs(3600);
        'gstream: loop {
            if tokio::time::Instant::now() >= stream_deadline {
                return Err("Gemini stream exceeded maximum total duration (3600s)".to_string());
            }
            let idle_dur = if received_any {
                Duration::from_secs(180)
            } else {
                Duration::from_secs(600)
            };
            let chunk = tokio::select! {
                _ = wait_turn_cancel(turn) => {
                    Self::flush_meta_tail(cid, turn, &mut meta_parser, &mut text, &mut meta_ctx.content_loop_reported);
                    return Ok(StepOutcome {
                        text,
                        tool_calls: Vec::new(),
                        prompt_tokens,
                        completion_tokens,
                        cache_n,
                        predicted_per_second: None,
                        finish_reason: "cancelled".to_string(),
                    });
                }
                res = tokio::time::timeout(idle_dur, stream.next()) => match res {
                    Ok(c) => c,
                    Err(_) => return Err(format!("Gemini stream idle timeout after {}s", idle_dur.as_secs())),
                },
            };
            let Some(item) = chunk else {
                if !raw_buf.is_empty() {
                    let line = String::from_utf8_lossy(&raw_buf).trim().to_string();
                    raw_buf.clear();
                    parse_gemini_sse_payload(
                        self,
                        cid,
                        turn,
                        meta_ctx,
                        &mut meta_parser,
                        &line,
                        &mut text,
                        &mut tool_calls,
                        &mut prompt_tokens,
                        &mut completion_tokens,
                        &mut cache_n,
                        &mut finish_reason,
                        &mut loop_reported,
                    )?;
                }
                break;
            };
            received_any = true;
            let bytes = item.map_err(|e| format!("Gemini stream error: {}", e.without_url()))?;
            const MAX_SSE_LINE_BYTES: usize = 16 * 1024 * 1024;
            if raw_buf.len().saturating_add(bytes.len()) > MAX_SSE_LINE_BYTES {
                return Err("Gemini SSE stream line exceeded 16 MiB limit".to_string());
            }
            raw_buf.extend_from_slice(&bytes);
            let mut consumed = 0usize;
            while let Some(rel_nl) = raw_buf[consumed..].iter().position(|&b| b == b'\n') {
                let nl = consumed + rel_nl;
                let line = String::from_utf8_lossy(&raw_buf[consumed..nl])
                    .trim()
                    .to_string();
                consumed = nl + 1;
                if parse_gemini_sse_payload(
                    self,
                    cid,
                    turn,
                    meta_ctx,
                    &mut meta_parser,
                    &line,
                    &mut text,
                    &mut tool_calls,
                    &mut prompt_tokens,
                    &mut completion_tokens,
                    &mut cache_n,
                    &mut finish_reason,
                    &mut loop_reported,
                )? {
                    raw_buf.drain(..consumed);
                    break 'gstream;
                }
            }
            if consumed > 0 {
                raw_buf.drain(..consumed);
            }
        }

        if finish_reason.is_empty() && (!text.is_empty() || !tool_calls.is_empty()) {
            finish_reason = "truncated".to_string();
        }

        Self::flush_meta_tail(
            cid,
            turn,
            &mut meta_parser,
            &mut text,
            &mut meta_ctx.content_loop_reported,
        );

        // Stream boundary: one last scan including the final (now-complete)
        // fragment so a loop completing its last sentence is still caught.
        if super::loop_detector::loop_detection_enabled() {
            let mut g = lock_unpoison(turn);
            if !loop_reported {
                if let Some(info) = g.loop_detector.scan_final() {
                    Self::report_loop_detected(&mut g, cid, &info);
                }
            }
            if !meta_ctx.content_loop_reported {
                if let Some(info) = g.content_loop_detector.scan_final() {
                    Self::report_loop_detected(&mut g, cid, &info);
                }
            }
        }

        // v5.17.3 sticky: same as stream_openai_step — no end-of-step
        // reset; `LiveTurn::content` keeps the last burst until the next
        // step's first visible chunk replaces it.

        Ok(StepOutcome {
            text,
            tool_calls,
            prompt_tokens,
            completion_tokens,
            cache_n,
            predicted_per_second: None,
            finish_reason,
        })
    }

    pub async fn one_shot_completion(
        &self,
        upstream: &Value,
        prompt: &str,
        max_tokens: i64,
    ) -> Option<String> {
        let _guard = HelperLlmGuard::new(&self.helper_llm_inflight);
        self.one_shot_completion_inner(upstream, prompt, max_tokens)
            .await
    }

    async fn one_shot_completion_inner(
        &self,
        upstream: &Value,
        prompt: &str,
        max_tokens: i64,
    ) -> Option<String> {
        let api_key = upstream["api_key"].as_str().unwrap_or("");
        let model = upstream["model"].as_str().unwrap_or("default");
        let budget = max_tokens.max(1);
        if upstream["type"].as_str() == Some("gemini") {
            let eff_key = if api_key.trim().is_empty() {
                get_gemini_api_key(&self.db)
            } else {
                api_key.to_string()
            };
            if eff_key.trim().is_empty() {
                return None;
            }
            let safe_model = sanitize_gemini_model_id(model).ok()?;
            let url = format!(
                "{}/v1beta/models/{safe_model}:generateContent",
                crate::engines::gemini_api_base_url()
            );
            let resp = self
                .http
                .post(&url)
                .header("x-goog-api-key", eff_key.trim())
                .json(&json!({
                    "contents": [{"parts": [{"text": prompt}]}],
                    "generationConfig": {"maxOutputTokens": budget, "temperature": 0.2},
                }))
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                tracing::warn!("one_shot_completion Gemini HTTP {}", resp.status());
                return None;
            }
            let raw = crate::util::read_response_text_capped(resp, 4 * 1024 * 1024).await;
            let v: Value = serde_json::from_str(&raw).ok()?;
            return parse_gemini_candidate_text(&v);
        }

        let base_url = upstream["base_url"]
            .as_str()
            .unwrap_or("")
            .trim_end_matches('/');
        if base_url.is_empty() {
            tracing::warn!("one_shot_completion skipped: empty base_url");
            return None;
        }
        let root = crate::engines::root_url_from_base(base_url);
        let cached_caps = crate::cache::cache_get(&crate::strata::reasoning_caps_cache_key(
            &root,
            crate::strata::effective_api_key(api_key),
        ));
        let none_rejected = cached_caps
            .as_ref()
            .and_then(|c| c["reasoning_effort_rejected"].as_array())
            .map(|a| {
                a.iter().any(|x| {
                    x.as_str()
                        .map(|s| s.eq_ignore_ascii_case("none"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        let extra_headers = upstream["extra_headers"].clone();
        let url = format!("{base_url}/chat/completions");
        let (validated_url, addrs) =
            crate::util::validate_outbound_url_resolved_addrs(&url, false, false)
                .await
                .ok()?;
        let pinned_holder;
        let one_shot_client: &reqwest::Client = if !addrs.is_empty()
            && validated_url.host_str().is_some_and(|h| {
                h.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_err()
            }) {
            pinned_holder = crate::util::build_pinned_client(
                &validated_url,
                &addrs,
                Duration::from_secs(10),
                Some(Duration::from_secs(30)),
            )
            .ok()?;
            &pinned_holder
        } else {
            &self.http
        };
        let extra_hdrs_map = crate::util::json_string_map(&extra_headers);
        let eff_key = crate::strata::effective_api_key(api_key);
        let messages = json!([{"role": "user", "content": prompt}]);
        let send_chat = |with_no_think: bool| {
            let mut body = json!({
                "model": model,
                "messages": messages,
                "max_tokens": budget,
                "temperature": 0.2,
                "stream": false,
            });
            if with_no_think {
                if !none_rejected {
                    body["reasoning_effort"] = json!("none");
                }
                body["chat_template_kwargs"] = json!({"enable_thinking": false});
            }
            let mut req = one_shot_client.post(validated_url.as_str()).json(&body);
            if let Some(k) = eff_key {
                req = req.bearer_auth(k);
            }
            req = crate::strata::apply_validated_extra_headers(
                req,
                &extra_hdrs_map,
                eff_key.is_some(),
            );
            req.timeout(Duration::from_secs(30)).send()
        };

        let mut resp = match send_chat(true).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("one_shot_completion request failed: {}", e.without_url());
                return None;
            }
        };
        if resp.status().as_u16() == 400 || resp.status().as_u16() == 422 {
            resp = match send_chat(false).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("one_shot_completion retry failed: {}", e.without_url());
                    return None;
                }
            };
        }
        if !resp.status().is_success() {
            let st = resp.status();
            let err_txt = crate::util::read_response_text_capped(resp, 4096).await;
            tracing::warn!(
                "one_shot_completion HTTP {}: {}",
                st,
                truncate_chars(&err_txt, 200)
            );
            return None;
        }
        let body_txt = crate::util::read_response_text_capped(resp, 4 * 1024 * 1024).await;
        let v: Value = serde_json::from_str(&body_txt).ok()?;
        let raw = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
        let cleaned = strip_thinking_blocks(raw);
        if cleaned.is_empty() {
            tracing::warn!(
                "one_shot_completion returned empty visible content (model={})",
                model
            );
            None
        } else {
            Some(cleaned)
        }
    }

    pub(super) async fn context_bookkeeping_completion(
        &self,
        cid: &str,
        messages: &[Value],
        tools: &[Value],
        upstream: &Value,
        max_tokens: i64,
    ) -> Option<String> {
        let _guard = HelperLlmGuard::new(&self.helper_llm_inflight);
        let api_key = upstream["api_key"].as_str().unwrap_or("");
        let model = upstream["model"].as_str().unwrap_or("default");
        let budget = max_tokens.max(1);

        if upstream["type"].as_str() == Some("gemini") {
            let eff_key = if api_key.trim().is_empty() {
                get_gemini_api_key(&self.db)
            } else {
                api_key.to_string()
            };
            if eff_key.trim().is_empty() {
                return None;
            }
            let mut body = build_gemini_payload(messages, tools);
            body["generationConfig"] = json!({"maxOutputTokens": budget, "temperature": 0.2});
            let safe_model = sanitize_gemini_model_id(model).ok()?;
            let url = format!(
                "{}/v1beta/models/{safe_model}:generateContent",
                crate::engines::gemini_api_base_url()
            );
            let (validated_url, addrs) =
                crate::util::validate_outbound_url_resolved_addrs(&url, false, false)
                    .await
                    .ok()?;
            let is_ip_host = validated_url
                .host_str()
                .map(|h| {
                    h.trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok()
                })
                .unwrap_or(false);
            if !is_ip_host && addrs.is_empty() {
                tracing::warn!("context_bookkeeping_completion Gemini DNS resolution failed");
                return None;
            }
            let gem_client = crate::util::build_pinned_client(
                &validated_url,
                &addrs,
                Duration::from_secs(5),
                Some(Duration::from_secs(15)),
            )
            .ok()?;
            let resp = gem_client
                .post(validated_url.as_str())
                .header("x-goog-api-key", eff_key.trim())
                .json(&body)
                .timeout(Duration::from_secs(15))
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                tracing::warn!(
                    "context_bookkeeping_completion Gemini HTTP {}",
                    resp.status()
                );
                return None;
            }
            let raw = crate::util::read_response_text_capped(resp, 4 * 1024 * 1024).await;
            let v: Value = serde_json::from_str(&raw).ok()?;
            return parse_gemini_candidate_text(&v);
        }

        let base_url = upstream["base_url"]
            .as_str()
            .unwrap_or("")
            .trim_end_matches('/');
        if base_url.is_empty() {
            tracing::warn!("context_bookkeeping_completion skipped: empty base_url");
            return None;
        }
        let url = format!("{base_url}/chat/completions");
        let (validated_url, addrs) =
            crate::util::validate_outbound_url_resolved_addrs(&url, false, false)
                .await
                .ok()?;
        let is_ip_host = validated_url
            .host_str()
            .map(|h| {
                h.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok()
            })
            .unwrap_or(false);
        if !is_ip_host && addrs.is_empty() {
            tracing::warn!("context_bookkeeping_completion DNS resolution failed");
            return None;
        }
        let bk_client = crate::util::build_pinned_client(
            &validated_url,
            &addrs,
            Duration::from_secs(5),
            Some(Duration::from_secs(15)),
        )
        .ok()?;
        let mut body =
            super::transcript::build_bookkeeping_request_body(model, messages, tools, max_tokens);
        // Keep KV-cache prefix byte-identical to stream_openai_step by forwarding the
        // conversation's resolved reasoning options when cached caps report native support.
        if let Some(conv) = self.db.get_conversation(cid) {
            let rlevel = conv["reasoning_level"].as_str().unwrap_or("medium");
            let root = crate::engines::root_url_from_base(base_url);
            if let Some(caps) = crate::cache::cache_get(&crate::strata::reasoning_caps_cache_key(
                &root,
                crate::strata::effective_api_key(api_key),
            )) {
                if let Some(ropts) = resolve_reasoning_opts(rlevel, &caps) {
                    apply_reasoning_opts(&mut body, &ropts);
                }
            }
        }
        let extra_hdrs_map = crate::util::json_string_map(&upstream["extra_headers"]);
        let eff_key = crate::strata::effective_api_key(api_key);
        let mut req = bk_client.post(validated_url.as_str()).json(&body);
        if let Some(k) = eff_key {
            req = req.bearer_auth(k);
        }
        req = crate::strata::apply_validated_extra_headers(req, &extra_hdrs_map, eff_key.is_some());
        let resp = match req.timeout(Duration::from_secs(15)).send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    "context_bookkeeping_completion request failed: {}",
                    e.without_url()
                );
                return None;
            }
        };
        if !resp.status().is_success() {
            let st = resp.status();
            let err_txt = crate::util::read_response_text_capped(resp, 4096).await;
            tracing::warn!(
                "context_bookkeeping_completion HTTP {} (cid={}): {}",
                st,
                cid,
                truncate_chars(&err_txt, 200)
            );
            return None;
        }
        let body_txt = crate::util::read_response_text_capped(resp, 4 * 1024 * 1024).await;
        let v: Value = serde_json::from_str(&body_txt).ok()?;
        let raw = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
        let cleaned = strip_thinking_blocks(raw);
        if cleaned.is_empty() {
            tracing::warn!(
                "context_bookkeeping_completion returned empty visible content (model={})",
                model
            );
            None
        } else {
            Some(cleaned)
        }
    }
}
