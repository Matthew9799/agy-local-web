//! Postgres store for last-live reasoning (thinking) capability snapshots.
//!
//! Probes return heuristic `low/medium/high` fallbacks when the LLM server is
//! idle/unloaded and `/props` (or its equivalent) is unavailable. Those
//! guesses must never be persisted as truth: only live-probed caps are stored,
//! keyed by provider type + normalized base URL + model id, so a later idle
//! poll can restore the last observed levels/default instead of inventing them.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use super::{now_ts, Database};

/// Composite key identifying one (provider, endpoint, model) capability row.
/// Kept inside one TEXT primary key to reuse the existing CREATE TABLE /
/// ADD COLUMN migration machinery without a composite-PK special case.
pub fn reasoning_caps_key(provider_type: &str, base_url: &str, model: &str) -> String {
    format!(
        "{}|{}|{}",
        provider_type.trim().to_lowercase(),
        base_url.trim().trim_end_matches('/'),
        model.trim()
    )
}

impl Database {
    /// Persist a live-probed reasoning caps snapshot. `caps` is the caps object
    /// produced by a probe (`reasoning_levels`, `default_reasoning_level`,
    /// `native_reasoning_effort`, `reasoning_effort_rejected`,
    /// `supports_thinking_toggle`, `capabilities`). The caller MUST only call
    /// this when the probe actually reached the server; heuristics and empty
    /// results are filtered here as defense-in-depth.
    pub fn reasoning_caps_store(
        &self,
        provider_type: &str,
        base_url: &str,
        model: &str,
        caps: &Value,
    ) -> Result<()> {
        let levels: Vec<String> = caps["reasoning_levels"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_lowercase()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if levels.is_empty() || model.trim().is_empty() || model.eq_ignore_ascii_case("auto") {
            return Ok(());
        }
        let default_level = caps["default_reasoning_level"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let native = caps["native_reasoning_effort"].as_bool().unwrap_or(false);
        let rejected: Vec<String> = caps["reasoning_effort_rejected"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_lowercase()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let toggle = caps["supports_thinking_toggle"].as_bool().unwrap_or(false);
        let capabilities = caps
            .get("capabilities")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        let source = if native || toggle {
            "live"
        } else {
            "live_empty"
        };
        let key = reasoning_caps_key(provider_type, base_url, model);
        let now = now_ts();
        let ptype = provider_type.trim().to_lowercase();
        let base = base_url.trim().trim_end_matches('/').to_string();
        let mdl = model.trim().to_string();
        let levels_json = serde_json::to_string(&levels).map_err(|e| anyhow!("{e}"))?;
        let rejected_json = serde_json::to_string(&rejected).map_err(|e| anyhow!("{e}"))?;
        let caps_json = serde_json::to_string(&capabilities).map_err(|e| anyhow!("{e}"))?;
        self.with_client(move |c| {
            c.execute(
                "INSERT INTO model_reasoning_caps (
                    key, provider_type, base_url, model, reasoning_levels_json,
                    default_reasoning_level, native_reasoning_effort,
                    reasoning_effort_rejected_json, supports_thinking_toggle,
                    capabilities_json, source, updated_at
                ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
                ON CONFLICT (key) DO UPDATE SET
                    provider_type = EXCLUDED.provider_type,
                    base_url = EXCLUDED.base_url,
                    model = EXCLUDED.model,
                    reasoning_levels_json = EXCLUDED.reasoning_levels_json,
                    default_reasoning_level = EXCLUDED.default_reasoning_level,
                    native_reasoning_effort = EXCLUDED.native_reasoning_effort,
                    reasoning_effort_rejected_json = EXCLUDED.reasoning_effort_rejected_json,
                    supports_thinking_toggle = EXCLUDED.supports_thinking_toggle,
                    capabilities_json = EXCLUDED.capabilities_json,
                    source = EXCLUDED.source,
                    updated_at = EXCLUDED.updated_at",
                &[
                    &key,
                    &ptype,
                    &base,
                    &mdl,
                    &levels_json,
                    &default_level,
                    &(native as i64),
                    &rejected_json,
                    &(toggle as i64),
                    &caps_json,
                    &source,
                    &now,
                ],
            )
            .map_err(|e| anyhow!("pg reasoning_caps_store: {e}"))?;
            Ok(())
        })
    }

    /// Load the last-live caps snapshot for one (provider, endpoint, model).
    /// Returns `None` when no live snapshot was ever stored — callers fall
    /// back to their existing heuristic/empty behavior, never inventing levels.
    pub fn reasoning_caps_get(
        &self,
        provider_type: &str,
        base_url: &str,
        model: &str,
    ) -> Option<Value> {
        let key = reasoning_caps_key(provider_type, base_url, model);
        self.with_client(move |c| {
            let row = c
                .query_opt(
                    "SELECT reasoning_levels_json, default_reasoning_level,
                            native_reasoning_effort, reasoning_effort_rejected_json,
                            supports_thinking_toggle, capabilities_json, source
                     FROM model_reasoning_caps WHERE key = $1",
                    &[&key],
                )
                .map_err(|e| anyhow!("pg reasoning_caps_get: {e}"))?;
            Ok(row.map(|r| {
                let levels: Value = r
                    .try_get::<_, String>(0)
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_else(|| json!([]));
                let rejected: Value = r
                    .try_get::<_, String>(3)
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_else(|| json!([]));
                let caps_obj: Value = r
                    .try_get::<_, String>(5)
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_else(|| json!({}));
                json!({
                    "reasoning_levels": levels,
                    "default_reasoning_level": r.try_get::<_, String>(1).unwrap_or_default(),
                    "native_reasoning_effort": r.try_get::<_, i64>(2).unwrap_or(0) != 0,
                    "reasoning_effort_rejected": rejected,
                    "supports_thinking_toggle": r.try_get::<_, i64>(4).unwrap_or(0) != 0,
                    "capabilities": caps_obj,
                    "reasoning_caps_source": r.try_get::<_, String>(6).unwrap_or_default(),
                })
            }))
        })
        .unwrap_or(None)
    }

    /// Delete a stored snapshot (e.g. after a connection change that no longer
    /// matches the key). Best-effort: a missing row is not an error.
    pub fn reasoning_caps_delete(&self, provider_type: &str, base_url: &str, model: &str) -> bool {
        let key = reasoning_caps_key(provider_type, base_url, model);
        self.with_client(move |c| {
            c.execute("DELETE FROM model_reasoning_caps WHERE key = $1", &[&key])
                .map_err(|e| anyhow!("pg reasoning_caps_delete: {e}"))
        })
        .unwrap_or(0)
            > 0
    }
}
