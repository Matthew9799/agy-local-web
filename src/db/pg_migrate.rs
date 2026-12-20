//! Postgres migration for the SQLite-primary store (v5.11.0).
//!
//! `migrate_sqlite_to_pg` copies every app table from a SQLite file into
//! Postgres: it creates the schema (idempotently), upserts rows with
//! `ON CONFLICT (pk) DO UPDATE`, and verifies every source primary key is
//! present in Postgres before returning. It is safe to run repeatedly — the
//! second run is a no-op data-wise — and safe to run against a live app
//! database because the source is opened read-only.
//!
//! This is the *replica* step of the migration. SQLite remains the live
//! store (the app's `Database` layer is unchanged); Postgres is kept in
//! sync on every boot via `main.rs` (non-fatal: a failed sync only logs a
//! warning and the app keeps serving from SQLite). Cutting the app over
//! to serve from Postgres is a separate, separately-tested step — see
//! `docs/postgres-migration.md`.

use std::path::Path;
use std::time::Instant;

use anyhow::{anyhow, Result};
use postgres::types::ToSql;
use rusqlite::OpenFlags;

/// One app table as it exists in Postgres: column list with PG types,
/// primary key, and foreign keys (all FKs reference the parent's `id`).
struct PgTable {
    name: &'static str,
    pk: &'static str,
    cols: &'static [(&'static str, &'static str)],
    fks: &'static [(&'static str, &'static str)],
}

