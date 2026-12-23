//! Model matching and model-detail extraction helpers. Split 1:1 from `engines.rs` (v5.23.0).

use serde_json::{json, Value};

pub(crate) fn model_matches(configured: &str, raw_id: &str, clean_id: &str) -> bool {
    let c = configured.trim();
    if c.is_empty() || c.eq_ignore_ascii_case("auto") {
        return false;
    }
    c.eq_ignore_ascii_case(raw_id) || c.eq_ignore_ascii_case(clean_id)
}

pub(crate) fn extract_llama_engine_options(props: &Value) -> Value {
    let mut opts = serde_json::Map::new();
    if let Some(slots) = props.get("total_slots").and_then(|v| v.as_u64()) {
        opts.insert("total_slots".to_string(), json!(slots));
    }
    if let Some(es) = props.get("endpoint_slots").and_then(|v| v.as_bool()) {
        opts.insert("endpoint_slots".to_string(), json!(es));
    }
    if let Some(bi) = props.get("build_info").and_then(|v| v.as_str()) {
        if !bi.is_empty() {
            opts.insert("build_info".to_string(), json!(bi));
        }
    }
    if let Some(params) = props
        .get("default_generation_settings")
        .and_then(|d| d.get("params"))
        .and_then(|p| p.as_object())
    {
        for key in [
            "temperature",
            "top_p",
            "top_k",
            "min_p",
            "repeat_penalty",
            "reasoning_format",
            "chat_format",
        ] {
            if let Some(v) = params.get(key) {
                opts.insert(key.to_string(), v.clone());
            }
        }
    }
    Value::Object(opts)
}

pub(crate) fn extract_context_from_openai_item(item: &Value) -> Option<u64> {
    item["meta"]["n_ctx"]
        .as_u64()
        .filter(|&n| n > 0)
        .or_else(|| item["context_length"].as_u64().filter(|&n| n > 0))
        .or_else(|| item["max_model_len"].as_u64().filter(|&n| n > 0))
        .or_else(|| item["context_window"].as_u64().filter(|&n| n > 0))
        .or_else(|| {
            item["top_provider"]["context_length"]
                .as_u64()
                .filter(|&n| n > 0)
        })
        .or_else(|| item["meta"]["n_ctx_train"].as_u64().filter(|&n| n > 0))
}
