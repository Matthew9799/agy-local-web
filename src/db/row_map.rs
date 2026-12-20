use rusqlite::{types::ValueRef, Connection, Row};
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

pub(super) fn col_to_json(row: &Row<'_>, idx: usize) -> Value {
    match row.get_ref(idx) {
        Ok(ValueRef::Null) => Value::Null,
        Ok(ValueRef::Integer(i)) => json!(i),
        Ok(ValueRef::Real(f)) => json!(f),
        Ok(ValueRef::Text(b)) => json!(String::from_utf8_lossy(b).to_string()),
        Ok(ValueRef::Blob(b)) => json!(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            b
        )),
        Err(_) => Value::Null,
    }
}

pub(super) fn row_to_map(row: &Row<'_>) -> rusqlite::Result<serde_json::Map<String, Value>> {
    let mut map = serde_json::Map::new();
    let count = row.as_ref().column_count();
    for i in 0..count {
        if let Ok(name) = row.as_ref().column_name(i) {
            map.insert(name.to_string(), col_to_json(row, i));
        }
    }
    Ok(map)
}

pub(super) fn row_to_object(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(Value::Object(row_to_map(row)?))
}

/// Map-based row shaping shared by the SQLite (`Row`) and Postgres
/// (`pg_row_to_map`) read paths. `row_to_*` wrappers below delegate
/// here so both engines produce identical JSON.
#[allow(clippy::needless_pass_by_value)]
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

pub(super) fn row_to_conv(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(map_to_conv(row_to_map(row)?))
}

pub(super) fn map_to_msg(mut map: serde_json::Map<String, Value>) -> Value {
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

pub(super) fn row_to_msg(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(map_to_msg(row_to_map(row)?))
}

pub(super) fn row_to_passkey(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(map_to_passkey(row_to_map(row)?))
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

pub(super) fn row_to_wf_template(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(map_to_wf_template(row_to_map(row)?))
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

fn normalize_bool_field(map: &mut serde_json::Map<String, Value>, key: &str, default: bool) {
    if let Some(v) = map.get(key) {
        let b = v
            .as_bool()
            .or_else(|| v.as_i64().map(|n| n != 0))
            .unwrap_or(default);
        map.insert(key.to_string(), json!(b));
    }
}

pub(super) fn row_to_schedule(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(map_to_schedule(row_to_map(row)?))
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

pub(super) fn row_to_workflow_step(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(map_to_workflow_step(row_to_map(row)?))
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

pub(super) fn row_to_subagent_run(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(map_to_subagent_run(row_to_map(row)?))
}

pub(super) fn map_to_subagent_run(mut map: serde_json::Map<String, Value>) -> Value {
    normalize_bool_field(&mut map, "read_only", false);
    Value::Object(map)
}

pub(super) struct SqlUpdateBuilder {
    fields: Vec<String>,
    vals: Vec<rusqlite::types::Value>,
}

impl SqlUpdateBuilder {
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
        self.fields.push(format!("{col} = ?"));
        self.vals.push(rusqlite::types::Value::Text(s.into()));
    }

    pub(super) fn push_i64(&mut self, col: &str, n: i64) {
        self.fields.push(format!("{col} = ?"));
        self.vals.push(rusqlite::types::Value::Integer(n));
    }

    pub(super) fn push_real(&mut self, col: &str, f: f64) {
        self.fields.push(format!("{col} = ?"));
        self.vals.push(rusqlite::types::Value::Real(f));
    }

    pub(super) fn push_raw(&mut self, expr: &str, val: rusqlite::types::Value) {
        self.fields.push(expr.to_string());
        self.vals.push(val);
    }

    pub(super) fn execute(
        mut self,
        conn: &Connection,
        table: &str,
        where_clause: &str,
        where_vals: impl IntoIterator<Item = rusqlite::types::Value>,
    ) -> rusqlite::Result<usize> {
        self.vals.extend(where_vals);
        let sql = format!(
            "UPDATE {table} SET {} WHERE {where_clause}",
            self.fields.join(", ")
        );
        conn.execute(&sql, rusqlite::params_from_iter(self.vals))
    }
}
