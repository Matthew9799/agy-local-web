//! LLM streaming adapters: OpenAI and Gemini SSE parsing, one-shot completions, reasoning-option resolution, and live stream chunk handling. Split from `llm.rs` (v5.20.0).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};

use crate::tools::truncate_chars;
use crate::util::lock_unpoison;

use super::super::live_turn::{wait_turn_cancel, LiveTurn};
use super::super::sanitize::StreamMetaParser;
use super::super::AgentManager;
use super::openai::parse_openai_sse_payload;
use super::reasoning::{
    apply_reasoning_opts, ReasoningRequestOpts, StepOutcome, StreamStepMetaCtx,
};
use super::sse::{read_error_body_capped, ThinkTagSplitter, REQUEST_SEND_TIMEOUT_SECS};

impl AgentManager {
    pub(in crate::agent) fn push_thought_delta(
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
        // Profile-aware loop detection: defaults ON for LocalQuantized turns,
        // OFF for remote APIs unless AGY_LOOP_DETECTION overrides.
        if !super::super::loop_detector::loop_detection_enabled_for(g.loop_detection_local) {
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

    /// Fallback extractor for models that emit `[[CHAT_META: title="..." | summary="..."]]`
    /// inside `reasoning_content` / `<think>` instead of visible `content`.
    /// Ignores template placeholders containing `<`/`>` and fires at most once per turn.
    pub(in crate::agent) fn try_extract_thought_meta(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        meta_ctx: &mut StreamStepMetaCtx,
        delta: &str,
    ) {
        const MAX_THOUGHT_META_BUF: usize = 4096;
        if !meta_ctx.enabled || meta_ctx.meta_from_llm || delta.is_empty() {
            return;
        }
        if meta_ctx.thought_meta_buf.len() >= MAX_THOUGHT_META_BUF {
            return;
        }
        meta_ctx.thought_meta_buf.push_str(delta);
        if meta_ctx.thought_meta_buf.len() > MAX_THOUGHT_META_BUF {
            let end = super::super::sanitize::floor_char_boundary(
                &meta_ctx.thought_meta_buf,
                MAX_THOUGHT_META_BUF,
            );
            meta_ctx.thought_meta_buf.truncate(end);
        }
        let low = meta_ctx.thought_meta_buf.to_ascii_lowercase();
        let mut search_from = 0usize;
        while let Some(rel) = low[search_from..].find("[[chat_meta:") {
            let start = search_from + rel + "[[chat_meta:".len();
            let Some((end_rel, close_len)) = super::super::sanitize::find_meta_tag_close(
                &meta_ctx.thought_meta_buf[start..],
                true,
                false,
            ) else {
                break;
            };
            let end = start + end_rel;
            let inner = &meta_ctx.thought_meta_buf[start..end];
            let (raw_title, raw_summary) = super::super::sanitize::parse_chat_meta_tag(inner);
            let is_placeholder = |s: &str| s.contains('<') || s.contains('>');
            let title = if !raw_title.is_empty() && !is_placeholder(&raw_title) {
                super::super::sanitize::format_clean_chat_title(&raw_title)
            } else {
                String::new()
            };
            let summary = if !raw_summary.is_empty() && !is_placeholder(&raw_summary) {
                raw_summary
            } else {
                String::new()
            };
            let eff_title = if !title.is_empty() && meta_ctx.allow_ai_title {
                title.as_str()
            } else {
                ""
            };
            if !eff_title.is_empty() || !summary.is_empty() {
                self.apply_live_chat_meta(cid, turn, eff_title, &summary);
                meta_ctx.meta_from_llm = true;
                if !summary.is_empty() {
                    meta_ctx.meta_summary = summary;
                }
                meta_ctx.thought_meta_buf.clear();
                return;
            }
            search_from = end + close_len;
        }
    }

    /// Mark a detected loop: arm the hidden restart notice for the next step
    /// and emit the `loop_detected` SSE event (shared by the incremental and
    /// stream-end scans).
    pub(in crate::agent) fn report_loop_detected(
        g: &mut std::sync::MutexGuard<'_, LiveTurn>,
        cid: &str,
        info: &super::super::loop_detector::LoopScanInfo,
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
    pub(in crate::agent) fn feed_content_loop_detector_locked(
        g: &mut std::sync::MutexGuard<'_, LiveTurn>,
        cid: &str,
        visible: &str,
        reported: &mut bool,
    ) -> bool {
        // Profile-aware loop detection: defaults ON for LocalQuantized turns,
        // OFF for remote APIs unless AGY_LOOP_DETECTION overrides.
        if !super::super::loop_detector::loop_detection_enabled_for(g.loop_detection_local) {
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

    pub(in crate::agent) fn apply_stream_text_chunk(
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
                if !m_summary.is_empty() {
                    meta_ctx.meta_summary = m_summary;
                }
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

    pub(in crate::agent) fn flush_meta_tail(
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
    pub(in crate::agent) async fn stream_openai_step(
        &self,
        cid: &str,
        base_url: &str,
        api_key: &str,
        extra_headers: &Value,
        model: &str,
        messages: &[Value],
        tools: &[Value],
        force_no_tools: bool,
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
        let host_low = validated_url.host_str().unwrap_or("").to_ascii_lowercase();
        let model_low = model.to_ascii_lowercase();
        let use_openai_cache_key =
            !pin_slot_zero && (host_low == "api.openai.com" || host_low.ends_with(".openai.com"));
        let use_anthropic_cache_ctrl = !pin_slot_zero
            && (host_low.contains("anthropic.com")
                || host_low.contains("openrouter.ai")
                || model_low.contains("claude"));

        let build_req = |with_reasoning: bool, with_cloud_cache: bool, omit_tools_on_none: bool| {
            let mut req_messages: Vec<Value> = messages.to_vec();
            let mut req_tools: Vec<Value> = tools.to_vec();
            // llama.cpp golden-prefill KV invariance (`[KV-BUG-6]`):
            // Jinja chat templates render `tools` inside `messages[0]` (`system`),
            // so appending volatile Tier 3 (`<session_context>`, `<session_metadata>`,
            // `<persona>`, `<resume_note>`) onto `messages[0]` shifts every tool token
            // and misses 100% of golden slot 0 (`cache_n = 0`) on Turn 1.
            // Relocating `\n\n<session_context>...` onto the front of `messages[1]`
            // keeps `messages[0] + tools` 100% byte-identical to `bake.rs` (96%+ Turn-1
            // golden-slot KV hit!) and remains byte-identical across all steps & turns.
            if pin_slot_zero && req_messages.len() >= 2 {
                let is_sys_then_user = req_messages[0]["role"].as_str() == Some("system")
                    && req_messages[1]["role"].as_str() == Some("user");
                if is_sys_then_user {
                    if let Some(sys_txt) = req_messages[0]["content"].as_str().map(str::to_string) {
                        if let Some(idx) = sys_txt.find("\n\n<session_context>") {
                            let static_part = &sys_txt[..idx];
                            let volatile_part = sys_txt[idx..].trim_start_matches('\n');
                            req_messages[0]["content"] = json!(static_part);
                            if let Some(u_txt) =
                                req_messages[1]["content"].as_str().map(str::to_string)
                            {
                                req_messages[1]["content"] =
                                    json!(format!("{volatile_part}\n\n{u_txt}"));
                            } else if let Some(arr) = req_messages[1]["content"].as_array_mut() {
                                arr.insert(
                                    0,
                                    json!({"type": "text", "text": format!("{volatile_part}\n\n")}),
                                );
                            }
                        }
                    }
                }
            }
            if with_cloud_cache && use_anthropic_cache_ctrl {
                // Split Tier 1-2.5 static prefix from volatile Tier 3 <session_context>
                // so Anthropic/OpenRouter caches the cross-session static prefix.
                if let Some(sys) = req_messages
                    .first_mut()
                    .filter(|m| m["role"].as_str() == Some("system"))
                {
                    if let Some(sys_txt) = sys["content"].as_str() {
                        if let Some(idx) = sys_txt.find("\n\n<session_context>") {
                            let (static_part, volatile_part) = sys_txt.split_at(idx);
                            sys["content"] = json!([
                                {
                                    "type": "text",
                                    "text": static_part,
                                    "cache_control": {"type": "ephemeral"}
                                },
                                {
                                    "type": "text",
                                    "text": volatile_part.trim_start_matches('\n')
                                }
                            ]);
                        } else if !sys_txt.is_empty() {
                            sys["content"] = json!([{
                                "type": "text",
                                "text": sys_txt,
                                "cache_control": {"type": "ephemeral"}
                            }]);
                        }
                    }
                }
                if let Some(last_tool) = req_tools.last_mut() {
                    if let Some(obj) = last_tool.as_object_mut() {
                        obj.insert("cache_control".to_string(), json!({"type": "ephemeral"}));
                    }
                }
                // `M03`/`[KV-BUG-5]`: sliding trailing Cache Breakpoint #3 on the
                // latest `user` or `tool` message so multi-turn Anthropic/OpenRouter
                // history is read from cache instead of re-billed every step.
                if req_messages.len() >= 3 {
                    if let Some(tail_msg) = req_messages[1..]
                        .iter_mut()
                        .rev()
                        .find(|m| matches!(m["role"].as_str(), Some("user" | "tool")))
                    {
                        if let Some(txt) = tail_msg["content"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                        {
                            tail_msg["content"] = json!([{
                                "type": "text",
                                "text": txt,
                                "cache_control": {"type": "ephemeral"}
                            }]);
                        } else if let Some(arr) = tail_msg["content"].as_array_mut() {
                            if let Some(last_part) = arr.last_mut().and_then(|v| v.as_object_mut())
                            {
                                last_part.insert(
                                    "cache_control".to_string(),
                                    json!({"type": "ephemeral"}),
                                );
                            }
                        }
                    }
                }
            }
            let mut body = json!({
                "model": model,
                "messages": req_messages,
                "stream": true,
                "stream_options": {"include_usage": true},
            });
            if !req_tools.is_empty() && !(force_no_tools && omit_tools_on_none) {
                body["tools"] = json!(req_tools);
                if force_no_tools {
                    body["tool_choice"] = json!("none");
                } else {
                    body["tool_choice"] = json!("auto");
                    body["parallel_tool_calls"] = json!(true);
                }
            }
            if with_cloud_cache && use_openai_cache_key && !cid.is_empty() {
                body["prompt_cache_key"] = json!(format!("agy:{cid}"));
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

        let has_cloud_cache = use_openai_cache_key || use_anthropic_cache_ctrl;
        let req = build_req(reasoning_opts.is_some(), has_cloud_cache, false);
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
        if (reasoning_opts.is_some() || has_cloud_cache || force_no_tools)
            && matches!(resp.status().as_u16(), 400 | 422)
        {
            tracing::warn!(
                status = resp.status().as_u16(),
                "LLM rejected optional reasoning/cache_control/tool_choice=none fields; retrying with plain payload"
            );
            let retry_req = build_req(false, false, force_no_tools);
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
        let loop_local = lock_unpoison(turn).loop_detection_local;
        if super::super::loop_detector::loop_detection_enabled_for(loop_local) {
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
            .filter_map(|idx| {
                let (id, name, args) = tool_acc.remove(&idx)?;
                Some(json!({
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": if args.is_empty() { "{}".to_string() } else { args }},
                }))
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
}
