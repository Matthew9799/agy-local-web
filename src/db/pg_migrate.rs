//! Postgres schema management and SQLite -> Postgres replica sync (v5.14.0).
//!
//! `migrate_sqlite_to_pg` copies every app table from a SQLite file into
//! Postgres: it ensures the schema idempotently (skipping already-existing
//! columns so Postgres does not emit NOTICE spam on every sync), upserts
//! rows in multi-row batches with typed NULL handling and
//! `ON CONFLICT (pk) DO UPDATE`, and verifies every source primary key is
//! present in Postgres before returning.
//!
//! Safe to run repeatedly and safe to run against a live app database
//! (SQLite source is opened read-only with `busy_timeout = 5000`).

use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

use anyhow::{anyhow, Result};
use postgres::types::ToSql;
use rusqlite::OpenFlags;

use crate::util::now_ts;

const SCHEMA_VERSION: i32 = 2;
const SCHEMA_VERSION_NAME: &str = "v5.14.0_users_seq_indexes_not_null";
const UPSERT_BATCH_SIZE: usize = 100;

/// Column descriptor: name, PG base type, optional NOT NULL / DEFAULT / CHECK tail.
struct PgCol {
    name: &'static str,
    ty: &'static str,
    constraint: &'static str,
}

const fn c(name: &'static str, ty: &'static str, constraint: &'static str) -> PgCol {
    PgCol {
        name,
        ty,
        constraint,
    }
}

/// One app table as it exists in Postgres: column list, primary key,
/// foreign keys (all FKs reference parent's `id`), and optional extra table constraints.
struct PgTable {
    name: &'static str,
    pk: &'static str,
    cols: &'static [PgCol],
    fks: &'static [(&'static str, &'static str)],
    extra_constraints: &'static [&'static str],
    /// When true, copy SQLite `rowid` into Postgres `seq` identity column.
    copy_rowid_to_seq: bool,
}