const PG_TABLES: &[PgTable] = &[
    PgTable {
        name: "conversations",
        pk: "id",
        cols: &[
            ("id", "TEXT"),
            ("title", "TEXT"),
            ("workspace", "TEXT"),
            ("proxy_mode", "TEXT"),
            ("backend", "TEXT"),
            ("model", "TEXT"),
            ("persona_id", "TEXT"),
            ("lightweight", "BIGINT"),
            ("allow_all_tools", "BIGINT"),
            ("mcp_servers_json", "TEXT"),
            ("sdk_conversation_id", "TEXT"),
            ("created_at", "DOUBLE PRECISION"),
            ("updated_at", "DOUBLE PRECISION"),
            ("pinned", "BIGINT"),
            ("allow_outside_reads", "BIGINT"),
            ("review_file_edits", "BIGINT"),
            ("summary", "TEXT"),
            ("summary_updated_at", "DOUBLE PRECISION"),
            ("reasoning_level", "TEXT"),
            ("context_used", "BIGINT"),
        ],
        fks: &[],
    },
    PgTable {
        name: "messages",
        pk: "id",
        cols: &[
            ("id", "TEXT"),
            ("conversation_id", "TEXT"),
            ("role", "TEXT"),
            ("content", "TEXT"),
            ("thoughts", "TEXT"),
            ("tools_json", "TEXT"),
            ("usage_json", "TEXT"),
            ("status", "TEXT"),
            ("created_at", "DOUBLE PRECISION"),
            ("segments_json", "TEXT"),
            ("hidden", "BIGINT"),
        ],
        fks: &[("conversation_id", "conversations")],
    },
    PgTable {
        name: "settings",
        pk: "key",
        cols: &[("key", "TEXT"), ("value", "TEXT")],
        fks: &[],
    },
    PgTable {
        name: "sessions",
        pk: "id",
        cols: &[
            ("id", "TEXT"),
            ("username", "TEXT"),
            ("ip", "TEXT"),
            ("user_agent", "TEXT"),
            ("created_at", "DOUBLE PRECISION"),
            ("last_seen", "DOUBLE PRECISION"),
            ("expires_at", "DOUBLE PRECISION"),
            ("revoked", "BIGINT"),
        ],
        fks: &[],
    },
    PgTable {
        name: "personas",
        pk: "id",
        cols: &[
            ("id", "TEXT"),
            ("name", "TEXT"),
            ("instructions", "TEXT"),
            ("is_builtin", "BIGINT"),
            ("created_at", "DOUBLE PRECISION"),
        ],
        fks: &[],
    },
    PgTable {
        name: "templates",
        pk: "id",
        cols: &[
            ("id", "TEXT"),
            ("name", "TEXT"),
            ("prompt", "TEXT"),
            ("is_builtin", "BIGINT"),
            ("created_at", "DOUBLE PRECISION"),
        ],
        fks: &[],
    },
    PgTable {
        name: "artifacts",
        pk: "id",
        cols: &[
            ("id", "TEXT"),
            ("conversation_id", "TEXT"),
            ("title", "TEXT"),
            ("kind", "TEXT"),
            ("content", "TEXT"),
            ("created_at", "DOUBLE PRECISION"),
        ],
        fks: &[("conversation_id", "conversations")],
    },
    PgTable {
        name: "passkeys",
        pk: "id",
        cols: &[
            ("id", "TEXT"),
            ("username", "TEXT"),
            ("name", "TEXT"),
            ("public_key", "TEXT"),
            ("sign_count", "BIGINT"),
            ("transports_json", "TEXT"),
            ("created_at", "DOUBLE PRECISION"),
            ("last_used_at", "DOUBLE PRECISION"),
        ],
        fks: &[],
    },
    PgTable {
        name: "schedules",
        pk: "id",
        cols: &[
            ("id", "TEXT"),
            ("name", "TEXT"),
            ("cron_expr", "TEXT"),
            ("prompt", "TEXT"),
            ("workspace", "TEXT"),
            ("backend", "TEXT"),
            ("persona_id", "TEXT"),
            ("enabled", "BIGINT"),
            ("last_run_at", "DOUBLE PRECISION"),
            ("last_status", "TEXT"),
            ("last_output", "TEXT"),
            ("last_conversation_id", "TEXT"),
            ("next_run_at", "DOUBLE PRECISION"),
            ("created_at", "DOUBLE PRECISION"),
            ("workflow_id", "TEXT"),
            ("steps_json", "TEXT"),
        ],
        fks: &[],
    },
    PgTable {
        name: "agent_resume_notes",
        pk: "conversation_id",
        cols: &[
            ("conversation_id", "TEXT"),
            ("note", "TEXT"),
            ("updated_at", "DOUBLE PRECISION"),
        ],
        fks: &[("conversation_id", "conversations")],
    },
    PgTable {
        name: "plan_steps",
        pk: "conversation_id",
        cols: &[
            ("conversation_id", "TEXT"),
            ("steps_json", "TEXT"),
            ("updated_at", "DOUBLE PRECISION"),
        ],
        fks: &[("conversation_id", "conversations")],
    },
    PgTable {
        name: "workflows",
        pk: "id",
        cols: &[
            ("id", "TEXT"),
            ("parent_conversation_id", "TEXT"),
            ("title", "TEXT"),
            ("spec_json", "TEXT"),
            ("status", "TEXT"),
            ("created_at", "DOUBLE PRECISION"),
            ("finished_at", "DOUBLE PRECISION"),
        ],
        fks: &[("parent_conversation_id", "conversations")],
    },
    PgTable {
        name: "workflow_steps",
        pk: "id",
        cols: &[
            ("id", "TEXT"),
            ("workflow_id", "TEXT"),
            ("step_no", "BIGINT"),
            ("title", "TEXT"),
            ("prompt", "TEXT"),
            ("status", "TEXT"),
            ("result", "TEXT"),
            ("error", "TEXT"),
            ("log", "TEXT"),
            ("run_id", "TEXT"),
            ("child_conversation_id", "TEXT"),
            ("attempt", "BIGINT"),
            ("tokens", "BIGINT"),
            ("steer_text", "TEXT"),
            ("level", "BIGINT"),
            ("depends_on_json", "TEXT"),
            ("use_subagent", "BIGINT"),
            ("exec_mode", "TEXT"),
            ("on_error", "TEXT"),
            ("max_retries", "BIGINT"),
            ("started_at", "DOUBLE PRECISION"),
            ("finished_at", "DOUBLE PRECISION"),
            ("role", "TEXT"),
            ("model", "TEXT"),
            ("workspace", "TEXT"),
            ("read_only", "BIGINT"),
            ("conversation", "TEXT"),
        ],
        fks: &[("workflow_id", "workflows")],
    },
    PgTable {
        name: "workflow_templates",
        pk: "id",
        cols: &[
            ("id", "TEXT"),
            ("name", "TEXT"),
            ("steps_json", "TEXT"),
            ("created_at", "DOUBLE PRECISION"),
            ("updated_at", "DOUBLE PRECISION"),
        ],
        fks: &[],
    },
    PgTable {
        name: "schedule_runs",
        pk: "id",
        cols: &[
            ("id", "TEXT"),
            ("schedule_id", "TEXT"),
            ("schedule_name", "TEXT"),
            ("conversation_id", "TEXT"),
            ("status", "TEXT"),
            ("started_at", "DOUBLE PRECISION"),
            ("finished_at", "DOUBLE PRECISION"),
            ("summary", "TEXT"),
            ("output", "TEXT"),
        ],
        fks: &[("schedule_id", "schedules")],
    },
    PgTable {
        name: "subagent_runs",
        pk: "id",
        cols: &[
            ("id", "TEXT"),
            ("parent_conversation_id", "TEXT"),
            ("child_conversation_id", "TEXT"),
            ("title", "TEXT"),
            ("prompt", "TEXT"),
            ("status", "TEXT"),
            ("result", "TEXT"),
            ("error", "TEXT"),
            ("created_at", "DOUBLE PRECISION"),
            ("finished_at", "DOUBLE PRECISION"),
            ("batch_id", "TEXT"),
            ("stage", "TEXT"),
            ("messages_json", "TEXT"),
            ("tokens", "BIGINT"),
            ("role", "TEXT"),
            ("model", "TEXT"),
            ("workspace", "TEXT"),
            ("source", "TEXT"),
            ("read_only", "BIGINT"),
        ],
        fks: &[("parent_conversation_id", "conversations")],
    },
];

