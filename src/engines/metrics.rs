//! vLLM / SGLang Prometheus metrics parsing and cached fetching. Split 1:1 from `engines.rs` (v5.23.0).

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::cache::{cache_get, cache_set};
use crate::strata::http_json_with_headers;

pub(crate) fn parse_prometheus_gauge(metrics_text: &str, names: &[&str]) -> Option<f64> {
    for line in metrics_text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        for name in names {
            if let Some(rest) = t.strip_prefix(name) {
                let first_char = rest.chars().next();
                if matches!(first_char, Some(' ' | '\t' | '{')) {
                    let val_str = rest.split_whitespace().last()?;
                    if let Ok(v) = val_str.parse::<f64>() {
                        if v.is_finite() {
                            return Some(v);
                        }
                    }
                }
            }
        }
    }
    None
}

pub(crate) fn parse_vllm_metrics(metrics_text: &str) -> Value {
    let kv_frac = parse_prometheus_gauge(
        metrics_text,
        &[
            "vllm:kv_cache_usage_perc",
            "vllm:gpu_cache_usage_perc",
            "sglang:token_usage",
        ],
    );
    let kv_pct = kv_frac.map(|f| ((f * 100.0) * 10.0).round() / 10.0);
    let running = parse_prometheus_gauge(
        metrics_text,
        &["vllm:num_requests_running", "sglang:num_running_reqs"],
    )
    .map(|v| v.max(0.0).round() as u64);
    let waiting = parse_prometheus_gauge(
        metrics_text,
        &["vllm:num_requests_waiting", "sglang:num_queue_reqs"],
    )
    .map(|v| v.max(0.0).round() as u64);
    let sleep_state = parse_prometheus_gauge(metrics_text, &["vllm:engine_sleep_state"])
        .map(|v| v.max(0.0).round() as u64);
    let hits = parse_prometheus_gauge(
        metrics_text,
        &[
            "vllm:prefix_cache_hits_total",
            "vllm:gpu_prefix_cache_hit_rate",
        ],
    );
    let queries = parse_prometheus_gauge(metrics_text, &["vllm:prefix_cache_queries_total"]);
    let prefix_hit_rate = match (hits, queries) {
        (Some(h), Some(q)) if q > 0.0 => Some(((h / q * 100.0) * 10.0).round() / 10.0),
        (Some(h), None) if (0.0..=1.0).contains(&h) => Some(((h * 100.0) * 10.0).round() / 10.0),
        _ => None,
    };
    json!({
        "kv_cache_usage_pct": kv_pct,
        "num_requests_running": running,
        "num_requests_waiting": waiting,
        "engine_sleep_state": sleep_state,
        "prefix_cache_hit_rate": prefix_hit_rate,
    })
}

pub(crate) async fn fetch_vllm_metrics_cached(
    client: &reqwest::Client,
    root: &str,
    api_key: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
) -> Value {
    let fp = crate::strata::auth_fingerprint(api_key, extra_headers);
    let ckey = format!("vllm_metrics|{root}|{fp}");
    if let Some(hit) = cache_get(&ckey) {
        return hit;
    }
    let (code, _, raw) = http_json_with_headers(
        client,
        &format!("{root}/metrics"),
        reqwest::Method::GET,
        api_key,
        extra_headers,
        None,
        2.0,
    )
    .await;
    if code == 200 && !raw.trim().is_empty() {
        let parsed = parse_vllm_metrics(&raw);
        cache_set(&ckey, parsed.clone(), 2.0);
        return parsed;
    }
    json!({})
}