const PG_TABLES: &[PgTable] = &[
    PgTable {
        name: "users",
        pk: "username",
        cols: &[
            c("username", "TEXT", ""),
            c("display_name", "TEXT", "NOT NULL DEFAULT ''"),
            c("password_hash", "TEXT", "NOT NULL DEFAULT ''"),
            c(
                "role",
                "TEXT",
                "NOT NULL DEFAULT 'user' CHECK (role IN ('root', 'user'))",
            ),
            c("totp_enabled", "BIGINT", "NOT NULL DEFAULT 0"),
            c("totp_secret", "TEXT", "NOT NULL DEFAULT ''"),
            c("totp_pending_secret", "TEXT", "NOT NULL DEFAULT ''"),
            c("disabled", "BIGINT", "NOT NULL DEFAULT 0"),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("updated_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("last_login_at", "DOUBLE PRECISION", ""),
        ],
        fks: &[],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "conversations",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("title", "TEXT", "NOT NULL DEFAULT ''"),
            c("workspace", "TEXT", "NOT NULL DEFAULT ''"),
            c("proxy_mode", "TEXT", "NOT NULL DEFAULT 'lms2-proxy'"),
            c("backend", "TEXT", "NOT NULL DEFAULT 'strata'"),
            c("model", "TEXT", "NOT NULL DEFAULT 'auto'"),
            c("persona_id", "TEXT", "NOT NULL DEFAULT 'default'"),
            c("lightweight", "BIGINT", "NOT NULL DEFAULT 1"),
            c("allow_all_tools", "BIGINT", "NOT NULL DEFAULT 0"),
            c("mcp_servers_json", "TEXT", "NOT NULL DEFAULT '[]'"),
            c("sdk_conversation_id", "TEXT", ""),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("updated_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("pinned", "BIGINT", "NOT NULL DEFAULT 0"),
            c("allow_outside_reads", "BIGINT", "NOT NULL DEFAULT 1"),
            c("review_file_edits", "BIGINT", "NOT NULL DEFAULT 1"),
            c("summary", "TEXT", "NOT NULL DEFAULT ''"),
            c(
                "summary_updated_at",
                "DOUBLE PRECISION",
                "NOT NULL DEFAULT 0",
            ),
            c("reasoning_level", "TEXT", "NOT NULL DEFAULT 'medium'"),
            c("context_used", "BIGINT", "NOT NULL DEFAULT 0"),
            c("owner_username", "TEXT", "NOT NULL DEFAULT ''"),
        ],
        fks: &[],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "messages",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("conversation_id", "TEXT", "NOT NULL DEFAULT ''"),
            c("role", "TEXT", "NOT NULL DEFAULT ''"),
            c("content", "TEXT", "NOT NULL DEFAULT ''"),
            c("thoughts", "TEXT", "NOT NULL DEFAULT ''"),
            c("tools_json", "TEXT", "NOT NULL DEFAULT '[]'"),
            c("usage_json", "TEXT", "NOT NULL DEFAULT '{}'"),
            c("status", "TEXT", "NOT NULL DEFAULT 'done'"),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("segments_json", "TEXT", "NOT NULL DEFAULT '[]'"),
            c("hidden", "BIGINT", "NOT NULL DEFAULT 0"),
            c("seq", "BIGINT", "GENERATED BY DEFAULT AS IDENTITY"),
        ],
        fks: &[("conversation_id", "conversations")],
        extra_constraints: &[],
        copy_rowid_to_seq: true,
    },
    PgTable {
        name: "settings",
        pk: "key",
        cols: &[
            c("key", "TEXT", ""),
            c("value", "TEXT", "NOT NULL DEFAULT ''"),
        ],
        fks: &[],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "sessions",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("username", "TEXT", "NOT NULL DEFAULT ''"),
            c("ip", "TEXT", "NOT NULL DEFAULT ''"),
            c("user_agent", "TEXT", "NOT NULL DEFAULT ''"),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("last_seen", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("expires_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("revoked", "BIGINT", "NOT NULL DEFAULT 0"),
        ],
        fks: &[],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "personas",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("name", "TEXT", "NOT NULL DEFAULT ''"),
            c("instructions", "TEXT", "NOT NULL DEFAULT ''"),
            c("is_builtin", "BIGINT", "NOT NULL DEFAULT 0"),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
        ],
        fks: &[],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "templates",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("name", "TEXT", "NOT NULL DEFAULT ''"),
            c("prompt", "TEXT", "NOT NULL DEFAULT ''"),
            c("is_builtin", "BIGINT", "NOT NULL DEFAULT 0"),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
        ],
        fks: &[],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "artifacts",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("conversation_id", "TEXT", "NOT NULL DEFAULT ''"),
            c("title", "TEXT", "NOT NULL DEFAULT ''"),
            c("kind", "TEXT", "NOT NULL DEFAULT 'markdown'"),
            c("content", "TEXT", "NOT NULL DEFAULT ''"),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
        ],
        fks: &[("conversation_id", "conversations")],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "passkeys",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("username", "TEXT", "NOT NULL DEFAULT ''"),
            c("name", "TEXT", "NOT NULL DEFAULT ''"),
            c("public_key", "TEXT", "NOT NULL DEFAULT ''"),
            c("sign_count", "BIGINT", "NOT NULL DEFAULT 0"),
            c("transports_json", "TEXT", "NOT NULL DEFAULT '[]'"),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("last_used_at", "DOUBLE PRECISION", ""),
        ],
        fks: &[],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "schedules",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("name", "TEXT", "NOT NULL DEFAULT ''"),
            c("cron_expr", "TEXT", "NOT NULL DEFAULT ''"),
            c("prompt", "TEXT", "NOT NULL DEFAULT ''"),
            c("workspace", "TEXT", "NOT NULL DEFAULT ''"),
            c("backend", "TEXT", "NOT NULL DEFAULT 'strata'"),
            c("persona_id", "TEXT", "NOT NULL DEFAULT 'homelab-ops'"),
            c("enabled", "BIGINT", "NOT NULL DEFAULT 1"),
            c("last_run_at", "DOUBLE PRECISION", ""),
            c("last_status", "TEXT", "NOT NULL DEFAULT ''"),
            c("last_output", "TEXT", "NOT NULL DEFAULT ''"),
            c("last_conversation_id", "TEXT", ""),
            c("next_run_at", "DOUBLE PRECISION", ""),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("workflow_id", "TEXT", "NOT NULL DEFAULT ''"),
            c("steps_json", "TEXT", "NOT NULL DEFAULT '[]'"),
        ],
        fks: &[],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "agent_resume_notes",
        pk: "conversation_id",
        cols: &[
            c("conversation_id", "TEXT", ""),
            c("note", "TEXT", "NOT NULL DEFAULT ''"),
            c("updated_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
        ],
        fks: &[("conversation_id", "conversations")],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "plan_steps",
        pk: "conversation_id",
        cols: &[
            c("conversation_id", "TEXT", ""),
            c("steps_json", "TEXT", "NOT NULL DEFAULT '[]'"),
            c("updated_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
        ],
        fks: &[("conversation_id", "conversations")],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "workflows",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("parent_conversation_id", "TEXT", "NOT NULL DEFAULT ''"),
            c("title", "TEXT", "NOT NULL DEFAULT ''"),
            c("spec_json", "TEXT", "NOT NULL DEFAULT '[]'"),
            c("status", "TEXT", "NOT NULL DEFAULT 'running'"),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("finished_at", "DOUBLE PRECISION", ""),
        ],
        fks: &[("parent_conversation_id", "conversations")],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "workflow_steps",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("workflow_id", "TEXT", "NOT NULL DEFAULT ''"),
            c("step_no", "BIGINT", "NOT NULL DEFAULT 0"),
            c("title", "TEXT", "NOT NULL DEFAULT ''"),
            c("prompt", "TEXT", "NOT NULL DEFAULT ''"),
            c("status", "TEXT", "NOT NULL DEFAULT 'pending'"),
            c("result", "TEXT", "NOT NULL DEFAULT ''"),
            c("error", "TEXT", "NOT NULL DEFAULT ''"),
            c("log", "TEXT", "NOT NULL DEFAULT ''"),
            c("run_id", "TEXT", "NOT NULL DEFAULT ''"),
            c("child_conversation_id", "TEXT", "NOT NULL DEFAULT ''"),
            c("attempt", "BIGINT", "NOT NULL DEFAULT 0"),
            c("tokens", "BIGINT", "NOT NULL DEFAULT 0"),
            c("steer_text", "TEXT", "NOT NULL DEFAULT ''"),
            c("level", "BIGINT", "NOT NULL DEFAULT 0"),
            c("depends_on_json", "TEXT", "NOT NULL DEFAULT '[]'"),
            c("use_subagent", "BIGINT", "NOT NULL DEFAULT 0"),
            c("exec_mode", "TEXT", "NOT NULL DEFAULT 'auto'"),
            c("on_error", "TEXT", "NOT NULL DEFAULT 'stop'"),
            c("max_retries", "BIGINT", "NOT NULL DEFAULT 0"),
            c("started_at", "DOUBLE PRECISION", ""),
            c("finished_at", "DOUBLE PRECISION", ""),
            c("role", "TEXT", "NOT NULL DEFAULT ''"),
            c("model", "TEXT", "NOT NULL DEFAULT ''"),
            c("workspace", "TEXT", "NOT NULL DEFAULT ''"),
            c("read_only", "BIGINT", "NOT NULL DEFAULT 0"),
            c("conversation", "TEXT", "NOT NULL DEFAULT 'self'"),
        ],
        fks: &[("workflow_id", "workflows")],
        extra_constraints: &["UNIQUE(workflow_id, step_no)"],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "workflow_templates",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("name", "TEXT", "NOT NULL DEFAULT ''"),
            c("steps_json", "TEXT", "NOT NULL DEFAULT '[]'"),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("updated_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
        ],
        fks: &[],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "schedule_runs",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("schedule_id", "TEXT", "NOT NULL DEFAULT ''"),
            c("schedule_name", "TEXT", "NOT NULL DEFAULT ''"),
            c("conversation_id", "TEXT", "NOT NULL DEFAULT ''"),
            c("status", "TEXT", "NOT NULL DEFAULT 'running'"),
            c("started_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("finished_at", "DOUBLE PRECISION", ""),
            c("summary", "TEXT", "NOT NULL DEFAULT ''"),
            c("output", "TEXT", "NOT NULL DEFAULT ''"),
        ],
        fks: &[("schedule_id", "schedules")],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
    PgTable {
        name: "subagent_runs",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("parent_conversation_id", "TEXT", "NOT NULL DEFAULT ''"),
            c("child_conversation_id", "TEXT", "NOT NULL DEFAULT ''"),
            c("title", "TEXT", "NOT NULL DEFAULT ''"),
            c("prompt", "TEXT", "NOT NULL DEFAULT ''"),
            c("status", "TEXT", "NOT NULL DEFAULT 'running'"),
            c("result", "TEXT", "NOT NULL DEFAULT ''"),
            c("error", "TEXT", "NOT NULL DEFAULT ''"),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("finished_at", "DOUBLE PRECISION", ""),
            c("batch_id", "TEXT", "NOT NULL DEFAULT ''"),
            c("stage", "TEXT", "NOT NULL DEFAULT ''"),
            c("messages_json", "TEXT", "NOT NULL DEFAULT '[]'"),
            c("tokens", "BIGINT", "NOT NULL DEFAULT 0"),
            c("role", "TEXT", "NOT NULL DEFAULT ''"),
            c("model", "TEXT", "NOT NULL DEFAULT ''"),
            c("workspace", "TEXT", "NOT NULL DEFAULT ''"),
            c("source", "TEXT", "NOT NULL DEFAULT 'orchestrator'"),
            c("read_only", "BIGINT", "NOT NULL DEFAULT 0"),
        ],
        fks: &[("parent_conversation_id", "conversations")],
        extra_constraints: &[],
        copy_rowid_to_seq: false,
    },
];

