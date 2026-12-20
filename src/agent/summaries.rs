//! Conversation titles, turn push notifications, usage file polling, and SSE frame helpers.

use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};

use crate::config::load_config_cached;
use crate::providers::{get_provider_upstream, get_unified_status};
use crate::push::{list_subscriptions, send_push};
use crate::strata::get_live_context;
use crate::tools::truncate_chars;
use crate::util::lock_unpoison;

use super::live_turn::LiveTurn;
use super::llm::get_gemini_api_key;
use super::sanitize::{
    clean_push_text, format_clean_chat_title, strip_chat_meta_tags, strip_thinking_blocks,
};
use super::transcript::build_bookkeeping_messages;
use super::AgentManager;

fn usage_log_path() -> std::path::PathBuf {
    std::env::var("AGY_USAGE_LOG")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/var/log/mcp-agents/usage.jsonl"))
}

impl AgentManager {
    pub fn schedule_conversation_summary(self: &Arc<Self>, cid: &str) {
        self.schedule_conversation_summary_with_force(cid, false);
    }

    /// Schedule an LLM sidebar-summary generation for `cid` in the background
    /// (title untouched). Deduplicated per conversation via `summary_inflight`.
    /// Defers while a turn is in flight OR a helper LLM call is already running
    /// so the helper never resets the Strata KV slot (this race is what made
    /// summaries inconsistently land). Gives up quietly once a summary exists.
    pub fn schedule_conversation_llm_summary(self: &Arc<Self>, cid: &str) {
        self.schedule_conversation_llm_summary_inner(cid, false);
    }

