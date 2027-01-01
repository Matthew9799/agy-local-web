//! Turn request assembly: system prompt, MCP discovery, tool schemas,
//! initial messages, provider-status model resolution, and reasoning caps.
//! Extracted 1:1 from `execute_single_turn` (v5.21.0); the main loop in
//! `turn.rs` calls these helpers in order.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::providers::get_unified_status_with_db;
use crate::tools::builtin_tool_schemas;
use crate::util::lock_unpoison;

use super::super::prompt::{
    default_compaction_threshold, detect_prompt_profile, max_llm_tool_output_chars,
    PromptBuildOptions, PromptProfile,
};
use super::super::runner_common::TurnRunCtx;
use super::super::transcript::{prepare_continuation_messages, sanitize_live_transcript};
use super::super::AgentManager;

pub(in crate::agent) struct RequestSetup<'a> {
    pub system_prompt: String,
    pub selected_mcp_ids: Vec<String>,
    pub mcp_tool_names: Vec<String>,
    pub tool_schemas: Vec<Value>,
    pub run_ctx: TurnRunCtx<'a>,
    pub messages: Vec<Value>,
    pub is_gemini: bool,
    pub base_url: String,
    pub api_key: String,
    pub extra_headers: Value,
    pub model_id: String,
    pub turn_context_native: i64,
    pub turn_reasoning_opts: Option<super::super::llm::ReasoningRequestOpts>,
    pub profile: PromptProfile,
    pub compaction_limit: usize,
}