/// Complete index set: SQLite parity indexes + Postgres-specific partial and
/// composite indexes for hot queries and multi-user scoping.
const PG_INDEXES: &[(&str, &str)] = &[
    // Users
    (
        "idx_users_role",
        "CREATE INDEX IF NOT EXISTS idx_users_role ON users(role)",
    ),
    // Conversations
    (
        "idx_conversations_pinned_updated",
        "CREATE INDEX IF NOT EXISTS idx_conversations_pinned_updated ON conversations(pinned, updated_at DESC)",
    ),
    (
        "idx_conversations_owner_pinned_updated",
        "CREATE INDEX IF NOT EXISTS idx_conversations_owner_pinned_updated ON conversations(owner_username, pinned DESC, updated_at DESC)",
    ),
    // Messages
    (
        "idx_messages_conv_created",
        "CREATE INDEX IF NOT EXISTS idx_messages_conv_created ON messages(conversation_id, created_at)",
    ),
    (
        "idx_messages_conv_visible_created",
        "CREATE INDEX IF NOT EXISTS idx_messages_conv_visible_created ON messages(conversation_id, created_at DESC, seq DESC) WHERE hidden = 0",
    ),
    (
        "idx_messages_streaming",
        "CREATE INDEX IF NOT EXISTS idx_messages_streaming ON messages(status) WHERE status = 'streaming'",
    ),
    (
        "idx_messages_conv_seq",
        "CREATE INDEX IF NOT EXISTS idx_messages_conv_seq ON messages(conversation_id, seq)",
    ),
    // Sessions
    (
        "idx_sessions_user_active",
        "CREATE INDEX IF NOT EXISTS idx_sessions_user_active ON sessions(username, revoked, expires_at)",
    ),
    (
        "idx_sessions_expires",
        "CREATE INDEX IF NOT EXISTS idx_sessions_expires ON sessions(expires_at)",
    ),
    (
        "idx_sessions_active_partial",
        "CREATE INDEX IF NOT EXISTS idx_sessions_active_partial ON sessions(id, username, expires_at) WHERE revoked = 0",
    ),
    // Artifacts
    (
        "idx_artifacts_conv",
        "CREATE INDEX IF NOT EXISTS idx_artifacts_conv ON artifacts(conversation_id, created_at)",
    ),
    (
        "idx_artifacts_created",
        "CREATE INDEX IF NOT EXISTS idx_artifacts_created ON artifacts(created_at DESC)",
    ),
    // Passkeys
    (
        "idx_passkeys_user",
        "CREATE INDEX IF NOT EXISTS idx_passkeys_user ON passkeys(username)",
    ),
    // Workflows
    (
        "idx_workflows_parent",
        "CREATE INDEX IF NOT EXISTS idx_workflows_parent ON workflows(parent_conversation_id, created_at)",
    ),
    (
        "idx_workflows_status_created",
        "CREATE INDEX IF NOT EXISTS idx_workflows_status_created ON workflows(status, created_at DESC)",
    ),
    (
        "idx_workflows_running",
        "CREATE INDEX IF NOT EXISTS idx_workflows_running ON workflows(status) WHERE status = 'running'",
    ),
    (
        "idx_workflow_steps_wf",
        "CREATE INDEX IF NOT EXISTS idx_workflow_steps_wf ON workflow_steps(workflow_id, step_no)",
    ),
    // Schedules
    (
        "idx_schedules_enabled_next",
        "CREATE INDEX IF NOT EXISTS idx_schedules_enabled_next ON schedules(enabled, next_run_at) WHERE enabled = 1",
    ),
    (
        "idx_schedule_runs_sched",
        "CREATE INDEX IF NOT EXISTS idx_schedule_runs_sched ON schedule_runs(schedule_id, started_at DESC)",
    ),
    (
        "idx_schedule_runs_started",
        "CREATE INDEX IF NOT EXISTS idx_schedule_runs_started ON schedule_runs(started_at DESC)",
    ),
    // Subagents
    (
        "idx_subagent_runs_parent",
        "CREATE INDEX IF NOT EXISTS idx_subagent_runs_parent ON subagent_runs(parent_conversation_id, created_at)",
    ),
    (
        "idx_subagent_runs_child",
        "CREATE INDEX IF NOT EXISTS idx_subagent_runs_child ON subagent_runs(child_conversation_id)",
    ),
    (
        "idx_subagent_runs_batch",
        "CREATE INDEX IF NOT EXISTS idx_subagent_runs_batch ON subagent_runs(batch_id)",
    ),
    (
        "idx_subagent_runs_status",
        "CREATE INDEX IF NOT EXISTS idx_subagent_runs_status ON subagent_runs(status)",
    ),
    (
        "idx_subagent_runs_active",
        "CREATE INDEX IF NOT EXISTS idx_subagent_runs_active ON subagent_runs(parent_conversation_id, status) WHERE status IN ('queued', 'running')",
    ),
];

