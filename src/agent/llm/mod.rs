//! OpenAI and Gemini streaming adapters, one-shot completions, and in-context bookkeeping calls.

mod gemini;
mod gemini_sse;
mod oneshot;
mod openai;
mod reasoning;
mod sse;
mod stream;
mod stream_gemini;

pub use reasoning::{
    apply_reasoning_opts, get_gemini_api_key, resolve_reasoning_opts, ReasoningRequestOpts,
};
pub(in crate::agent) use reasoning::{StepOutcome, StreamStepMetaCtx};