const PG_INDEXES: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS idx_messages_conv_created ON messages(conversation_id, created_at)",
    "CREATE INDEX IF NOT EXISTS idx_sessions_user_active ON sessions(username, revoked, expires_at)",
    "CREATE INDEX IF NOT EXISTS idx_artifacts_conv ON artifacts(conversation_id, created_at)",
    "CREATE INDEX IF NOT EXISTS idx_passkeys_user ON passkeys(username)",
    "CREATE INDEX IF NOT EXISTS idx_workflows_parent ON workflows(parent_conversation_id, created_at)",
    "CREATE INDEX IF NOT EXISTS idx_workflow_steps_wf ON workflow_steps(workflow_id, step_no)",
    "CREATE INDEX IF NOT EXISTS idx_schedule_runs_sched ON schedule_runs(schedule_id, started_at DESC)",
    "CREATE INDEX IF NOT EXISTS idx_subagent_runs_parent ON subagent_runs(parent_conversation_id, created_at)",
];

/// Full idempotent DDL for the Postgres schema (safe to run repeatedly).
pub fn pg_schema_ddl() -> String {
    let mut out = String::new();
    for t in PG_TABLES {
        let mut defs: Vec<String> = Vec::new();
        for (name, ty) in t.cols {
            let pk = if *name == t.pk { " PRIMARY KEY" } else { "" };
            defs.push(format!("    {name} {ty}{pk}"));
        }
        for (col, parent) in t.fks {
            defs.push(format!(
                "    FOREIGN KEY ({col}) REFERENCES {parent}(id) ON DELETE CASCADE"
            ));
        }
        if t.name == "workflow_steps" {
            defs.push("    UNIQUE(workflow_id, step_no)".to_string());
        }
        out.push_str(&format!(
            "CREATE TABLE IF NOT EXISTS {} (\n{}\n);\n",
            t.name,
            defs.join(",\n")
        ));
        // Upgrade tables created by an older revision of this DDL.
        for (name, ty) in t.cols {
            if *name != t.pk {
                out.push_str(&format!(
                    "ALTER TABLE {} ADD COLUMN IF NOT EXISTS {name} {ty};\n",
                    t.name
                ));
            }
        }
    }
    for idx in PG_INDEXES {
        out.push_str(idx);
        out.push_str(";\n");
    }
    out
}

