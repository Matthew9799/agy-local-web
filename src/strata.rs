//! Strata (llama.cpp) backend: URLs, reasoning caps, HTTP helpers, Wake-on-LAN, probing, and model lifecycle.
pub use self::urls::{strata_base_url, probe_clear};
pub(crate) use self::urls::{probe_key, no_redirect_client, strata_upstream_resolved, auth_fingerprint, apply_validated_extra_headers, root_url_preserving_scheme};
pub use self::reasoning::{parse_reasoning_levels_from_template, template_supports_thinking_toggle, effective_api_key, is_placeholder_api_key, key_is_usable};
pub use self::http::{http_json_with_headers, http_json, tcp_reachable};
pub(crate) use self::http::extract_url_host_port;
pub use self::wol::{send_wol_sync, send_wol};
pub(crate) use self::probe::get_strata_live_context_direct;
pub use self::probe::{ reasoning_caps_cache_key, reasoning_caps_cache_key_with_headers, probe_reasoning_capabilities, probe_reasoning_capabilities_with_headers, get_full_status, get_full_status_cached, get_live_context};
pub use self::model::{llama_cpp_ensure_loaded, llama_cpp_unload, ensure_loaded, unload_model, resolve_proxy_url};
pub mod urls;
pub mod reasoning;
pub mod http;
pub mod wol;
pub mod probe;
pub mod model;