    /// `force` bypasses the "give up once a summary exists" early return so
    /// callers can refresh an existing sidebar summary (first-turn summary,
    /// post-turn keep-fresh). Retry/deferral logic is identical.
    pub fn schedule_conversation_llm_summary_inner(self: &Arc<Self>, cid: &str, force: bool) {
        let this = self.clone();
        let cid_s = cid.to_string();
        tokio::spawn(async move {
            struct SumInflightGuard {
                mgr: Arc<AgentManager>,
                key: String,
            }
            impl Drop for SumInflightGuard {
                fn drop(&mut self) {
                    lock_unpoison(&self.mgr.summary_inflight).remove(&self.key);
                }
            }
            let key = format!("sum:{cid_s}");
            let mut attempts = 0u8;
            loop {
                {
                    let mut inflight = lock_unpoison(&this.summary_inflight);
                    if !inflight.insert(key.clone()) {
                        return;
                    }
                }
                let _guard = SumInflightGuard {
                    mgr: this.clone(),
                    key: key.clone(),
                };
                let has_summary = this
                    .db
                    .get_conversation(&cid_s)
                    .and_then(|c| c["summary"].as_str().map(str::to_string))
                    .unwrap_or_default();
                if !has_summary.is_empty() && !force {
                    return;
                }
                let busy = this.is_running(&cid_s)
                    || this
                        .helper_llm_inflight
                        .load(std::sync::atomic::Ordering::SeqCst)
                        > 0;
                if !busy {
                    let _ = this.generate_conversation_summary(&cid_s).await;
                    return;
                }
                drop(_guard);
                attempts += 1;
                if attempts >= 8 {
                    tracing::debug!("schedule_conversation_llm_summary: giving up after {attempts} deferrals for {cid_s}");
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
        });
    }

    pub fn schedule_conversation_summary_with_force(self: &Arc<Self>, cid: &str, force: bool) {
        if !force {
            let Some(c) = self.db.get_conversation(cid) else {
                return;
            };
            let existing_title = c["title"].as_str().unwrap_or("");
            let is_generic = existing_title.is_empty()
                || existing_title == "New Chat"
                || existing_title.starts_with("Chat ");
            if !is_generic {
                tracing::debug!(
                    "schedule_conversation_summary: title already set once; never re-updating"
                );
                return;
            }
        }

        {
            let mut inflight = lock_unpoison(&self.summary_inflight);
            if !inflight.insert(cid.to_string()) {
                return;
            }
        }
        struct SummaryInflightGuard {
            mgr: Arc<AgentManager>,
            cid: String,
        }
        impl Drop for SummaryInflightGuard {
            fn drop(&mut self) {
                lock_unpoison(&self.mgr.summary_inflight).remove(&self.cid);
            }
        }
        let this = self.clone();
        let cid_s = cid.to_string();
        tokio::spawn(async move {
            let _guard = SummaryInflightGuard {
                mgr: this.clone(),
                cid: cid_s.clone(),
            };
            let _ = this.refresh_conversation_summary(&cid_s, force).await;
        });
    }

    /// Build the upstream for background helper LLM calls (sidebar summaries,
    /// title refreshes). Helper calls must ride the SAME route as normal turns:
    /// the configured lms2/lms proxy, which injects the real upstream
    /// credentials and manages model loading. The raw provider base_url
    /// 401s against auth-gated Strata backends, which used to silently
    /// degrade every helper summary to the snippet fallback.
    pub(super) async fn helper_upstream(&self, cfg: &Value) -> Value {
        let base = get_provider_upstream(cfg);
        if base["type"].as_str() != Some("strata") {
            return base;
        }
        match crate::strata::resolve_proxy_url(cfg, cfg["proxy"]["mode"].as_str()).await {
            Ok((url, _via)) => json!({
                "type": base["type"].clone(),
                "label": base["label"].clone(),
                "base_url": url,
                // The lms proxies inject the upstream Authorization header
                // themselves; forwarding a (possibly placeholder) provider
                // key here would override it, so leave it empty.
                "api_key": "",
                "model": base["model"].clone(),
                "extra_headers": json!({}),
            }),
            Err(e) => {
                tracing::warn!("helper_upstream: proxies unreachable ({e}); falling back to direct provider URL for helper LLM calls");
                base
            }
        }
    }

    pub async fn refresh_conversation_summary(&self, cid: &str, force: bool) -> Value {
        let Some(conv) = self.db.get_conversation(cid) else {
            return json!({"ok": false, "error": "Conversation not found"});
        };
        let msgs = self.db.get_messages(cid);
        if msgs.is_empty() {
            return json!({"ok": true, "summary": "", "conversation": conv});
        }
        let transcript = conversation_summary_transcript(&msgs, 8, 700);
        let mut cfg = load_config_cached(&self.db);
        if conv["backend"].as_str() == Some("gemini")
            && cfg["provider"]["type"].as_str() != Some("gemini")
        {
            if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
                p.insert("type".to_string(), json!("gemini"));
                p.insert("api_key".to_string(), json!(get_gemini_api_key(&self.db)));
                let gm = conv["model"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("auto"))
                    .unwrap_or("gemini-2.5-flash");
                p.insert("model".to_string(), json!(gm));
            }
        } else if let Some(m) = conv["model"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        {
            if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
                p.insert("model".to_string(), json!(m));
            }
        }
        let upstream = self.helper_upstream(&cfg).await;
        let existing_title = conv["title"].as_str().unwrap_or("");
        let is_generic = existing_title.is_empty()
            || existing_title == "New Chat"
            || existing_title.starts_with("Chat ");

        if !is_generic && !force {
            return json!({"ok": true, "title": existing_title, "summary": "", "conversation": conv});
        }

        let prompt = format!(
            "Generate ONE confident, succinct, grammatically clean chat title (3-5 words) in proper Title Case that directly names the user's core ask.\n\
             Rules:\n\
             - Preserve acronyms/names (Docker, FFmpeg, GPU, SSH, API, MCP, CI).\n\
             - No quotes inside the title, no trailing punctuation, no filler (\"Help With\", \"Discussion Of\", \"User Wants\").\n\
             - Examples: \"Run Docker FFmpeg Version\", \"Web Server Access Troubleshooting\", \"Install Sportarr Docker Container\".\n\
             Respond with ONLY a valid JSON object matching this exact schema (no markdown fences, no extra text):\n\
             {{\"title\": \"<3-5 word Title-Case title>\"}}\n\n{transcript}"
        );
        let raw = self.one_shot_completion(&upstream, &prompt, 64).await;
        let mut new_title = raw
            .as_deref()
            .map(|r| parse_json_or_text_title(&strip_chat_meta_tags(r)))
            .unwrap_or_default();

        if !is_generic && !force {
            new_title.clear();
        }
        let mut updates = serde_json::Map::new();
        if !new_title.is_empty() {
            updates.insert("title".to_string(), json!(new_title));
        }
        // Never blank the sidebar summary here — title refreshes used to wipe
        // conversations.summary, so summaries never stuck around.
        if updates.is_empty() {
            return json!({"ok": true, "title": existing_title, "summary": conv["summary"], "conversation": conv});
        }
        let updated = self.db.update_conversation_fields(cid, &updates);
        if let Some(turn) = self.get_live_turn(cid) {
            let mut g = lock_unpoison(&turn);
            if !new_title.is_empty() {
                g.emit("title", json!({"title": new_title}));
            }
        }
        json!({"ok": true, "title": new_title, "summary": "", "conversation": updated})
    }

    /// LLM-driven sidebar summary: generates a short one-line conversation
    /// summary from the transcript and persists it to `conversations.summary`
    /// with a live SSE push. Retries once when the model returns nothing
    /// parseable so summaries land consistently even on flaky helper calls.
    pub async fn generate_conversation_summary(&self, cid: &str) -> Value {
        let Some(conv) = self.db.get_conversation(cid) else {
            return json!({"ok": false, "error": "Conversation not found"});
        };
        let msgs = self.db.get_messages(cid);
        if msgs.is_empty() {
            return json!({"ok": true, "summary": "", "conversation": conv});
        }
        let transcript = conversation_summary_transcript(&msgs, 10, 800);
        let mut cfg = load_config_cached(&self.db);
        if conv["backend"].as_str() == Some("gemini")
            && cfg["provider"]["type"].as_str() != Some("gemini")
        {
            if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
                p.insert("type".to_string(), json!("gemini"));
                p.insert("api_key".to_string(), json!(get_gemini_api_key(&self.db)));
                let gm = conv["model"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("auto"))
                    .unwrap_or("gemini-2.5-flash");
                p.insert("model".to_string(), json!(gm));
            }
        } else if let Some(m) = conv["model"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        {
            if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
                p.insert("model".to_string(), json!(m));
            }
        }
        let upstream = self.helper_upstream(&cfg).await;
        let prompt = format!(
            "Summarize this conversation in ONE short, concrete line (8-16 words) suitable for a sidebar preview.\n\
             Rules:\n\
             - Capture what was asked and the main outcome or current state.\n\
             - Preserve key identifiers (filenames, services, errors, tools).\n\
             - No markdown fences, no filler preamble, no quotes around the whole summary.\n\
             Respond with ONLY a valid JSON object matching this exact schema:\n\
             {{\"summary\": \"<short one-line summary>\"}}\n\n{transcript}"
        );
        let mut summary = String::new();
        let mut llm_reachable = false;
        for attempt in 0..2 {
            if let Some(raw) = self.one_shot_completion(&upstream, &prompt, 96).await {
                llm_reachable = true;
                let cleaned = strip_chat_meta_tags(&raw);
                let json_summary = serde_json::from_str::<Value>(cleaned.trim())
                    .ok()
                    .and_then(|v| {
                        v.get("summary")
                            .and_then(|s| s.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                let cand = if !json_summary.trim().is_empty() {
                    json_summary
                } else {
                    let (t, s) = parse_title_and_summary(&cleaned);
                    if !s.is_empty() {
                        s
                    } else if !t.is_empty() {
                        t
                    } else {
                        parse_json_or_text_title(&cleaned)
                    }
                };
                let cand = clean_push_text(&cand, 120);
                if !cand.is_empty() {
                    summary = cand;
                    break;
                }
            }
            if attempt == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
        if summary.is_empty() {
            // Only bail out to backfill when the helper LLM route itself is
            // down; when the route answers but the model returned nothing
            // parseable, a snippet still beats a blank sidebar.
            if !llm_reachable {
                tracing::warn!("generate_conversation_summary: helper LLM unreachable for {cid}; leaving summary blank for the next-turn backfill");
                return json!({"ok": false, "error": "helper LLM unreachable", "conversation": conv});
            }
            tracing::warn!("generate_conversation_summary: LLM produced nothing usable for {cid}; using fallback snippet");
            summary = fallback_conversation_summary(&conv, &msgs);
        }
        let mut updates = serde_json::Map::new();
        updates.insert("summary".to_string(), json!(summary.clone()));
        let updated = self.db.update_conversation_fields(cid, &updates);
        if let Some(turn) = self.get_live_turn(cid) {
            let mut g = lock_unpoison(&turn);
            g.emit("summary", json!({"summary": summary.clone()}));
        }
        json!({"ok": true, "summary": summary, "conversation": updated.unwrap_or(conv)})
    }

    pub(super) fn apply_live_chat_meta(
        &self,
        cid: &str,
        turn: &Arc<Mutex<LiveTurn>>,
        title: &str,
        summary: &str,
    ) {
        let mut updates = serde_json::Map::new();
        if !title.is_empty() {
            updates.insert("title".to_string(), json!(title));
        }
        if !summary.is_empty() {
            updates.insert("summary".to_string(), json!(summary));
        }
        if updates.is_empty() {
            return;
        }
        let _ = self.db.update_conversation_fields(cid, &updates);
        let mut g = lock_unpoison(turn);
        if !title.is_empty() {
            g.emit("title", json!({"title": title}));
        }
        if !summary.is_empty() {
            g.emit("summary", json!({"summary": summary}));
        }
    }

    async fn dispatch_turn_done_push(&self, cid: &str, conv_title: &str, body: &str) {
        let _ = send_push(
            &self.db,
            &self.http,
            &format!("{conv_title} — done"),
            body,
            &format!("/?cid={cid}"),
            &format!("turn-{cid}"),
            "",
        )
        .await;
    }

    pub(super) async fn send_turn_push(
        &self,
        cid: &str,
        reply_text: &str,
        upstream: &Value,
        turn_messages: &[Value],
        tools: &[Value],
    ) {
        let subs = list_subscriptions(&self.db);
        let conv = self.db.get_conversation(cid);
        let conv_title = conv
            .as_ref()
            .and_then(|c| c["title"].as_str().map(str::to_string))
            .unwrap_or_else(|| "Antigravity".to_string());
        let fallback = fallback_push_summary(reply_text);

        let mut ctx_messages = build_bookkeeping_messages(turn_messages, reply_text);
        if ctx_messages.is_empty() {
            tracing::warn!("send_turn_push: empty turn transcript; using fallback snippet");
            self.dispatch_turn_done_push(cid, &conv_title, &fallback)
                .await;
            return;
        }

        // IN-CONTEXT bookkeeping: the ask is appended to the exact live transcript
        // (byte-identical prefix => KV cache hit, only the ask is prefilled). One
        // call yields the sidebar title, sidebar summary and push text. The ask and
        // reply are persisted as a hidden message pair so the next turn continues
        // from the same prefix. Never replace this with a standalone one-shot
        // request: that evicts the engine's KV slot for the conversation.
        let (summary, llm_evaluated) = match self
            .context_bookkeeping_completion(cid, &ctx_messages, tools, upstream, 256)
            .await
        {
            Some(raw) => {
                let (title, side, push) = parse_bookkeeping_reply(&raw);
                let push = clean_push_text(&push, 140);
                self.apply_bookkeeping_meta(cid, conv.as_ref(), &title, &side);
                ctx_messages.push(json!({"role": "assistant", "content": raw.trim()}));
                if push.is_empty() {
                    tracing::warn!("send_turn_push empty after clean; using fallback");
                    (fallback, true)
                } else {
                    tracing::info!("send_turn_push in-context LLM summary: {}", push);
                    (push, true)
                }
            }
            None => {
                tracing::warn!("send_turn_push fell back to snippet summary");
                (fallback, false)
            }
        };

        if llm_evaluated {
            self.save_live_transcript(cid, &ctx_messages);
        }

        let _ = self.db.add_message_with_flags(
            cid,
            "assistant",
            &summary,
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
            true,
        );

        if !subs.is_empty() {
            self.dispatch_turn_done_push(cid, &conv_title, &summary)
                .await;
        }
    }

    /// Apply the title/summary produced by the in-context bookkeeping call.
    /// Title only replaces generic/auto titles; the sidebar summary always refreshes.
    fn apply_bookkeeping_meta(&self, cid: &str, conv: Option<&Value>, title: &str, side: &str) {
        let existing = conv.and_then(|c| c["title"].as_str()).unwrap_or("");
        let is_generic =
            existing.is_empty() || existing == "New Chat" || existing.starts_with("Chat ");
        let first_user_prompt_title = self
            .db
            .get_messages(cid)
            .iter()
            .filter(|m| m["role"].as_str() == Some("user"))
            .count()
            <= 1;
        let t = if !title.is_empty() && (is_generic || first_user_prompt_title) {
            title
        } else {
            ""
        };
        if let Some(turn) = self.get_live_turn(cid) {
            self.apply_live_chat_meta(cid, &turn, t, side);
        } else {
            let mut updates = serde_json::Map::new();
            if !t.is_empty() {
                updates.insert("title".to_string(), json!(t));
            }
            if !side.is_empty() {
                updates.insert("summary".to_string(), json!(side));
            }
            if !updates.is_empty() {
                let _ = self.db.update_conversation_fields(cid, &updates);
            }
        }
    }

    pub async fn context_usage(&self, cid: &str) -> Value {
        let mut cfg = load_config_cached(&self.db);
        let conv = self.db.get_conversation(cid);
        let conv_backend = conv
            .as_ref()
            .and_then(|c| c["backend"].as_str())
            .unwrap_or("primary");
        let conv_model = conv
            .as_ref()
            .and_then(|c| c["model"].as_str())
            .unwrap_or("")
            .trim();
        let saved_ctx_used = conv
            .as_ref()
            .and_then(|c| c["context_used"].as_i64())
            .unwrap_or(0);
        let gkey = get_gemini_api_key(&self.db);
        if conv_backend == "gemini" && cfg["provider"]["type"].as_str() != Some("gemini") {
            if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
                p.insert("type".to_string(), json!("gemini"));
                if p.get("api_key")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
                {
                    p.insert("api_key".to_string(), json!(gkey));
                }
                let gm = if !conv_model.is_empty() && !conv_model.eq_ignore_ascii_case("auto") {
                    conv_model
                } else {
                    "gemini-2.5-flash"
                };
                p.insert("model".to_string(), json!(gm));
            }
        } else if !conv_model.is_empty() && !conv_model.eq_ignore_ascii_case("auto") {
            if let Some(p) = cfg.get_mut("provider").and_then(|v| v.as_object_mut()) {
                p.insert("model".to_string(), json!(conv_model));
            }
            if cfg["provider"]["type"].as_str() == Some("strata") {
                if let Some(s) = cfg.get_mut("strata").and_then(|v| v.as_object_mut()) {
                    s.insert("model".to_string(), json!(conv_model));
                }
            }
        }
        let status = get_unified_status(&self.http, &cfg, &gkey).await;
        let native_max = status["context_native"]
            .as_i64()
            .or_else(|| status["context_size"].as_i64())
            .or_else(|| status["strata"]["context_size"].as_i64())
            .unwrap_or(131072);

        let is_running = self.is_running(cid);
        let live_ctx = get_live_context(&self.http, &cfg).await;
        let slot_matches_cid = live_ctx["slot_chat_id"].as_str() == Some(cid);
        let is_last_active = *lock_unpoison(&self.last_active_cid) == cid && saved_ctx_used > 0;
        let use_engine_slot = is_running || slot_matches_cid || is_last_active;

        let mut tokens_used = 0i64;
        let mut msg_cache_n = 0i64;
        let mut source = "none";
        if use_engine_slot {
            if let Some(used) = live_ctx
                .get("context_used")
                .or_else(|| live_ctx.get("tokens_used"))
                .and_then(|v| v.as_i64())
                .filter(|&n| n > 0)
            {
                tokens_used = used;
                source = "engine";
            }
        }
        if tokens_used == 0 && saved_ctx_used > 0 {
            tokens_used = saved_ctx_used;
            source = "message";
        }
        if saved_ctx_used == 0 {
            let msgs = self.db.get_messages(cid);
            if let Some(last_usage) = msgs.iter().rev().find_map(|m| {
                if m["role"].as_str() != Some("assistant") {
                    return None;
                }
                let u = &m["usage"];
                let pt = u["prompt_tokens"].as_i64().filter(|&n| n > 0)?;
                Some((pt, u["cache_n"].as_i64().unwrap_or(0)))
            }) {
                if tokens_used == 0 {
                    tokens_used = last_usage.0;
                    source = "message";
                }
                msg_cache_n = last_usage.1;
            }
        }
        if tokens_used == 0 && use_engine_slot {
            if let Some((_, row)) = read_last_usage() {
                let pn = row["prompt_n"].as_i64().unwrap_or(0);
                let pred = row["predicted_n"].as_i64().unwrap_or(0);
                if pn + pred > 0 {
                    tokens_used = pn + pred;
                    source = "usage_log";
                }
            }
        }
        let completion_tokens = live_ctx["completion_tokens"].as_i64().unwrap_or(0);
        let cache_n = live_ctx["cache_n"].as_i64().unwrap_or(msg_cache_n);
        let max_ctx = native_max.max(4096);
        let pct = ((tokens_used as f64 / max_ctx as f64) * 100.0).min(100.0);
        let rounded_pct = (pct * 10.0).round() / 10.0;
        json!({
            "prompt_tokens": tokens_used,
            "completion_tokens": completion_tokens,
            "cache_n": cache_n,
            "context_native": max_ctx,
            "source": source,
            "running": is_running,
            "kv_cache_usage_pct": live_ctx["kv_cache_usage_pct"],
            "vram_used_mib": live_ctx["vram_used_mib"],
            "tokens_used": tokens_used,
            "context_size": max_ctx,
            "percent": rounded_pct,
            "live": live_ctx,
        })
    }
}

pub fn parse_json_or_text_title(raw: &str) -> String {
    let cleaned = strip_thinking_blocks(raw);
    let trimmed = cleaned.trim();
    if let Some(start) = trimmed.find('{') {
        if let Some(end) = trimmed.rfind('}') {
            if end > start {
                if let Ok(v) = serde_json::from_str::<Value>(&trimmed[start..=end]) {
                    if let Some(t) = v.get("title").and_then(|x| x.as_str()) {
                        let fmt = format_clean_chat_title(t);
                        if !fmt.is_empty() {
                            return fmt;
                        }
                    }
                }
            }
        }
    }
    parse_title_and_summary(trimmed).0
}

pub fn draft_tool_action_summary(prompt: &str, tool_call: &Value) -> String {
    let fname = tool_call["function"]["name"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    let args: Value =
        serde_json::from_str(tool_call["function"]["arguments"].as_str().unwrap_or("{}"))
            .unwrap_or_else(|_| json!({}));
    let target = [
        "Path",
        "path",
        "file_path",
        "DirectoryPath",
        "SearchPath",
        "CommandLine",
        "command",
        "Query",
        "query",
    ]
    .iter()
    .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
    .unwrap_or("")
    .trim();
    let short_target = target.rsplit('/').next().unwrap_or(target).trim();
    let action = match fname.as_str() {
        "read_file" | "view_file" if !short_target.is_empty() => {
            format!("Inspecting {short_target}")
        }
        "edit_file" | "replace_file_content" if !short_target.is_empty() => {
            format!("Updating {short_target}")
        }
        "create_file" | "write_file" | "write_to_file" if !short_target.is_empty() => {
            format!("Writing {short_target}")
        }
        "run_command" if !target.is_empty() => format!("Running {}", clean_push_text(target, 64)),
        "grep_search" | "search_directory" | "find_file" | "find_by_name" | "list_dir"
        | "list_directory" => {
            if !short_target.is_empty() {
                format!("Searching {short_target}")
            } else {
                "Scanning workspace files".to_string()
            }
        }
        _ => String::new(),
    };
    let p_clean = clean_push_text(prompt, 72);
    if action.is_empty() {
        p_clean
    } else if p_clean.is_empty() {
        action
    } else {
        clean_push_text(&format!("{action} — {p_clean}"), 120)
    }
}

pub fn read_last_usage() -> Option<(u64, Value)> {
    let path = usage_log_path();
    let mut file = std::fs::File::open(&path).ok()?;
    let meta = file.metadata().ok()?;
    let len = meta.len();
    let start = len.saturating_sub(8192);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut bytes = Vec::new();
    file.take(8192).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let val = text
        .lines()
        .rev()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .find_map(|l| serde_json::from_str::<Value>(l).ok())?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some((mtime, val))
}

pub fn fallback_push_summary(reply_text: &str) -> String {
    let stripped = strip_thinking_blocks(reply_text);
    let plain_lines: Vec<String> = stripped
        .lines()
        .map(|l| {
            l.trim()
                .trim_start_matches(['#', '*', '-', '>', ' '])
                .replace("**", "")
                .replace('`', "")
        })
        .filter(|l| !l.is_empty() && !l.starts_with("```"))
        .collect();
    let cleaned = clean_push_text(&plain_lines.join(" "), 130);
    if cleaned.is_empty() {
        "Task completed.".to_string()
    } else {
        cleaned
    }
}

pub fn conversation_summary_transcript(
    messages: &[Value],
    max_msgs: usize,
    per_msg: usize,
) -> String {
    let start = messages.len().saturating_sub(max_msgs);
    messages[start..]
        .iter()
        .filter_map(|m| {
            let role = m["role"].as_str().unwrap_or("user").to_ascii_uppercase();
            let text = m["content"].as_str().unwrap_or("").trim();
            if text.is_empty() {
                None
            } else {
                Some(format!("{role}: {}", truncate_chars(text, per_msg)))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn parse_title_and_summary(raw: &str) -> (String, String) {
    let raw = strip_chat_meta_tags(raw);
    let mut title = String::new();
    let mut summary = String::new();
    for line in raw.lines() {
        let t = line.trim();
        let low = t.to_ascii_lowercase();
        if low.starts_with("title:") {
            title = format_clean_chat_title(&t[6..]);
        } else if low.starts_with("summary:") {
            summary = clean_push_text(&t[8..], 140);
        }
    }
    // Plain single-line reply (no `Title:`/`Summary:` prefixes): when only one
    // slot got filled and it is the title, it is actually the summary text —
    // treating it as the title silently dropped summaries (sidebar blanked).
    // An explicit TITLE:/title:"..." line keeps the title slot (callers like
    // parse_json_or_text_title read .0); unprefixed text with no summary is
    // summary text and must stay verbatim, not title-cased.
    let explicit_title = raw.lines().any(|l| {
        let t = l.trim().to_ascii_lowercase();
        t.starts_with("title:") || t.starts_with("title=\"")
    });
    if summary.is_empty() && title.is_empty() {
        if let Some(first_non_empty) = raw.lines().map(str::trim).find(|l| !l.is_empty()) {
            // Unprefixed first line is summary content per the summary prompt
            // contract — keep it verbatim; only title-prefixed text gets title-cased.
            if first_non_empty.to_ascii_lowercase().starts_with("title:") {
                title = format_clean_chat_title(first_non_empty);
            } else {
                summary = clean_push_text(first_non_empty, 140);
            }
        }
    } else if summary.is_empty() && !title.is_empty() && !explicit_title {
        // Unprefixed single-slot text is summary content: keep it verbatim
        // (clean_push_text, no title-casing), per the summary prompt contract.
        summary = clean_push_text(&title, 140);
        title = String::new();
    }
    (title, summary)
}

pub fn fallback_conversation_summary(conv: &Value, messages: &[Value]) -> String {
    for m in messages.iter().rev() {
        let c = m["content"].as_str().unwrap_or("").trim();
        if !c.is_empty() {
            return clean_push_text(c, 120);
        }
    }
    clean_push_text(conv["title"].as_str().unwrap_or("Conversation"), 120)
}

pub fn format_sse(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {}\n\n", data)
}

/// Parse the in-context bookkeeping reply into (title, sidebar summary, push text).
/// Falls back to treating a non-JSON reply as the push sentence.
pub fn parse_bookkeeping_reply(raw: &str) -> (String, String, String) {
    let cleaned = strip_thinking_blocks(&strip_chat_meta_tags(raw));
    let t = cleaned.trim();
    if let (Some(a), Some(b)) = (t.find('{'), t.rfind('}')) {
        if b > a {
            if let Ok(v) = serde_json::from_str::<Value>(&t[a..=b]) {
                let g = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
                let title = format_clean_chat_title(g("title"));
                let side = clean_push_text(g("summary"), 140);
                let mut push = clean_push_text(g("push"), 140);
                if push.is_empty() {
                    push = side.clone();
                }
                return (title, side, push);
            }
        }
    }
    (String::new(), String::new(), clean_push_text(t, 140))
}
