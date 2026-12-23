//! Provider presets and default configuration. Split 1:1 from `config.rs` (v5.23.0).

use serde_json::{json, Value};

pub fn provider_presets() -> Value {
    json!({
        "llama_cpp": {
            "label": "llama.cpp (llama-server)",
            "default_base_url": "http://host.docker.internal:8080/v1",
            "default_model": "auto",
            "requires_api_key": false,
            "supports_wol": false
        },
        "ollama": {
            "label": "Ollama",
            "default_base_url": "http://host.docker.internal:11434/v1",
            "default_model": "auto",
            "requires_api_key": false,
            "supports_wol": false
        },
        "lm_studio": {
            "label": "LM Studio",
            "default_base_url": "http://host.docker.internal:1234/v1",
            "default_model": "auto",
            "requires_api_key": false,
            "supports_wol": false
        },
        "vllm": {
            "label": "vLLM / SGLang",
            "default_base_url": "http://host.docker.internal:8000/v1",
            "default_model": "auto",
            "requires_api_key": false,
            "supports_wol": false
        },
        "openai_compat": {
            "label": "OpenAI-Compatible (Local / Remote)",
            "default_base_url": "https://api.openai.com/v1",
            "default_model": "gpt-4o-mini",
            "requires_api_key": true,
            "supports_wol": false
        },
        "strata": {
            "label": "Strata Engine",
            "default_base_url": "http://host.docker.internal:1234/v1",
            "default_model": "auto",
            "requires_api_key": false,
            "supports_wol": true
        },
        "gemini": {
            "label": "Google Gemini Cloud",
            "default_base_url": "",
            "default_model": "gemini-2.5-flash",
            "requires_api_key": true,
            "supports_wol": false
        }
    })
}

pub fn default_config() -> Value {
    json!({
        "provider": {
            "type": "llama_cpp",
            "base_url": "",
            "api_key": "",
            "model": "auto",
            "extra_headers": {},
            "compaction_token_threshold": 96000
        },
        "desktop": {
            "host": "host.docker.internal",
            "port": 1234,
            "mac": "",
            "wol_broadcasts": ["255.255.255.255"],
            "wol_enabled": false,
            "wol_timeout_seconds": 300,
            "wol_poll_interval_seconds": 5,
            "wol_resend_every_seconds": 30
        },
        "strata": {
            "api_key": "",
            "model": "auto",
            "fallback_model": "",
            "auto_load": true,
            "load_timeout_seconds": 300,
            "unload_on_exit": false
        },
        "proxy": {
            "mode": "direct",
            "lms2_proxy_url": "http://host.docker.internal:1236/v1",
            "lms_proxy_url": "http://host.docker.internal:1235/v1",
            "direct_url": "http://host.docker.internal:1234/v1"
        },
        "agent": {
            "lightweight": true,
            "allow_all_tools": false,
            "compaction_token_threshold": 96000,
            "system_instructions": Value::Null,
            "tool_usage_guidance": true
        }
    })
}
