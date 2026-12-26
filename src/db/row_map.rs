//! Postgres row decoding and parameterized UPDATE builder (v5.15.0).

use anyhow::{anyhow, Result};
use postgres::types::{ToSql, Type};
use postgres::{GenericClient, Row};
use serde_json::{json, Value};

pub(super) fn sanitize_reasoning_level(val: Option<&str>) -> String {
    let raw = val.unwrap_or("medium").trim().to_lowercase();
    let norm = raw.as_str();
    if norm.is_empty()
        || norm.len() > 24
        || !norm
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return "medium".to_string();
    }
    norm.to_string()
}

pub(super) fn row_to_map(row: &Row) -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    for (i, col) in row.columns().iter().enumerate() {
        let ty = col.type_();
        let v = if *ty == Type::INT8 {
            row.try_get::<_, Option<i64>>(i)
                .ok()
                .flatten()
                .map(Value::from)
                .unwrap_or(Value::Null)
        } else if *ty == Type::INT4 {
            row.try_get::<_, Option<i32>>(i)
                .ok()
                .flatten()
                .map(|n| Value::from(n as i64))
                .unwrap_or(Value::Null)
        } else if *ty == Type::FLOAT8 {
            row.try_get::<_, Option<f64>>(i)
                .ok()
                .flatten()
                .map(Value::from)
                .unwrap_or(Value::Null)
        } else if *ty == Type::FLOAT4 {
            row.try_get::<_, Option<f32>>(i)
                .ok()
                .flatten()
                .map(|n| Value::from(n as f64))
                .unwrap_or(Value::Null)
        } else if *ty == Type::BOOL {
            row.try_get::<_, Option<bool>>(i)
                .ok()
                .flatten()
                .map(Value::from)
                .unwrap_or(Value::Null)
        } else if *ty == Type::BYTEA {
            match row.try_get::<_, Option<Vec<u8>>>(i) {
                Ok(Some(b)) => json!(base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    b
                )),
                _ => Value::Null,
            }
        } else {
            match row.try_get::<_, Option<String>>(i) {
                Ok(Some(s)) => json!(s),
                _ => Value::Null,
            }
        };
        map.insert(col.name().to_string(), v);
    }
    map
}

pub(super) fn row_to_object(row: &Row) -> Value {
    Value::Object(row_to_map(row))
}

pub(super) fn map_to_conv(mut map: serde_json::Map<String, Value>) -> Value {
    let as_bool = |m: &serde_json::Map<String, Value>, k: &str, def: bool| -> bool {
        m.get(k)
            .and_then(|v| v.as_i64().map(|n| n != 0).or_else(|| v.as_bool()))
            .unwrap_or(def)
    };
    map.insert(
        "lightweight".to_string(),
        json!(as_bool(&map, "lightweight", true)),
    );
    map.insert(
        "allow_all_tools".to_string(),
        json!(as_bool(&map, "allow_all_tools", false)),
    );
    map.insert(
        "allow_outside_reads".to_string(),
        json!(as_bool(&map, "allow_outside_reads", true)),
    );
    map.insert(
        "review_file_edits".to_string(),
        json!(as_bool(&map, "review_file_edits", true)),
    );
    map.insert("pinned".to_string(), json!(as_bool(&map, "pinned", false)));
    if !map.contains_key("backend") || map["backend"].is_null() {
        map.insert("backend".to_string(), json!("strata"));
    }
    if !map.contains_key("persona_id") || map["persona_id"].is_null() {
        map.insert("persona_id".to_string(), json!("default"));
    }
    let rl = sanitize_reasoning_level(map.get("reasoning_level").and_then(|v| v.as_str()));
    map.insert("reasoning_level".to_string(), json!(rl));
    let mcp_raw = map
        .remove("mcp_servers_json")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "[]".to_string());
    let mcp_val = serde_json::from_str::<Value>(&mcp_raw).unwrap_or_else(|_| json!([]));
    map.insert(
        "mcp_servers".to_string(),
        if mcp_val.is_array() {
            mcp_val
        } else {
            json!([])
        },
    );
    Value::Object(map)
}

pub(super) fn row_to_conv(row: &Row) -> Value {
    map_to_conv(row_to_map(row))
}

pub(super) fn map_to_msg(mut map: serde_json::Map<String, Value>) -> Value {
    normalize_bool_field(&mut map, "hidden", false);
    let tools_raw = map
        .remove("tools_json")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "[]".to_string());
    let usage_raw = map
        .remove("usage_json")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "{}".to_string());
    let seg_raw = map
        .remove("segments_json")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "[]".to_string());
    map.insert(
        "tools".to_string(),
        serde_json::from_str(&tools_raw).unwrap_or_else(|_| json!([])),
    );
    map.insert(
        "usage".to_string(),
        serde_json::from_str(&usage_raw).unwrap_or_else(|_| json!({})),
    );
    map.insert(
        "segments".to_string(),
        serde_json::from_str(&seg_raw).unwrap_or_else(|_| json!([])),
    );
    Value::Object(map)
}

pub(super) fn row_to_msg(row: &Row) -> Value {
    map_to_msg(row_to_map(row))
}

pub(super) fn map_to_passkey(mut map: serde_json::Map<String, Value>) -> Value {
    let raw = map
        .remove("transports_json")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "[]".to_string());
    map.insert(
        "transports".to_string(),
        serde_json::from_str(&raw).unwrap_or_else(|_| json!([])),
    );
    Value::Object(map)
}