fn create_table_sql(t: &PgTable) -> String {
    let mut defs: Vec<String> = Vec::new();
    for col in t.cols {
        let pk = if col.name == t.pk { " PRIMARY KEY" } else { "" };
        let tail = if col.constraint.is_empty() {
            String::new()
        } else {
            format!(" {}", col.constraint)
        };
        defs.push(format!("    {} {}{pk}{tail}", col.name, col.ty));
    }
    for (col, parent) in t.fks {
        defs.push(format!(
            "    FOREIGN KEY ({col}) REFERENCES {parent}(id) ON DELETE CASCADE"
        ));
    }
    for extra in t.extra_constraints {
        defs.push(format!("    {extra}"));
    }
    format!(
        "CREATE TABLE IF NOT EXISTS {} (\n{}\n);\n",
        t.name,
        defs.join(",\n")
    )
}

/// Full idempotent DDL for the Postgres schema (safe to run repeatedly).
pub fn pg_schema_ddl() -> String {
    let mut out = String::from(
        "CREATE TABLE IF NOT EXISTS _schema_migrations (\n    version INTEGER PRIMARY KEY,\n    name TEXT NOT NULL,\n    applied_at DOUBLE PRECISION NOT NULL\n);\n",
    );
    for t in PG_TABLES {
        out.push_str(&create_table_sql(t));
        for col in t.cols {
            if col.name != t.pk {
                let tail = if col.constraint.is_empty() {
                    String::new()
                } else {
                    format!(" {}", col.constraint)
                };
                out.push_str(&format!(
                    "ALTER TABLE {} ADD COLUMN IF NOT EXISTS {} {}{tail};\n",
                    t.name, col.name, col.ty
                ));
            }
        }
    }
    for (_, idx_sql) in PG_INDEXES {
        out.push_str(idx_sql);
        out.push_str(";\n");
    }
    out
}