impl AgentManager {
    /// Build the system prompt + MCP tool surface and the initial request
    /// message list. Returns `Err(())` when the turn was cancelled mid-setup
    /// and the early-cancel path has settled it (callers must return).
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) async fn assemble_request<'a>(
        &self,
        cid: &'a str,
        conv: &Value,
        workspace: &str,
        read_only: bool,
        subagent_role: &str,
        subagent_run_id: &'a str,
        approval_mode: &str,
        review_file_edits: bool,
        prompt: &'a str,
        user_msg_id: &str,
        assistant_msg_id: &str,
        _is_first_user_msg: bool,
        allow_ai_title: bool,
        configured_compaction_limit: Option<usize>,
        cfg: &Value,
        upstream: &mut Value,
        turn: &'a Arc<Mutex<super::super::live_turn::LiveTurn>>,
        done_guard: &mut super::super::runner_state::TurnDoneGuard,
    ) -> Result<RequestSetup<'a>, ()> {
        let selected_mcp_ids: Vec<String> = conv["mcp_servers"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let mcp_tools = {
            let discovered =
                crate::mcp::discover_enabled_mcp_tools(&self.http, &self.db, &selected_mcp_ids)
                    .await;
            if read_only {
                discovered.into_iter().filter(|t| t.read_only).collect()
            } else {
                discovered
            }
        };
        if lock_unpoison(turn).cancelled {
            self.finish_turn_cancelled_early(
                cid,
                turn,
                assistant_msg_id,
                subagent_run_id,
                done_guard,
            );
            return Err(());
        }
        let mcp_tool_names: Vec<String> =
            mcp_tools.iter().map(|t| t.exposed_name.clone()).collect();
        let mcp_map: HashMap<String, crate::mcp::McpToolSpec> = mcp_tools
            .iter()
            .map(|t| (t.exposed_name.clone(), t.clone()))
            .collect();

        let allow_subagents = subagent_run_id.is_empty() && self.native_subagents_enabled();
        let orchestrator_only = allow_subagents && self.orchestrator_only_enabled();

        // v5.8.0: every enabled MCP tool's FULL schema is advertised on every
        // request to keep the rendered prefix stable. `builtin_tool_schemas`
        // now returns tools canonically sorted by function name (`M02`/`[KV-BUG-1]`)
        // so golden baking (`bake.rs`) and runtime turns match byte-for-byte.
        let tool_schemas = builtin_tool_schemas(
            read_only,
            allow_subagents,
            subagent_run_id.is_empty(),
            orchestrator_only,
            &mcp_tools,
        );

        let is_gemini = upstream["type"].as_str() == Some("gemini");
        let conn_type = upstream["type"].as_str().unwrap_or("openai").to_string();
        let base_url = upstream["base_url"]
            .as_str()
            .unwrap_or("http://127.0.0.1:8080/v1")
            .trim_end_matches('/')
            .to_string();
        let mut api_key = upstream["api_key"].as_str().unwrap_or("").to_string();
        if is_gemini && (api_key.trim().is_empty() || api_key == "none") {
            let gk = super::super::llm::get_gemini_api_key(&self.db);
            if !gk.is_empty() {
                api_key = gk;
            }
        }
        if api_key.trim().is_empty() {
            api_key = "none".to_string();
        }
        let extra_headers = upstream["extra_headers"].clone();
        let mut model_id = upstream["model"].as_str().unwrap_or("default").to_string();
        let gkey_for_status = super::super::llm::get_gemini_api_key(&self.db);
        let turn_status =
            get_unified_status_with_db(&self.http, cfg, &gkey_for_status, Some(&self.db), false)
                .await;
        if lock_unpoison(turn).cancelled {
            self.finish_turn_cancelled_early(
                cid,
                turn,
                assistant_msg_id,
                subagent_run_id,
                done_guard,
            );
            return Err(());
        }
        // Resolve "auto"/"default" and map display names to exact wire raw_id from models_detail.
        let details = turn_status["models_detail"].as_array();
        let is_chat_detail = |d: &Value| {
            let t = d["type"].as_str().unwrap_or("llm").to_ascii_lowercase();
            t != "embedding" && t != "embeddings"
        };
        if model_id.is_empty()
            || model_id.eq_ignore_ascii_case("auto")
            || model_id.eq_ignore_ascii_case("default")
        {
            let loaded_set: Vec<String> = turn_status["loaded_models"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let resolved = details
                .and_then(|arr| {
                    arr.iter()
                        .filter(|d| is_chat_detail(d))
                        .find(|d| {
                            let id = d["id"].as_str().unwrap_or("");
                            let raw = d["raw_id"].as_str().unwrap_or("");
                            loaded_set.iter().any(|lm| {
                                lm.eq_ignore_ascii_case(id) || lm.eq_ignore_ascii_case(raw)
                            })
                        })
                        .and_then(|d| {
                            d["raw_id"]
                                .as_str()
                                .or_else(|| d["id"].as_str())
                                .filter(|s| !s.is_empty())
                                .map(String::from)
                        })
                })
                .or_else(|| {
                    turn_status["model"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("auto"))
                        .map(|s| {
                            details
                                .and_then(|arr| {
                                    arr.iter().find(|d| {
                                        d["id"]
                                            .as_str()
                                            .map(|x| x.eq_ignore_ascii_case(s))
                                            .unwrap_or(false)
                                            || d["raw_id"]
                                                .as_str()
                                                .map(|x| x.eq_ignore_ascii_case(s))
                                                .unwrap_or(false)
                                    })
                                })
                                .and_then(|d| d["raw_id"].as_str())
                                .unwrap_or(s)
                                .to_string()
                        })
                })
                .or_else(|| {
                    details.and_then(|arr| {
                        arr.iter().filter(|d| is_chat_detail(d)).find_map(|d| {
                            d["raw_id"]
                                .as_str()
                                .or_else(|| d["id"].as_str())
                                .filter(|s| !s.is_empty())
                                .map(String::from)
                        })
                    })
                });
            model_id = resolved.unwrap_or_else(|| {
                if is_gemini {
                    "gemini-2.5-flash".to_string()
                } else {
                    "default".to_string()
                }
            });
        } else if let Some(raw_match) = details.and_then(|arr| {
            arr.iter().find_map(|d| {
                let id = d["id"].as_str().unwrap_or("");
                let raw = d["raw_id"].as_str().unwrap_or("");
                if (raw.eq_ignore_ascii_case(&model_id) || id.eq_ignore_ascii_case(&model_id))
                    && !raw.is_empty()
                {
                    Some(raw.to_string())
                } else {
                    None
                }
            })
        }) {
            model_id = raw_match;
        }
        upstream["model"] = json!(model_id);
        let turn_context_native = turn_status["context_native"].as_i64().unwrap_or(0);
        let reasoning_level = conv["reasoning_level"]
            .as_str()
            .unwrap_or("medium")
            .to_string();
        let profile = detect_prompt_profile(&conn_type, &model_id, &reasoning_level);
        let compaction_limit =
            configured_compaction_limit.unwrap_or_else(|| default_compaction_threshold(profile));
        let system_prompt = self.build_system_prompt_with_ctx(
            cid,
            conv,
            workspace,
            read_only,
            subagent_role,
            PromptBuildOptions {
                profile,
                mcp_tool_names: Some(&mcp_tool_names),
                allow_ai_title: allow_ai_title && subagent_run_id.is_empty(),
            },
        );
        let blocked_shell_patterns: Vec<String> = self
            .db
            .get_setting("blocked_shell_patterns")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .filter(|s| !s.trim().is_empty())
            .collect();
        let untrusted_nonce = if profile == PromptProfile::LocalQuantized {
            None
        } else {
            use hmac::{Hmac, Mac};
            use sha2::Sha256;
            let secret = crate::auth::get_secret(&self.db);
            let mut mac = match Hmac::<Sha256>::new_from_slice(&secret) {
                Ok(m) => m,
                Err(_) => Hmac::<Sha256>::new_from_slice(b"agy-fallback").expect("non-empty key"),
            };
            mac.update(cid.as_bytes());
            let d = mac.finalize().into_bytes();
            Some(format!("{:02x}{:02x}{:02x}{:02x}", d[0], d[1], d[2], d[3]))
        };
        let run_ctx = TurnRunCtx {
            cid,
            turn,
            workspace: workspace.to_string(),
            approval_mode: approval_mode.to_string(),
            review_file_edits,
            allow_outside_reads: conv["allow_outside_reads"].as_bool().unwrap_or(false),
            read_only,
            allow_subagents,
            orchestrator_only,
            mcp_map,
            prompt,
            assistant_msg_id: assistant_msg_id.to_string(),
            subagent_run_id,
            max_llm_tool_output_chars: max_llm_tool_output_chars(profile),
            blocked_shell_patterns,
            untrusted_nonce,
        };
        let messages = self.build_initial_messages_for_ctx(
            &run_ctx,
            &system_prompt,
            user_msg_id,
            compaction_limit,
        );
        // `[SCAR-25]`: spotlight any `[Attached file: ...]` blocks inside the
        // trailing user message so third-party uploaded text cannot impersonate
        // system or user instructions.
        let mut messages = messages;
        if let Some(last) = messages
            .last_mut()
            .filter(|m| m["role"].as_str() == Some("user"))
        {
            if let Some(txt) = last["content"].as_str() {
                if txt.contains("[Attached file:") {
                    let spotlighted =
                        spotlight_attached_file_blocks(txt, run_ctx.untrusted_nonce.as_deref());
                    last["content"] = json!(spotlighted);
                }
            }
        }
        let turn_reasoning_opts =
            super::super::llm::resolve_reasoning_opts(&reasoning_level, &turn_status);
        // Cache resolved caps under the key `one_shot_completion` checks so
        // compaction matches stream_openai_step's reasoning configuration.
        if !is_gemini {
            let root = crate::engines::root_url_from_base(&base_url);
            let extra_hdrs_map = crate::util::json_string_map(&extra_headers);
            let ckey = crate::strata::reasoning_caps_cache_key_with_headers(
                &root,
                crate::strata::effective_api_key(&api_key),
                &extra_hdrs_map,
            );
            crate::cache::cache_set(
                &ckey,
                json!({
                    "reasoning_levels": turn_status["reasoning_levels"],
                    "default_reasoning_level": turn_status["default_reasoning_level"],
                    "native_reasoning_effort": turn_status["native_reasoning_effort"],
                    "reasoning_effort_rejected": turn_status["reasoning_effort_rejected"],
                    "supports_thinking_toggle": turn_status["supports_thinking_toggle"],
                }),
                60.0,
            );
        }

        Ok(RequestSetup {
            system_prompt,
            selected_mcp_ids,
            mcp_tool_names,
            tool_schemas,
            run_ctx,
            messages,
            is_gemini,
            base_url,
            api_key,
            extra_headers,
            model_id,
            turn_context_native,
            turn_reasoning_opts,
            profile,
            compaction_limit,
        })
    }

    /// v5.8.1: steer-after-stop prefill fix. When a queued prompt is promoted
    /// into a new LiveTurn, the previous (steered) turn has already persisted a
    /// canonical transcript that ends with that queued user prompt. Reusing the
    /// warm transcript preserves the KV prefix; appending the prompt again would
    /// create a duplicate user message and invalidate the prefix.
    pub(in crate::agent) fn build_initial_messages_for_ctx(
        &self,
        run_ctx: &TurnRunCtx<'_>,
        system_prompt: &str,
        user_msg_id: &str,
        compaction_limit: usize,
    ) -> Vec<Value> {
        let queued_prompt_is_trailing_user = self
            .load_live_transcript(run_ctx.cid)
            .map(|prior| {
                let sanitized = sanitize_live_transcript(&prior);
                sanitized
                    .last()
                    .map(|m| {
                        m["role"].as_str() == Some("user")
                            && m["content"].as_str().unwrap_or("").trim() == run_ctx.prompt.trim()
                    })
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if queued_prompt_is_trailing_user {
            self.load_live_transcript(run_ctx.cid)
                .and_then(|prior| prepare_continuation_messages(&prior, system_prompt, ""))
                .unwrap_or_else(|| {
                    self.build_initial_turn_messages(
                        run_ctx,
                        system_prompt,
                        user_msg_id,
                        compaction_limit,
                    )
                })
        } else {
            self.build_initial_turn_messages(run_ctx, system_prompt, user_msg_id, compaction_limit)
        }
    }
}

fn spotlight_attached_file_blocks(text: &str, nonce: Option<&str>) -> String {
    // Parse exact matching backtick fence lengths so inner triple-backticks inside
    // attached Markdown/code files cannot prematurely close the spotlight wrapper.
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("[Attached file:") {
        let at_line_start = pos == 0 || rest.as_bytes()[pos - 1] == b'\n';
        if !at_line_start {
            let cut = pos + "[Attached file:".len();
            out.push_str(&rest[..cut]);
            rest = &rest[cut..];
            continue;
        }
        out.push_str(&rest[..pos]);
        let candidate = &rest[pos..];
        let Some(header_end) = candidate.find('\n') else {
            out.push_str(candidate);
            return out;
        };
        let after_header = &candidate[header_end + 1..];
        let fence_len = after_header.bytes().take_while(|&b| b == b'`').count();
        if fence_len < 3 {
            out.push_str(&candidate[..header_end + 1]);
            rest = after_header;
            continue;
        }
        let Some(fence_line_end) = after_header.find('\n') else {
            out.push_str(candidate);
            return out;
        };
        let closing_fence = "`".repeat(fence_len);
        let body = &after_header[fence_line_end + 1..];
        let mut cursor = 0usize;
        let mut block_end: Option<usize> = None;
        for line in body.split_inclusive('\n') {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed == closing_fence {
                block_end = Some(header_end + 1 + fence_line_end + 1 + cursor + line.len());
                break;
            }
            cursor += line.len();
        }
        let end = block_end.unwrap_or(candidate.len());
        let wrapped = super::super::sanitize::wrap_untrusted_output_with_nonce(
            "attached_file",
            &candidate[..end],
            nonce,
        );
        out.push_str(&wrapped);
        rest = &candidate[end..];
    }
    out.push_str(rest);
    out
}