pub(super) fn row_to_passkey(row: &Row) -> Value {
    map_to_passkey(row_to_map(row))
}

pub(super) fn map_to_wf_template(mut map: serde_json::Map<String, Value>) -> Value {
    let raw = map
        .remove("steps_json")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "[]".to_string());
    map.insert(
        "steps".to_string(),
        serde_json::from_str(&raw).unwrap_or_else(|_| json!([])),
    );
    Value::Object(map)
}

pub(super) fn row_to_wf_template(row: &Row) -> Value {
    map_to_wf_template(row_to_map(row))
}

fn normalize_bool_field(map: &mut serde_json::Map<String, Value>, key: &str, default: bool) {
    if let Some(v) = map.get(key) {
        let b = v
            .as_bool()
            .or_else(|| v.as_i64().map(|n| n != 0))
            .unwrap_or(default);
        map.insert(key.to_string(), json!(b));
    }
}

pub(super) fn map_to_schedule(mut map: serde_json::Map<String, Value>) -> Value {
    normalize_bool_field(&mut map, "enabled", true);
    let raw = map
        .get("steps_json")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| "[]".to_string());
    map.insert(
        "steps".to_string(),
        serde_json::from_str(&raw).unwrap_or_else(|_| json!([])),
    );
    Value::Object(map)
}

pub(super) fn row_to_schedule(row: &Row) -> Value {
    map_to_schedule(row_to_map(row))
}

pub(super) fn map_to_workflow_step(mut map: serde_json::Map<String, Value>) -> Value {
    normalize_bool_field(&mut map, "use_subagent", false);
    normalize_bool_field(&mut map, "read_only", false);
    let raw = map
        .get("depends_on_json")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| "[]".to_string());
    map.insert(
        "depends_on".to_string(),
        serde_json::from_str(&raw).unwrap_or_else(|_| json!([])),
    );
    Value::Object(map)
}

pub(super) fn row_to_workflow_step(row: &Row) -> Value {
    map_to_workflow_step(row_to_map(row))
}

pub(super) fn map_to_subagent_run(mut map: serde_json::Map<String, Value>) -> Value {
    normalize_bool_field(&mut map, "read_only", false);
    Value::Object(map)
}

pub(super) fn row_to_subagent_run(row: &Row) -> Value {
    map_to_subagent_run(row_to_map(row))
}

/// Typed parameter value for Postgres queries inside `PgUpdateBuilder`.
pub(super) enum PgVal {
    Text(String),
    I64(i64),
    F64(f64),
    NullF64,
}

impl PgVal {
    fn as_to_sql(&self) -> &(dyn ToSql + Sync) {
        match self {
            PgVal::Text(s) => s,
            PgVal::I64(i) => i,
            PgVal::F64(f) => f,
            PgVal::NullF64 => &Option::<f64>::None,
        }
    }
}

pub(super) struct PgUpdateBuilder {
    fields: Vec<String>,
    vals: Vec<PgVal>,
}

impl PgUpdateBuilder {
    pub(super) fn new() -> Self {
        Self {
            fields: Vec::new(),
            vals: Vec::new(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    pub(super) fn push_str(&mut self, col: &str, s: impl Into<String>) {
        let idx = self.vals.len() + 1;
        self.fields.push(format!("{col} = ${idx}"));
        self.vals.push(PgVal::Text(s.into()));
    }

    pub(super) fn push_i64(&mut self, col: &str, n: i64) {
        let idx = self.vals.len() + 1;
        self.fields.push(format!("{col} = ${idx}"));
        self.vals.push(PgVal::I64(n));
    }

    pub(super) fn push_real(&mut self, col: &str, f: f64) {
        let idx = self.vals.len() + 1;
        self.fields.push(format!("{col} = ${idx}"));
        self.vals.push(PgVal::F64(f));
    }

    pub(super) fn push_null_real(&mut self, col: &str) {
        let idx = self.vals.len() + 1;
        self.fields.push(format!("{col} = ${idx}"));
        self.vals.push(PgVal::NullF64);
    }

    pub(super) fn push_coalesce_real(&mut self, col: &str, f: f64) {
        let idx = self.vals.len() + 1;
        self.fields.push(format!("{col} = COALESCE({col}, ${idx})"));
        self.vals.push(PgVal::F64(f));
    }

    /// Execute `UPDATE <table> SET ... WHERE <where_template>` replacing
    /// `{p1}`, `{p2}`, ... in `where_template` with actual `$N` positions.
    pub(super) fn execute<C: GenericClient>(
        mut self,
        client: &mut C,
        table: &str,
        where_template: &str,
        where_vals: impl IntoIterator<Item = PgVal>,
    ) -> Result<u64> {
        let mut where_sql = where_template.to_string();
        for (i, wv) in where_vals.into_iter().enumerate() {
            let idx = self.vals.len() + 1;
            where_sql = where_sql.replace(&format!("{{p{}}}", i + 1), &format!("${idx}"));
            self.vals.push(wv);
        }
        let sql = format!(
            "UPDATE {table} SET {} WHERE {where_sql}",
            self.fields.join(", ")
        );
        let refs: Vec<&(dyn ToSql + Sync)> = self.vals.iter().map(PgVal::as_to_sql).collect();
        client
            .execute(&sql, &refs)
            .map_err(|e| anyhow!("pg update {table}: {e}"))
    }
}
