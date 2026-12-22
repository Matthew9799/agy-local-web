//! Per-engine probe implementations (llama.cpp, ollama, lm-studio, vllm, openai-compat, gemini). Split from `probe.rs` (v5.20.0); dispatch lives in the parent `engines.rs` module.

use std::time::Instant;

use serde_json::{json, Value};


use super::super::auth_error_message;

pub(in crate::engines) fn base_status_envelope(
    ptype: &str,
    label: &str,
    base_url: &str,
    host: String,
    port: u16,
    mac: &str,
    supports_wol: bool,
) -> Value {
    json!({
        "provider_type": ptype,
        "provider_label": label,
        "desktop_reachable": false,
        "auth_error": false,
        "http_status": 0,
        "error": Value::Null,
        "host": host,
        "port": port,
        "mac": mac,
        "engine": label,
        "engine_mode": "unknown",
        "model": "auto",
        "loaded": false,
        "sleeping": false,
        "loading": false,
        "context_native": Value::Null,
        "gpu": Value::Null,
        "vram_used_mib": Value::Null,
        "kv_cache_usage_pct": Value::Null,
        "base_url": base_url,
        "models": [],
        "loaded_models": [],
        "models_detail": [],
        "reasoning_levels": [],
        "default_reasoning_level": "",
        "native_reasoning_effort": false,
        "reasoning_effort_rejected": [],
        "supports_thinking_toggle": false,
        "capabilities": {},
        "engine_options": {},
        "proxies": {},
        "supports_wol": supports_wol,
        "supports_load": false,
        "supports_unload": false,
        "latency_ms": 0,
    })
}

pub(in crate::engines) fn finalize_auth_error(
    mut out: Value,
    code: u16,
    had_key: bool,
    label: &str,
    t0: Instant,
) -> Value {
    out["desktop_reachable"] = json!(false);
    out["auth_error"] = json!(true);
    out["http_status"] = json!(code);
    out["loaded"] = json!(false);
    out["error"] = json!(auth_error_message(code, had_key, label));
    out["latency_ms"] = json!(t0.elapsed().as_millis() as u64);
    out
}
