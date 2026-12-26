//! LLM streaming adapters: OpenAI and Gemini SSE parsing, one-shot completions, reasoning-option resolution, and live stream chunk handling. Split from `llm.rs` (v5.20.0).

use std::time::Duration;

use serde_json::{json, Value};

use crate::tools::truncate_chars;

use super::super::sanitize::strip_thinking_blocks;
use super::super::AgentManager;
use super::gemini::{parse_gemini_candidate_text, sanitize_gemini_model_id};
use super::reasoning::get_gemini_api_key;
use super::reasoning::HelperLlmGuard;

impl AgentManager {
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
            let (validated_url, addrs) =
                crate::util::validate_outbound_url_resolved_addrs(&url, false, false)
                    .await
                    .ok()?;
            let host_non_ip = validated_url.host_str().is_some_and(|h| {
                h.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_err()
            });
            if host_non_ip && addrs.is_empty() {
                return None;
            }
            let pinned_holder;
            let gem_client: &reqwest::Client = if host_non_ip {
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
            let resp = gem_client
                .post(validated_url.as_str())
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
        let extra_headers = upstream["extra_headers"].clone();
        let extra_hdrs_map = crate::util::json_string_map(&extra_headers);
        let cached_caps =
            crate::cache::cache_get(&crate::strata::reasoning_caps_cache_key_with_headers(
                &root,
                crate::strata::effective_api_key(api_key),
                &extra_hdrs_map,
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
        let url = format!("{base_url}/chat/completions");
        let (validated_url, addrs) =
            crate::util::validate_outbound_url_resolved_addrs(&url, false, false)
                .await
                .ok()?;
        let host_non_ip = validated_url.host_str().is_some_and(|h| {
            h.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_err()
        });
        if host_non_ip && addrs.is_empty() {
            tracing::warn!("one_shot_completion skipped: empty DNS resolution for host");
            return None;
        }
        let pinned_holder;
        let one_shot_client: &reqwest::Client = if host_non_ip {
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
}
