//! Antigravity Local Web Console — Rust backend library.

pub mod agent;
pub mod auth;
pub mod backups;
pub mod cache;
pub mod config;
pub mod contracts;
pub mod db;
pub mod engines;
pub mod extract;
pub mod llama_slots;
pub mod mcp;
pub mod providers;
pub mod pty;
pub mod push;
pub mod scheduler;
pub mod server;
pub mod skills;
pub mod strata;
pub mod tools;
pub mod util;
pub mod workflows;

use std::sync::Arc;

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<db::Database>,
    pub manager: Arc<agent::AgentManager>,
    pub http: reqwest::Client,
    pub static_dir: std::path::PathBuf,
    pub version: &'static str,
    pub build_id: String,
}