/// Ensure schema cleanly without emitting `NOTICE: ... already exists` on
/// steady-state periodic syncs. Inspects `information_schema` and `pg_indexes`
/// first and only runs DDL statements that are actually missing.
fn ensure_pg_schema_quiet(client: &mut postgres::Client) -> Result<bool> {
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS _schema_migrations (
                version INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                applied_at DOUBLE PRECISION NOT NULL
            );",
        )
        .map_err(|e| anyhow!("pg migrations table: {e}"))?;

    let existing_cols: HashSet<(String, String)> = client
        .query(
            "SELECT table_name, column_name FROM information_schema.columns WHERE table_schema = 'public'",
            &[],
        )
        .map_err(|e| anyhow!("pg inspect columns: {e}"))?
        .into_iter()
        .filter_map(|r| {
            Some((
                r.try_get::<_, String>(0).ok()?,
                r.try_get::<_, String>(1).ok()?,
            ))
        })
        .collect();

    let existing_tables: HashSet<String> = existing_cols.iter().map(|(t, _)| t.clone()).collect();

    let existing_indexes: HashSet<String> = client
        .query(
            "SELECT indexname FROM pg_indexes WHERE schemaname = 'public'",
            &[],
        )
        .map_err(|e| anyhow!("pg inspect indexes: {e}"))?
        .into_iter()
        .filter_map(|r| r.try_get::<_, String>(0).ok())
        .collect();

    let mut ddl_changed = false;
    for t in PG_TABLES {
        if !existing_tables.contains(t.name) {
            client
                .batch_execute(&create_table_sql(t))
                .map_err(|e| anyhow!("pg create table {}: {e}", t.name))?;
            ddl_changed = true;
            continue;
        }
        for col in t.cols {
            if !existing_cols.contains(&(t.name.to_string(), col.name.to_string())) {
                let tail = if col.constraint.is_empty() {
                    String::new()
                } else {
                    format!(" {}", col.constraint)
                };
                let alter = format!(
                    "ALTER TABLE {} ADD COLUMN {} {}{tail};",
                    t.name, col.name, col.ty
                );
                client
                    .batch_execute(&alter)
                    .map_err(|e| anyhow!("pg alter table {}.{}: {e}", t.name, col.name))?;
                ddl_changed = true;
            }
        }
    }

    for (idx_name, idx_sql) in PG_INDEXES {
        if !existing_indexes.contains(*idx_name) {
            client
                .batch_execute(idx_sql)
                .map_err(|e| anyhow!("pg create index {idx_name}: {e}"))?;
            ddl_changed = true;
        }
    }

    let applied: Option<i32> = client
        .query_opt(
            "SELECT version FROM _schema_migrations WHERE version = $1",
            &[&SCHEMA_VERSION],
        )
        .map_err(|e| anyhow!("pg check migration version: {e}"))?
        .and_then(|r| r.try_get(0).ok());
    if applied.is_none() || ddl_changed {
        client
            .execute(
                "INSERT INTO _schema_migrations (version, name, applied_at) VALUES ($1, $2, $3)
                 ON CONFLICT (version) DO UPDATE SET name = EXCLUDED.name, applied_at = EXCLUDED.applied_at",
                &[&SCHEMA_VERSION, &SCHEMA_VERSION_NAME, &now_ts()],
            )
            .map_err(|e| anyhow!("pg record migration version: {e}"))?;
    }
    Ok(ddl_changed)
}

