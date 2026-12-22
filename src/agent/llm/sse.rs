//! LLM streaming adapters: OpenAI and Gemini SSE parsing, one-shot completions, reasoning-option resolution, and live stream chunk handling. Split from `llm.rs` (v5.20.0).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value;

use crate::tools::truncate_chars;

use super::super::live_turn::{wait_turn_cancel, LiveTurn};

pub(in crate::agent) const MAX_TOOL_ARGS_BYTES: usize = 4 * 1024 * 1024;
pub(in crate::agent) const ERROR_BODY_MAX_BYTES: usize = 64 * 1024;
pub(in crate::agent) const ERROR_BODY_TIMEOUT_SECS: u64 = 15;
pub(in crate::agent) const REQUEST_SEND_TIMEOUT_SECS: u64 = 600;

pub(in crate::agent) fn format_inband_sse_error(provider: &str, err: &Value) -> String {
    let detail = err
        .get("message")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| err.to_string());
    format!("{provider} error: {}", truncate_chars(&detail, 500))
}

/// Read a non-2xx HTTP error body with a 15s deadline, 64 KiB cap, and turn
/// cancel select. Returns `None` when the turn was cancelled mid-read.
pub(in crate::agent) async fn read_error_body_capped(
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
pub(in crate::agent) struct ThinkTagSplitter {
    in_think: bool,
    buf: String,
}

impl ThinkTagSplitter {
    pub(in crate::agent) fn new() -> Self {
        Self {
            in_think: false,
            buf: String::new(),
        }
    }

    pub(in crate::agent) fn push(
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

    pub(in crate::agent) fn flush(
        &mut self,
        mut on_thought: impl FnMut(&str),
        mut on_visible: impl FnMut(&str),
    ) {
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
