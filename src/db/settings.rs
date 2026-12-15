use anyhow::Result;
use rusqlite::params;
use serde_json::Value;

use super::Database;

impl Database {
    pub fn get_setting(&self, key: &str) -> Option<Value> {
        let conn = self.conn();
        let raw: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .ok()?;
        serde_json::from_str(&raw).ok().or(Some(Value::String(raw)))
    }

    pub fn set_setting(&self, key: &str, value: &Value) -> Result<()> {
        let serialized = serde_json::to_string(value)?;
        {
            let conn = self.conn();
            conn.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                params![key, serialized],
            )?;
        }
        if key == "llm_connection" {
            crate::config::invalidate_config_cache();
        }
        Ok(())
    }

    pub fn delete_setting(&self, key: &str) -> Result<()> {
        {
            let conn = self.conn();
            conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?;
        }
        if key == "llm_connection" {
            crate::config::invalidate_config_cache();
        }
        Ok(())
    }
}