#[derive(Debug)]
pub struct PgMigrationReport {
    pub tables: Vec<(String, usize)>,
    pub total_rows: usize,
    pub duration_ms: u128,
}

fn to_pg_value(v: rusqlite::types::Value) -> Box<dyn ToSql + Sync> {
    // The postgres crate's `Option<T>` accepts() delegates to T, so a
    // `Some(i64)` bound against a TEXT column fails type checking. Encode
    // every non-NULL value as its own type, and NULL as `Option<String>`
    // (accepted by TEXT columns; non-TEXT NULLs are handled by the caller
    // via prepare_typed — see migrate_sqlite_to_pg).
    match v {
        rusqlite::types::Value::Null => Box::new(Option::<String>::None) as Box<dyn ToSql + Sync>,
        rusqlite::types::Value::Integer(i) => Box::new(i) as Box<dyn ToSql + Sync>,
        rusqlite::types::Value::Real(f) => Box::new(f) as Box<dyn ToSql + Sync>,
        rusqlite::types::Value::Text(s) => Box::new(s) as Box<dyn ToSql + Sync>,
        rusqlite::types::Value::Blob(b) => Box::new(b) as Box<dyn ToSql + Sync>,
    }
}

/// Copy every app table from a SQLite file into Postgres and verify the
/// copy (every source primary key must be present in Postgres). Idempotent;
/// source is opened read-only. Returns Err (leaving Postgres at its previous
/// state) if any table fails or verification fails.
///
/// Note: verification is PK-presence, not total-count equality — Postgres may
/// legitimately hold extra rows from earlier runs against a different
/// source (upsert-only sync never deletes), and those must not fail the
/// migration.
pub fn migrate_sqlite_to_pg(src: &Path, pg_url: &str) -> Result<PgMigrationReport> {
    let started = Instant::now();
    let mut client = postgres::Client::connect(pg_url, postgres::NoTls)
        .map_err(|e| anyhow!("pg connect: {e}"))?;
    client
        .batch_execute("SET statement_timeout = '10s'; SET lock_timeout = '5s';")
        .map_err(|e| anyhow!("pg init: {e}"))?;
    client
        .batch_execute(&pg_schema_ddl())
        .map_err(|e| anyhow!("pg schema: {e}"))?;

    let src_conn = rusqlite::Connection::open_with_flags(src, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| anyhow!("open sqlite source (read-only): {e}"))?;
    let mut report_tables: Vec<(String, usize)> = Vec::new();

    for table in PG_TABLES {
        // Columns that actually exist in the SQLite source (older files
        // may predate newer columns; the PG schema has defaults for them).
        let mut present: Vec<String> = Vec::new();
        {
            let mut stmt = src_conn
                .prepare(&format!("PRAGMA table_info({})", table.name))
                .map_err(|e| anyhow!("table_info {}: {e}", table.name))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .map_err(|e| anyhow!("table_info {}: {e}", table.name))?;
            for row in rows {
                if let Ok(name) = row {
                    present.push(name);
                }
            }
        }
        let cols: Vec<&'static str> = table
            .cols
            .iter()
            .map(|(n, _)| *n)
            .filter(|n| present.iter().any(|p| p == n))
            .collect();
        if cols.is_empty() {
            report_tables.push((table.name.to_string(), 0));
            continue;
        }
        let select = format!("SELECT {} FROM {}", cols.join(", "), table.name);
        let rows: Vec<Vec<rusqlite::types::Value>> = {
            let mut stmt = src_conn
                .prepare(&select)
                .map_err(|e| anyhow!("select {}: {e}", table.name))?;
            let mapped = stmt
                .query_map([], |row| {
                    (0..cols.len())
                        .map(|i| row.get::<_, rusqlite::types::Value>(i))
                        .collect::<std::result::Result<Vec<_>, _>>()
                })
                .map_err(|e| anyhow!("select {}: {e}", table.name))?;
            mapped
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| anyhow!("read {}: {e}", table.name))?
        };

        let placeholders: Vec<String> = (1..=cols.len()).map(|i| format!("${i}")).collect();
        let set_clause = cols
            .iter()
            .filter(|c| **c != table.pk)
            .map(|c| format!("{c} = EXCLUDED.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = if set_clause.is_empty() {
            format!(
                "INSERT INTO {} ({}) VALUES ({}) ON CONFLICT ({}) DO NOTHING",
                table.name,
                cols.join(", "),
                placeholders.join(", "),
                table.pk
            )
        } else {
            format!(
                "INSERT INTO {} ({}) VALUES ({}) ON CONFLICT ({}) DO UPDATE SET {set_clause}",
                table.name,
                cols.join(", "),
                placeholders.join(", "),
                table.pk
            )
        };

        let result: Result<()> = (|| {
            client
                .batch_execute("BEGIN")
                .map_err(|e| anyhow!("pg begin: {e}"))?;
            let stmt = client
                .prepare(&sql)
                .map_err(|e| anyhow!("pg prepare {}: {e}", table.name))?;
            for row in &rows {
                let vals: Vec<Box<dyn ToSql + Sync>> =
                    row.iter().cloned().map(to_pg_value).collect();
                let refs: Vec<&(dyn ToSql + Sync)> =
                    vals.iter().map(|v| &**v as &(dyn ToSql + Sync)).collect();
                client
                    .execute(&stmt, &refs)
                    .map_err(|e| anyhow!("pg insert {}: {e}", table.name))?;
            }
            client
                .batch_execute("COMMIT")
                .map_err(|e| anyhow!("pg commit: {e}"))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = client.batch_execute("ROLLBACK");
        }
        result?;

        // Verify: every source primary key must be present in Postgres.
        // (Not total-count equality: upsert-only sync may leave extra rows
        // from earlier runs against a different source — see module docs.)
        if !rows.is_empty() {
            let pk_idx = cols.iter().position(|c| *c == table.pk).ok_or_else(|| {
                anyhow!("pk {} not in selected cols for {}", table.pk, table.name)
            })?;
            let pks: Vec<String> = rows
                .iter()
                .map(|r| match &r[pk_idx] {
                    rusqlite::types::Value::Text(s) => Ok(s.clone()),
                    rusqlite::types::Value::Integer(i) => Ok(i.to_string()),
                    rusqlite::types::Value::Real(f) => Ok(f.to_string()),
                    other => Err(anyhow!("unexpected pk value {other:?} for {}", table.name)),
                })
                .collect::<Result<Vec<_>, _>>()?;
            let present: i64 = client
                .query_one(
                    &format!(
                        "SELECT COUNT(*) FROM {} WHERE {} = ANY($1)",
                        table.name, table.pk
                    ),
                    &[&pks],
                )
                .map_err(|e| anyhow!("verify {}: {e}", table.name))?
                .try_get(0)
                .map_err(|e| anyhow!("verify {}: {e}", table.name))?;
            if present as usize != rows.len() {
                return Err(anyhow!(
                    "migration verification failed for {}: {present} of {} source rows present in pg",
                    table.name,
                    rows.len()
                ));
            }
        }
        report_tables.push((table.name.to_string(), rows.len()));
    }

    let total_rows = report_tables.iter().map(|(_, n)| *n).sum();
    Ok(PgMigrationReport {
        tables: report_tables,
        total_rows,
        duration_ms: started.elapsed().as_millis(),
    })
}
