//! Unified multi-engine adapters for LLM discovery, capability detection,
//! sleep-safe health/status polling, lifecycle control (load/wake/unload),
//! and live context/VRAM/KV-cache telemetry.
//!
//! Supported provider types:
//! - `llama_cpp` (single-model mode, `--sleep-idle-seconds`, and router mode)
//! - `ollama` (native `/api/tags`, `/api/ps`, `/api/show`, `/api/version`, `keep_alive`)
//! - `lm_studio` (native v1 `/api/v1/models*`, legacy v0 `/api/v0/models`, OpenAI fallback)
//! - `vllm` (vLLM & SGLang `/health`, `/is_sleeping`, `/sleep`, `/wake_up`, `/metrics`)
//! - `openai_compat` (generic OpenAI-compatible local/cloud endpoints)
//! - `strata` (Niko1221/Strata `/v1/status`, `/v1/load`, `/v1/unload` + llama.cpp fallback)
//! - `gemini` (Google Gemini `v1beta/models` live discovery & `thinkingConfig`)
//!
//! Split 1:1 into `urls`, `errors`, `metrics`, `models`, `gemini`, and
//! `dispatch` (v5.23.0); `caps`, `lifecycle`, and `probe` were already split.

pub mod caps;
pub mod dispatch;
pub mod errors;
pub mod gemini;
pub mod lifecycle;
pub mod metrics;
pub mod models;
pub mod probe;
pub mod urls;

const REASONING_ORDER: &[&str] = &[
    "off", "none", "minimal", "low", "medium", "high", "xhigh", "max",
];

pub use caps::parse_reasoning_caps_from_props;
pub use dispatch::{
    is_engine_loaded_readonly, list_engine_models, persist_reasoning_caps_to_db,
    probe_engine_status, restore_reasoning_caps_from_db, test_engine_connection,
};
pub use errors::auth_error_message;
pub use gemini::gemini_api_base_url;
pub use lifecycle::{get_engine_live_context, load_engine_model, unload_engine_model};
pub use urls::{is_local_host, root_url_from_base, v1_url_from_base};

pub(crate) use gemini::fetch_gemini_models_live;
pub(crate) use metrics::fetch_vllm_metrics_cached;
pub(crate) use models::{
    extract_context_from_openai_item, extract_llama_engine_options, model_matches,
};
pub(crate) use probe::probe_llama_cpp;
