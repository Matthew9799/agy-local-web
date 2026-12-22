//! Strata (llama.cpp) backend: URLs, reasoning caps, HTTP helpers, Wake-on-LAN, probing, and model lifecycle.
pub(crate) use self::http::extract_url_host_port;
pub use self::http::{http_json, http_json_with_headers, tcp_reachable};
pub use self::model::{
    ensure_loaded, llama_cpp_ensure_loaded, llama_cpp_unload, resolve_proxy_url, unload_model,
};
pub(crate) use self::probe::get_strata_live_context_direct;
pub use self::probe::{
    get_full_status, get_full_status_cached, get_live_context, probe_reasoning_capabilities,
    probe_reasoning_capabilities_with_headers, reasoning_caps_cache_key,
    reasoning_caps_cache_key_with_headers,
};
pub use self::reasoning::{
    effective_api_key, is_placeholder_api_key, key_is_usable, parse_reasoning_levels_from_template,
    template_supports_thinking_toggle,
};
pub(crate) use self::urls::{apply_validated_extra_headers, auth_fingerprint};
pub use self::urls::{probe_clear, strata_base_url};
pub use self::wol::{send_wol, send_wol_sync};
pub mod http;
pub mod model;
pub mod probe;
pub mod reasoning;
pub mod urls;
pub mod wol;
