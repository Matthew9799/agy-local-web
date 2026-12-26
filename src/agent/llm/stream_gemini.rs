//! LLM streaming adapters: OpenAI and Gemini SSE parsing, one-shot completions, reasoning-option resolution, and live stream chunk handling. Split from `llm.rs` (v5.20.0).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};

use crate::tools::truncate_chars;
use crate::util::lock_unpoison;

use super::super::live_turn::{wait_turn_cancel, LiveTurn};
use super::super::sanitize::StreamMetaParser;
use super::super::AgentManager;
use super::gemini::build_gemini_payload;
use super::gemini::sanitize_gemini_model_id;
use super::gemini_sse::parse_gemini_sse_payload;
use super::reasoning::{build_gemini_thinking_config, StepOutcome, StreamStepMetaCtx};
use super::sse::{read_error_body_capped, REQUEST_SEND_TIMEOUT_SECS};

impl AgentManager {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) async fn stream_gemini_step(
        &self,
        cid: &str,
        model: &str,
        api_key: &str,
        messages: &[Value],
        tools: &[Value],
        force_no_tools: bool,
        turn: &Arc<Mutex<LiveTurn>>,
        meta_ctx: &mut StreamStepMetaCtx,
        reasoning_level: &str,
    ) -> Result<StepOutcome, String> {
        let mut payload = build_gemini_payload(messages, tools);
        if force_no_tools && !tools.is_empty() {
            payload["toolConfig"] = json!({
                "functionCallingConfig": {"mode": "NONE"}
            });
        }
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
        if super::super::loop_detector::loop_detection_enabled_for(false) {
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
}
