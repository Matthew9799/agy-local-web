//! Per-engine probe implementations (llama.cpp, ollama, lm-studio, vllm,
//! openai-compat, gemini). Split from `engines.rs` (v5.19.0); dispatch
//! lives in the parent `engines.rs` module.

mod common;
mod gemini;
mod llama;
mod lm_studio;
mod ollama;
mod openai;
mod vllm;

pub(crate) use llama::probe_llama_cpp;
pub(in crate::engines) use gemini::probe_gemini;
pub(in crate::engines) use lm_studio::probe_lm_studio;
pub(in crate::engines) use ollama::probe_ollama;
pub(in crate::engines) use openai::probe_openai_compat;
pub(in crate::engines) use vllm::probe_vllm;
