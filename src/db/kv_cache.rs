//! Postgres index/metadata store for llama.cpp KV cache snapshots
//! (both per-conversation and golden system-prompt slots).

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use super::row_map::row_to_object;
use super::{now_ts, Database};

#[derive(Clone, Debug)]
pub struct KvSnapshotInput {
    pub key: String,
    pub kind: String,
    pub conversation_id: String,
    pub filename: String,
    pub model_alias: String,
    pub model_path: String,
    pub reasoning_level: String,
    pub prefix_hash: String,
    pub n_tokens: i64,
    pub n_bytes: i64,
    pub save_ms: f64,
    pub restore_ms: f64,
}

impl Database {
    /// Insert or update a llama.cpp KV cache snapshot metadata row.
    pub fn kv_snapshot_upsert(&self, input: &KvSnapshotInput) -> Result<Value> {
        let now = now_ts();
        let inp = input.clone();
        self.with_client(move |c| {
            let row = c
                .query_one(
                    "INSERT INTO llama_kv_snapshots (
                        key, kind, conversation_id, filename, model_alias, model_path,
                        reasoning_level, prefix_hash, n_tokens, n_bytes, save_ms,
                        restore_ms, last_used_at, created_at, updated_at
                    ) VALUES (
                        $1, $2, $3, $4, $5, $6,
                        $7, $8, $9, $10, $11,
                        $12, $13, $13, $13
                    )
                    ON CONFLICT (key) DO UPDATE SET
                        kind = EXCLUDED.kind,
                        conversation_id = EXCLUDED.conversation_id,
                        filename = EXCLUDED.filename,
                        model_alias = EXCLUDED.model_alias,
                        model_path = EXCLUDED.model_path,
                        reasoning_level = EXCLUDED.reasoning_level,
                        prefix_hash = EXCLUDED.prefix_hash,
                        n_tokens = EXCLUDED.n_tokens,
                        n_bytes = EXCLUDED.n_bytes,
                        save_ms = EXCLUDED.save_ms,
                        restore_ms = CASE WHEN EXCLUDED.restore_ms > 0 THEN EXCLUDED.restore_ms ELSE llama_kv_snapshots.restore_ms END,
                        last_used_at = EXCLUDED.last_used_at,
                        updated_at = EXCLUDED.updated_at
                    RETURNING *",
                    &[
                        &inp.key,
                        &inp.kind,
                        &inp.conversation_id,
                        &inp.filename,
                        &inp.model_alias,
                        &inp.model_path,
                        &inp.reasoning_level,
                        &inp.prefix_hash,
                        &inp.n_tokens,
                        &inp.n_bytes,
                        &inp.save_ms,
                        &inp.restore_ms,
                        &now,
                    ],
                )
                .map_err(|e| anyhow!("pg kv_snapshot_upsert: {e}"))?;
            Ok(row_to_object(&row))
        })
    }

    /// Fetch a KV snapshot row by primary key (e.g. `"conv:<cid>"` or `"golden:medium"`).
    pub fn kv_snapshot_get(&self, key: &str) -> Option<Value> {
        let key_s = key.to_string();
        self.with_client(move |c| {
            let row = c
                .query_opt("SELECT * FROM llama_kv_snapshots WHERE key = $1", &[&key_s])
                .map_err(|e| anyhow!("pg kv_snapshot_get: {e}"))?;
            Ok(row.map(|r| row_to_object(&r)))
        })
        .ok()
        .flatten()
    }

    /// Update `last_used_at` (and optionally `restore_ms`) after a slot restore.
    pub fn kv_snapshot_touch(&self, key: &str, restore_ms: Option<f64>) {
        let key_s = key.to_string();
        let now = now_ts();
        let _ = self.with_client(move |c| {
            if let Some(ms) = restore_ms.filter(|m| *m > 0.0) {
                c.execute(
                    "UPDATE llama_kv_snapshots SET last_used_at = $2, restore_ms = $3, updated_at = $2 WHERE key = $1",
                    &[&key_s, &now, &ms],
                )
                .map_err(|e| anyhow!("pg kv_snapshot_touch: {e}"))?;
            } else {
                c.execute(
                    "UPDATE llama_kv_snapshots SET last_used_at = $2, updated_at = $2 WHERE key = $1",
                    &[&key_s, &now],
                )
                .map_err(|e| anyhow!("pg kv_snapshot_touch: {e}"))?;
            }
            Ok(())
        });
    }

    /// Delete a KV snapshot row by primary key.
    pub fn kv_snapshot_delete(&self, key: &str) -> bool {
        let key_s = key.to_string();
        self.with_client(move |c| {
            c.execute("DELETE FROM llama_kv_snapshots WHERE key = $1", &[&key_s])
                .map_err(|e| anyhow!("pg kv_snapshot_delete: {e}"))
        })
        .unwrap_or(0)
            > 0
    }

    /// Delete conversation KV snapshots whose `last_used_at` is older than
    /// `cutoff_ts`. Returns the removed `(conversation_id, filename)` pairs so
    /// callers can also clean up local `.bin` files when co-located.
    /// Golden prefill rows (`kind = 'golden'`) are never purged here.
    pub fn kv_snapshot_purge_expired(&self, cutoff_ts: f64) -> Vec<(String, String)> {
        self.with_client(move |c| {
            let rows = c
                .query(
                    "DELETE FROM llama_kv_snapshots
                     WHERE kind = 'conversation' AND last_used_at < $1
                     RETURNING conversation_id, filename",
                    &[&cutoff_ts],
                )
                .map_err(|e| anyhow!("pg kv_snapshot_purge_expired: {e}"))?;
            let out = rows
                .into_iter()
                .filter_map(|r| {
                    Some((
                        r.try_get::<_, String>(0).ok()?,
                        r.try_get::<_, String>(1).ok()?,
                    ))
                })
                .collect();
            Ok(out)
        })
        .unwrap_or_default()
    }

    /// Aggregate summary of stored KV snapshots for `/api/llama-slots/status`.
    pub fn kv_snapshot_stats(&self) -> Value {
        self.with_client(|c| {
            let row = c
                .query_one(
                    "SELECT
                        count(*) FILTER (WHERE kind = 'conversation')::bigint AS conv_count,
                        coalesce(sum(n_bytes) FILTER (WHERE kind = 'conversation'), 0)::bigint AS conv_bytes,
                        count(*) FILTER (WHERE kind = 'golden')::bigint AS golden_count,
                        coalesce(sum(n_bytes) FILTER (WHERE kind = 'golden'), 0)::bigint AS golden_bytes,
                        coalesce(avg(save_ms) FILTER (WHERE kind = 'conversation' AND save_ms > 0), 0)::double precision AS avg_save_ms,
                        coalesce(avg(restore_ms) FILTER (WHERE kind = 'conversation' AND restore_ms > 0), 0)::double precision AS avg_restore_ms
                     FROM llama_kv_snapshots",
                    &[],
                )
                .map_err(|e| anyhow!("pg kv_snapshot_stats: {e}"))?;
            Ok(json!({
                "conv_count": row.try_get::<_, i64>(0).unwrap_or(0),
                "conv_bytes": row.try_get::<_, i64>(1).unwrap_or(0),
                "golden_count": row.try_get::<_, i64>(2).unwrap_or(0),
                "golden_bytes": row.try_get::<_, i64>(3).unwrap_or(0),
                "avg_save_ms": row.try_get::<_, f64>(4).unwrap_or(0.0),
                "avg_restore_ms": row.try_get::<_, f64>(5).unwrap_or(0.0),
            }))
        })
        .unwrap_or_else(|_| {
            json!({
                "conv_count": 0,
                "conv_bytes": 0,
                "golden_count": 0,
                "golden_bytes": 0,
                "avg_save_ms": 0.0,
                "avg_restore_ms": 0.0,
            })
        })
    }

    /// List golden prefill rows stored in `llama_kv_snapshots`.
    pub fn kv_snapshot_list_golden(&self) -> Vec<Value> {
        self.with_client(|c| {
            let rows = c
                .query(
                    "SELECT * FROM llama_kv_snapshots WHERE kind = 'golden' ORDER BY reasoning_level",
                    &[],
                )
                .map_err(|e| anyhow!("pg kv_snapshot_list_golden: {e}"))?;
            Ok(rows.into_iter().map(|r| row_to_object(&r)).collect())
        })
        .unwrap_or_default()
    }
}