#[derive(Debug)]
pub struct PgMigrationReport {
    pub tables: Vec<(String, usize)>,
    pub total_rows: usize,
    pub duration_ms: u128,
}

fn to_pg_value_typed(v: rusqlite::types::Value, pg_ty: &str) -> Box<dyn ToSql + Sync> {
    match v {
        rusqlite::types::Value::Null => match pg_ty {
            "BIGINT" => Box::new(Option::<i64>::None) as Box<dyn ToSql + Sync>,
            "DOUBLE PRECISION" => Box::new(Option::<f64>::None) as Box<dyn ToSql + Sync>,
            "BYTEA" => Box::new(Option::<Vec<u8>>::None) as Box<dyn ToSql + Sync>,
            _ => Box::new(Option::<String>::None) as Box<dyn ToSql + Sync>,
        },
        rusqlite::types::Value::Integer(i) => {
            if pg_ty == "DOUBLE PRECISION" {
                Box::new(i as f64) as Box<dyn ToSql + Sync>
            } else {
                Box::new(i) as Box<dyn ToSql + Sync>
            }
        }
        rusqlite::types::Value::Real(f) => {
            if pg_ty == "BIGINT" {
                Box::new(f as i64) as Box<dyn ToSql + Sync>
            } else {
                Box::new(f) as Box<dyn ToSql + Sync>
            }
        }
        rusqlite::types::Value::Text(s) => Box::new(s) as Box<dyn ToSql + Sync>,
        rusqlite::types::Value::Blob(b) => Box::new(b) as Box<dyn ToSql + Sync>,
    }
}

