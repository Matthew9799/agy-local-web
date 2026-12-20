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

use super::live_turn::LiveTurn;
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
pub(super) struct ReasoningRequestOpts {
    pub reasoning_effort: Option<String>,
    pub enable_thinking: Option<bool>,
}

pub(super) fn resolve_reasoning_opts(
    conv_level: &str,
    caps: &Value,
) -> Option<ReasoningRequestOpts> {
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

pub(super) fn apply_reasoning_opts(body: &mut Value, opts: &ReasoningRequestOpts) {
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
        if let Some((m_title, _)) = parsed_meta {
            if !m_title.is_empty() && meta_ctx.allow_ai_title && !meta_ctx.meta_from_llm {
                self.apply_live_chat_meta(cid, turn, &m_title, "");
                meta_ctx.meta_from_llm = true;
            }
        }
        if !visible.is_empty() {
            text.push_str(&visible);
            let mut g = lock_unpoison(turn);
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
    ) -> Result<StepOutcome, String> {
        let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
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
            if with_reasoning {
                if let Some(opts) = reasoning_opts {
                    apply_reasoning_opts(&mut body, opts);
                }
            }
            let mut req = self.http.post(&url).json(&body);
            if let Some(k) = crate::strata::effective_api_key(api_key) {
                req = req.bearer_auth(k);
            }
            if let Some(hdrs) = extra_headers.as_object() {
                for (k, v) in hdrs {
                    if !k.trim().is_empty() {
                        if let Some(vs) = v.as_str() {
                            req = req.header(k.as_str(), vs);
                        }
                    }
                }
            }
            req
        };

        let cancel_notify = lock_unpoison(turn).cancel_notify.clone();
        let req = build_req(reasoning_opts.is_some());
        let mut resp = tokio::select! {
            _ = cancel_notify.notified() => {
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
            res = req.send() => res.map_err(|e| format!("LLM request failed: {e}"))?,
        };
        if reasoning_opts.is_some() && matches!(resp.status().as_u16(), 400 | 422) {
            tracing::warn!(
                status = resp.status().as_u16(),
                "LLM rejected reasoning options; retrying without reasoning_effort/chat_template_kwargs"
            );
            let retry_req = build_req(false);
            resp = tokio::select! {
                _ = cancel_notify.notified() => {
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
                res = retry_req.send() => res.map_err(|e| format!("LLM retry failed: {e}"))?,
            };
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let err_txt = resp.text().await.unwrap_or_default();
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
        let mut loop_reported = false;

        'stream: loop {
            let idle_dur = if received_any {
                Duration::from_secs(180)
            } else {
                Duration::from_secs(600)
            };
            let chunk = tokio::select! {
                _ = cancel_notify.notified() => {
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
                    raw_buf.push(b'\n');
                } else {
                    break;
                }
                let line = String::from_utf8_lossy(&raw_buf).trim().to_string();
                raw_buf.clear();
                if let Some(payload) = line.strip_prefix("data:").map(str::trim) {
                    if payload == "[DONE]" {
                        saw_done = true;
                    } else if let Ok(v) = serde_json::from_str::<Value>(payload) {
                        if let Some(usage) = v.get("usage") {
                            prompt_tokens =
                                usage["prompt_tokens"].as_i64().unwrap_or(prompt_tokens);
                            completion_tokens = usage["completion_tokens"]
                                .as_i64()
                                .unwrap_or(completion_tokens);
                            if let Some(cached) =
                                usage["prompt_tokens_details"]["cached_tokens"].as_i64()
                            {
                                cache_n = cached;
                            }
                        }
                        if let Some(timings) = v.get("timings") {
                            if let Some(cn) = timings["cache_n"].as_i64() {
                                cache_n = cn;
                            }
                            if let Some(pps) = timings["predicted_per_second"].as_f64() {
                                predicted_per_second = Some(pps);
                            }
                        }
                        if let Some(fr) = v["choices"][0]["finish_reason"].as_str() {
                            if !fr.is_empty() {
                                finish_reason = fr.to_string();
                            }
                        }
                    }
                }
                break;
            };
            received_any = true;
            let bytes = item.map_err(|e| format!("Stream read error: {e}"))?;
            raw_buf.extend_from_slice(&bytes);

            let mut consumed = 0usize;
            while let Some(rel_nl) = raw_buf[consumed..].iter().position(|&b| b == b'\n') {
                let nl = consumed + rel_nl;
                let line = String::from_utf8_lossy(&raw_buf[consumed..nl])
                    .trim()
                    .to_string();
                consumed = nl + 1;
                if !line.starts_with("data:") {
                    continue;
                }
                let payload = line[5..].trim();
                if payload == "[DONE]" {
                    saw_done = true;
                    raw_buf.drain(..consumed);
                    break 'stream;
                }
                let Ok(v) = serde_json::from_str::<Value>(payload) else {
                    continue;
                };
                if let Some(usage) = v.get("usage") {
                    prompt_tokens = usage["prompt_tokens"].as_i64().unwrap_or(prompt_tokens);
                    completion_tokens = usage["completion_tokens"]
                        .as_i64()
                        .unwrap_or(completion_tokens);
                    if let Some(cached) = usage["prompt_tokens_details"]["cached_tokens"].as_i64() {
                        cache_n = cached;
                    }
                }
                if let Some(timings) = v.get("timings") {
                    if let Some(cn) = timings["cache_n"].as_i64() {
                        cache_n = cn;
                    }
                    if let Some(pps) = timings["predicted_per_second"].as_f64() {
                        predicted_per_second = Some(pps);
                    }
                }
                let Some(choice) = v.get("choices").and_then(|c| c.get(0)) else {
                    continue;
                };
                if let Some(fr) = choice.get("finish_reason").and_then(|x| x.as_str()) {
                    if !fr.is_empty() {
                        finish_reason = fr.to_string();
                    }
                }
                let delta = &choice["delta"];
                if let Some(rc) = delta
                    .get("reasoning_content")
                    .or_else(|| delta.get("reasoning"))
                    .and_then(|x| x.as_str())
                {
                    if !rc.is_empty() {
                        self.push_thought_delta(cid, turn, rc, &mut loop_reported);
                    }
                }
                if let Some(c) = delta.get("content").and_then(|x| x.as_str()) {
                    if !c.is_empty() {
                        self.apply_stream_text_chunk(
                            cid,
                            turn,
                            meta_ctx,
                            &mut meta_parser,
                            c,
                            &mut text,
                        );
                    }
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(|x| x.as_array()) {
                    for tc in tcs {
                        let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                        let entry = tool_acc.entry(idx).or_insert_with(|| {
                            (format!("call_{}", idx + 1), String::new(), String::new())
                        });
                        if let Some(id) = tc.get("id").and_then(|x| x.as_str()) {
                            if !id.is_empty() {
                                entry.0 = id.to_string();
                            }
                        }
                        if let Some(n) = tc["function"]["name"].as_str() {
                            entry.1.push_str(n);
                        }
                        if let Some(a) = tc["function"]["arguments"].as_str() {
                            entry.2.push_str(a);
                        }
                    }
                }
            }
            if consumed > 0 {
                raw_buf.drain(..consumed);
            }
        }

        if !saw_done && finish_reason.is_empty() && (!text.is_empty() || !tool_acc.is_empty()) {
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
        // fragment, so a loop that only reaches its repeat count on the last
        // sentence is still caught before the step ends.
        {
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
        let tool_calls = indices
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
        let url = format!(
            "{}/v1beta/models/{model}:streamGenerateContent?alt=sse",
            crate::engines::gemini_api_base_url()
        );
        let cancel_notify = lock_unpoison(turn).cancel_notify.clone();
        let req = self
            .http
            .post(&url)
            .header("x-goog-api-key", api_key)
            .json(&payload);
        let mut resp = tokio::select! {
            _ = cancel_notify.notified() => {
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
            res = req.send() => res.map_err(|e| format!("Gemini request failed: {e}"))?,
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
            let retry_req = self
                .http
                .post(&url)
                .header("x-goog-api-key", api_key)
                .json(&payload);
            resp = tokio::select! {
                _ = cancel_notify.notified() => {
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
                res = retry_req.send() => res.map_err(|e| format!("Gemini retry failed: {e}"))?,
            };
        }
        if !resp.status().is_success() {
            let st = resp.status();
            let err = resp.text().await.unwrap_or_default();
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

        loop {
            let idle_dur = if received_any {
                Duration::from_secs(180)
            } else {
                Duration::from_secs(600)
            };
            let chunk = tokio::select! {
                _ = cancel_notify.notified() => {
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
                    if let Some(payload_str) = line.strip_prefix("data:").map(str::trim) {
                        if let Ok(v) = serde_json::from_str::<Value>(payload_str) {
                            if let Some(um) = v.get("usageMetadata") {
                                prompt_tokens =
                                    um["promptTokenCount"].as_i64().unwrap_or(prompt_tokens);
                                completion_tokens = um["candidatesTokenCount"]
                                    .as_i64()
                                    .unwrap_or(completion_tokens);
                                cache_n = um["cachedContentTokenCount"].as_i64().unwrap_or(cache_n);
                            }
                            if let Some(fr) = v["candidates"][0]["finishReason"].as_str() {
                                if fr.eq_ignore_ascii_case("MAX_TOKENS") {
                                    finish_reason = "length".to_string();
                                }
                            }
                        }
                    }
                }
                break;
            };
            received_any = true;
            let bytes = item.map_err(|e| format!("Gemini stream error: {e}"))?;
            raw_buf.extend_from_slice(&bytes);
            let mut consumed = 0usize;
            while let Some(rel_nl) = raw_buf[consumed..].iter().position(|&b| b == b'\n') {
                let nl = consumed + rel_nl;
                let line = String::from_utf8_lossy(&raw_buf[consumed..nl])
                    .trim()
                    .to_string();
                consumed = nl + 1;
                if !line.starts_with("data:") {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(line[5..].trim()) else {
                    continue;
                };
                if let Some(um) = v.get("usageMetadata") {
                    prompt_tokens = um["promptTokenCount"].as_i64().unwrap_or(prompt_tokens);
                    completion_tokens = um["candidatesTokenCount"]
                        .as_i64()
                        .unwrap_or(completion_tokens);
                    cache_n = um["cachedContentTokenCount"].as_i64().unwrap_or(cache_n);
                }
                if let Some(fr) = v["candidates"][0]["finishReason"].as_str() {
                    if fr.eq_ignore_ascii_case("MAX_TOKENS") {
                        finish_reason = "length".to_string();
                    }
                }
                if let Some(parts) = v["candidates"][0]["content"]["parts"].as_array() {
                    for p in parts {
                        let is_thought =
                            p.get("thought").and_then(|x| x.as_bool()).unwrap_or(false);
                        if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                            if !t.is_empty() {
                                if is_thought {
                                    self.push_thought_delta(cid, turn, t, &mut loop_reported);
                                } else {
                                    self.apply_stream_text_chunk(
                                        cid,
                                        turn,
                                        meta_ctx,
                                        &mut meta_parser,
                                        t,
                                        &mut text,
                                    );
                                }
                            }
                        }
                        if let Some(fc) = p.get("functionCall") {
                            let fname = fc["name"].as_str().unwrap_or("tool");
                            let fargs = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                            let call_id = format!(
                                "call_gm_{}",
                                &uuid::Uuid::new_v4().simple().to_string()[..10]
                            );
                            tool_calls.push(json!({
                                "id": call_id,
                                "type": "function",
                                "function": {"name": fname, "arguments": fargs.to_string()},
                            }));
                        }
                    }
                }
            }
            if consumed > 0 {
                raw_buf.drain(..consumed);
            }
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
        {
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
        let budget = max_tokens.max(512);
        if upstream["type"].as_str() == Some("gemini") {
            let eff_key = if api_key.trim().is_empty() {
                get_gemini_api_key(&self.db)
            } else {
                api_key.to_string()
            };
            if eff_key.trim().is_empty() {
                return None;
            }
            let url = format!(
                "{}/v1beta/models/{model}:generateContent",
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
            let v: Value = resp.json().await.ok()?;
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
        let cached_caps = crate::cache::cache_get(&format!(
            "reasoning_caps|{root}|{}",
            crate::strata::effective_api_key(api_key).unwrap_or("")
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
            let mut req = self.http.post(&url).json(&body);
            if let Some(k) = crate::strata::effective_api_key(api_key) {
                req = req.bearer_auth(k);
            }
            if let Some(hdrs) = extra_headers.as_object() {
                for (k, v) in hdrs {
                    if !k.trim().is_empty() {
                        if let Some(vs) = v.as_str() {
                            req = req.header(k.as_str(), vs);
                        }
                    }
                }
            }
            req.timeout(Duration::from_secs(30)).send()
        };

        let mut resp = match send_chat(true).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("one_shot_completion request failed: {e}");
                return None;
            }
        };
        if resp.status().as_u16() == 400 || resp.status().as_u16() == 422 {
            resp = match send_chat(false).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("one_shot_completion retry failed: {e}");
                    return None;
                }
            };
        }
        if !resp.status().is_success() {
            let st = resp.status();
            let err_txt = resp.text().await.unwrap_or_default();
            tracing::warn!(
                "one_shot_completion HTTP {} from {}: {}",
                st,
                url,
                truncate_chars(&err_txt, 200)
            );
            return None;
        }
        let v: Value = resp.json().await.ok()?;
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
        let budget = max_tokens.max(512);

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
            let url = format!(
                "{}/v1beta/models/{model}:generateContent",
                crate::engines::gemini_api_base_url()
            );
            let resp = self
                .http
                .post(&url)
                .header("x-goog-api-key", eff_key.trim())
                .json(&body)
                .timeout(Duration::from_secs(60))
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
            let v: Value = resp.json().await.ok()?;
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
        let mut body =
            super::transcript::build_bookkeeping_request_body(model, messages, tools, max_tokens);
        // Keep KV-cache prefix byte-identical to stream_openai_step by forwarding the
        // conversation's resolved reasoning options when cached caps report native support.
        if let Some(conv) = self.db.get_conversation(cid) {
            let rlevel = conv["reasoning_level"].as_str().unwrap_or("medium");
            let root = crate::engines::root_url_from_base(base_url);
            if let Some(caps) = crate::cache::cache_get(&format!(
                "reasoning_caps|{root}|{}",
                crate::strata::effective_api_key(api_key).unwrap_or("")
            )) {
                if let Some(ropts) = resolve_reasoning_opts(rlevel, &caps) {
                    apply_reasoning_opts(&mut body, &ropts);
                }
            }
        }
        let mut req = self.http.post(&url).json(&body);
        if let Some(k) = crate::strata::effective_api_key(api_key) {
            req = req.bearer_auth(k);
        }
        if let Some(hdrs) = upstream["extra_headers"].as_object() {
            for (k, v) in hdrs {
                if !k.trim().is_empty() {
                    if let Some(vs) = v.as_str() {
                        req = req.header(k.as_str(), vs);
                    }
                }
            }
        }
        let resp = match req.timeout(Duration::from_secs(120)).send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("context_bookkeeping_completion request failed: {e}");
                return None;
            }
        };
        if !resp.status().is_success() {
            let st = resp.status();
            let err_txt = resp.text().await.unwrap_or_default();
            tracing::warn!(
                "context_bookkeeping_completion HTTP {} from {} (cid={}): {}",
                st,
                url,
                cid,
                truncate_chars(&err_txt, 200)
            );
            return None;
        }
        let v: Value = resp.json().await.ok()?;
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