/// Build a multi-row parameterized UPSERT statement for `row_count` rows.
fn build_batch_upsert_sql(table: &str, pk: &str, col_names: &[&str], row_count: usize) -> String {
    let ncols = col_names.len();
    let mut tuples = Vec::with_capacity(row_count);
    for r in 0..row_count {
        let base = r * ncols;
        let ph: Vec<String> = (1..=ncols).map(|c| format!("${}", base + c)).collect();
        tuples.push(format!("({})", ph.join(", ")));
    }
    let set_clause = col_names
        .iter()
        .filter(|c| **c != pk)
        .map(|c| format!("{c} = EXCLUDED.{c}"))
        .collect::<Vec<_>>()
        .join(", ");
    if set_clause.is_empty() {
        format!(
            "INSERT INTO {table} ({}) VALUES {} ON CONFLICT ({pk}) DO NOTHING",
            col_names.join(", "),
            tuples.join(", ")
        )
    } else {
        format!(
            "INSERT INTO {table} ({}) VALUES {} ON CONFLICT ({pk}) DO UPDATE SET {set_clause}",
            col_names.join(", "),
            tuples.join(", ")
        )
    }
}

/// Copy every app table from a SQLite file into Postgres and verify the
/// copy (every source primary key must be present in Postgres). Idempotent;
/// source is opened read-only. Returns Err (leaving Postgres at its previous
/// state) if any table fails or verification fails.
pub fn migrate_sqlite_to_pg(src: &Path, pg_url: &str) -> Result<PgMigrationReport> {
    let started = Instant::now();
    let mut client = postgres::Client::connect(pg_url, postgres::NoTls)
        .map_err(|e| anyhow!("pg connect: {e}"))?;
    client
        .batch_execute(
            "SET statement_timeout = '30s'; SET lock_timeout = '5s'; SET application_name = 'agy-pg-migrate';",
        )
        .map_err(|e| anyhow!("pg init: {e}"))?;
    let ddl_changed = ensure_pg_schema_quiet(&mut client)?;

    let src_conn = rusqlite::Connection::open_with_flags(src, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| anyhow!("open sqlite source (read-only): {e}"))?;
    let _ = src_conn.execute_batch("PRAGMA busy_timeout = 5000;");
    let mut report_tables: Vec<(String, usize)> = Vec::new();
    let mut total_synced = 0usize;

    for table in PG_TABLES {
        // Older SQLite files may predate newer tables (e.g. `users`) or columns.
        let mut present: Vec<String> = Vec::new();
        {
            let mut stmt = src_conn
                .prepare(&format!("PRAGMA table_info({})", table.name))
                .map_err(|e| anyhow!("table_info {}: {e}", table.name))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .map_err(|e| anyhow!("table_info {}: {e}", table.name))?;
            for name in rows.flatten() {
                present.push(name);
            }
        }
        let cols: Vec<&PgCol> = table
            .cols
            .iter()
            .filter(|col| {
                (table.copy_rowid_to_seq && col.name == "seq")
                    || present.iter().any(|p| p == col.name)
            })
            .collect();
        if cols.is_empty() {
            report_tables.push((table.name.to_string(), 0));
            continue;
        }
        let select_exprs: Vec<&str> = cols
            .iter()
            .map(|col| {
                if table.copy_rowid_to_seq && col.name == "seq" {
                    "rowid"
                } else {
                    col.name
                }
            })
            .collect();
        let col_names: Vec<&str> = cols.iter().map(|c| c.name).collect();
        let select = format!("SELECT {} FROM {}", select_exprs.join(", "), table.name);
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

        if !rows.is_empty() {
            let result: Result<()> = (|| {
                client
                    .batch_execute("BEGIN")
                    .map_err(|e| anyhow!("pg begin: {e}"))?;
                for chunk in rows.chunks(UPSERT_BATCH_SIZE) {
                    let sql = build_batch_upsert_sql(table.name, table.pk, &col_names, chunk.len());
                    let mut vals: Vec<Box<dyn ToSql + Sync>> =
                        Vec::with_capacity(chunk.len() * cols.len());
                    for row in chunk {
                        for (i, v) in row.iter().enumerate() {
                            vals.push(to_pg_value_typed(v.clone(), cols[i].ty));
                        }
                    }
                    let refs: Vec<&(dyn ToSql + Sync)> =
                        vals.iter().map(|v| &**v as &(dyn ToSql + Sync)).collect();
                    client
                        .execute(&sql, &refs)
                        .map_err(|e| anyhow!("pg batch upsert {}: {e}", table.name))?;
                }
                if table.copy_rowid_to_seq {
                    // Advance identity sequence past the max imported rowid so future PG inserts don't collide.
                    client
                        .batch_execute(
                            "SELECT setval(pg_get_serial_sequence('messages', 'seq'), COALESCE((SELECT MAX(seq) FROM messages), 1), (SELECT COUNT(*) > 0 FROM messages));",
                        )
                        .map_err(|e| anyhow!("pg setval messages.seq: {e}"))?;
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
            let pk_idx = col_names
                .iter()
                .position(|c| *c == table.pk)
                .ok_or_else(|| {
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
            let found: i64 = client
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
            if found as usize != rows.len() {
                return Err(anyhow!(
                    "migration verification failed for {}: {found} of {} source rows present in pg",
                    table.name,
                    rows.len()
                ));
            }
        }
        total_synced += rows.len();
        report_tables.push((table.name.to_string(), rows.len()));
    }

    if ddl_changed && total_synced > 0 {
        let _ = client.batch_execute("ANALYZE;");
    }

    Ok(PgMigrationReport {
        tables: report_tables,
        total_rows: total_synced,
        duration_ms: started.elapsed().as_millis(),
    })
}
