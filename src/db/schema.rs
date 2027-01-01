//! Postgres schema initialization and quiet idempotent migrations (v5.15.0).

use std::collections::HashSet;

use anyhow::{anyhow, Result};

use super::{now_ts, Database};

const SCHEMA_VERSION: i32 = 4;
const SCHEMA_VERSION_NAME: &str = "v5.25.0_model_reasoning_caps";

pub const PG_TABLE_NAMES: &[&str] = &[
    "users",
    "conversations",
    "messages",
    "settings",
    "sessions",
    "personas",
    "templates",
    "artifacts",
    "passkeys",
    "schedules",
    "agent_resume_notes",
    "plan_steps",
    "workflows",
    "workflow_steps",
    "workflow_templates",
    "schedule_runs",
    "subagent_runs",
    "agent_notes",
    "file_owners",
    "llama_kv_snapshots",
    "model_reasoning_caps",
];

const BUILTIN_PERSONAS: &[(&str, &str, &str)] = &[
    ("default", "Default", ""),
    (
        "homelab-ops",
        "Systems & Ops",
        "You are a senior Linux & Docker systems engineer managing this environment. Be concise, verify live system state with tools before recommending changes, and present findings in clean Markdown tables.",
    ),
    (
        "code-reviewer",
        "Code Reviewer",
        "You are a thorough code reviewer. Focus on bugs, edge cases, security issues, performance, and maintainability. Cite exact file paths and line numbers, and propose minimal, surgical fixes.",
    ),
    (
        "concise-cli",
        "Concise CLI",
        "Answer as tersely as possible with exact commands, code snippets, or compact tables. Skip filler and preamble.",
    ),
];

const BUILTIN_TEMPLATES: &[(&str, &str, &str)] = &[
    (
        "docker-health",
        "Docker Health Audit",
        "Check `docker ps` and highlight any unhealthy, restarting, or exited containers in a clean Markdown table.",
    ),
    (
        "git-status",
        "Repo Status & Recent Commits",
        "Run `git status` and `git log -n 10 --oneline` in the active workspace and summarize pending changes.",
    ),
    (
        "sys-resources",
        "System Resources",
        "Show CPU load, RAM, disk usage (`df -h`), and top 5 memory-consuming processes in a table.",
    ),
    (
        "project-overview",
        "Project Overview",
        "Inspect the active workspace directory structure and summarize key files, dependencies, and how to build/run it.",
    ),
];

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

struct PgTable {
    name: &'static str,
    pk: &'static str,
    cols: &'static [PgCol],
    fks: &'static [(&'static str, &'static str)],
    extra_constraints: &'static [&'static str],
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
    },
    PgTable {
        name: "agent_notes",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("title", "TEXT", "NOT NULL DEFAULT ''"),
            c("content", "TEXT", "NOT NULL DEFAULT ''"),
            c("topic", "TEXT", "NOT NULL DEFAULT ''"),
            c("tags_json", "TEXT", "NOT NULL DEFAULT '[]'"),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("updated_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
        ],
        fks: &[],
        extra_constraints: &[],
    },
    PgTable {
        name: "file_owners",
        pk: "id",
        cols: &[
            c("id", "TEXT", ""),
            c("kind", "TEXT", "NOT NULL DEFAULT ''"),
            c("stored_name", "TEXT", "NOT NULL DEFAULT ''"),
            c("owner_username", "TEXT", "NOT NULL DEFAULT ''"),
            c("conversation_id", "TEXT", "NOT NULL DEFAULT ''"),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
        ],
        fks: &[],
        extra_constraints: &["UNIQUE(kind, stored_name)"],
    },
    PgTable {
        name: "model_reasoning_caps",
        pk: "key",
        cols: &[
            c("key", "TEXT", ""),
            c("provider_type", "TEXT", "NOT NULL DEFAULT ''"),
            c("base_url", "TEXT", "NOT NULL DEFAULT ''"),
            c("model", "TEXT", "NOT NULL DEFAULT ''"),
            c("reasoning_levels_json", "TEXT", "NOT NULL DEFAULT '[]'"),
            c("default_reasoning_level", "TEXT", "NOT NULL DEFAULT ''"),
            c("native_reasoning_effort", "BIGINT", "NOT NULL DEFAULT 0"),
            c(
                "reasoning_effort_rejected_json",
                "TEXT",
                "NOT NULL DEFAULT '[]'",
            ),
            c("supports_thinking_toggle", "BIGINT", "NOT NULL DEFAULT 0"),
            c("capabilities_json", "TEXT", "NOT NULL DEFAULT '{}'"),
            c("source", "TEXT", "NOT NULL DEFAULT 'live'"),
            c("updated_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
        ],
        fks: &[],
        extra_constraints: &[],
    },
    PgTable {
        name: "llama_kv_snapshots",
        pk: "key",
        cols: &[
            c("key", "TEXT", ""),
            c("kind", "TEXT", "NOT NULL DEFAULT 'conversation'"),
            c("conversation_id", "TEXT", "NOT NULL DEFAULT ''"),
            c("filename", "TEXT", "NOT NULL DEFAULT ''"),
            c("model_alias", "TEXT", "NOT NULL DEFAULT ''"),
            c("model_path", "TEXT", "NOT NULL DEFAULT ''"),
            c("reasoning_level", "TEXT", "NOT NULL DEFAULT 'medium'"),
            c("prefix_hash", "TEXT", "NOT NULL DEFAULT ''"),
            c("n_tokens", "BIGINT", "NOT NULL DEFAULT 0"),
            c("n_bytes", "BIGINT", "NOT NULL DEFAULT 0"),
            c("save_ms", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("restore_ms", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("last_used_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("created_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
            c("updated_at", "DOUBLE PRECISION", "NOT NULL DEFAULT 0"),
        ],
        fks: &[],
        extra_constraints: &[],
    },
];

const PG_INDEXES: &[(&str, &str)] = &[
    ("idx_users_role", "CREATE INDEX IF NOT EXISTS idx_users_role ON users(role)"),
    ("idx_conversations_pinned_updated", "CREATE INDEX IF NOT EXISTS idx_conversations_pinned_updated ON conversations(pinned, updated_at DESC)"),
    ("idx_conversations_owner_pinned_updated", "CREATE INDEX IF NOT EXISTS idx_conversations_owner_pinned_updated ON conversations(owner_username, pinned DESC, updated_at DESC)"),
    ("idx_messages_conv_created", "CREATE INDEX IF NOT EXISTS idx_messages_conv_created ON messages(conversation_id, created_at)"),
    ("idx_messages_conv_visible_created", "CREATE INDEX IF NOT EXISTS idx_messages_conv_visible_created ON messages(conversation_id, created_at DESC, seq DESC) WHERE hidden = 0"),
    ("idx_messages_streaming", "CREATE INDEX IF NOT EXISTS idx_messages_streaming ON messages(status) WHERE status = 'streaming'"),
    ("idx_messages_conv_seq", "CREATE INDEX IF NOT EXISTS idx_messages_conv_seq ON messages(conversation_id, seq)"),
    ("idx_sessions_user_active", "CREATE INDEX IF NOT EXISTS idx_sessions_user_active ON sessions(username, revoked, expires_at)"),
    ("idx_sessions_expires", "CREATE INDEX IF NOT EXISTS idx_sessions_expires ON sessions(expires_at)"),
    ("idx_sessions_active_partial", "CREATE INDEX IF NOT EXISTS idx_sessions_active_partial ON sessions(id, username, expires_at) WHERE revoked = 0"),
    ("idx_artifacts_conv", "CREATE INDEX IF NOT EXISTS idx_artifacts_conv ON artifacts(conversation_id, created_at)"),
    ("idx_artifacts_created", "CREATE INDEX IF NOT EXISTS idx_artifacts_created ON artifacts(created_at DESC)"),
    ("idx_passkeys_user", "CREATE INDEX IF NOT EXISTS idx_passkeys_user ON passkeys(username)"),
    ("idx_workflows_parent", "CREATE INDEX IF NOT EXISTS idx_workflows_parent ON workflows(parent_conversation_id, created_at)"),
    ("idx_workflows_status_created", "CREATE INDEX IF NOT EXISTS idx_workflows_status_created ON workflows(status, created_at DESC)"),
    ("idx_workflows_running", "CREATE INDEX IF NOT EXISTS idx_workflows_running ON workflows(status) WHERE status = 'running'"),
    ("idx_workflow_steps_wf", "CREATE INDEX IF NOT EXISTS idx_workflow_steps_wf ON workflow_steps(workflow_id, step_no)"),
    ("idx_schedules_enabled_next", "CREATE INDEX IF NOT EXISTS idx_schedules_enabled_next ON schedules(enabled, next_run_at) WHERE enabled = 1"),
    ("idx_schedule_runs_sched", "CREATE INDEX IF NOT EXISTS idx_schedule_runs_sched ON schedule_runs(schedule_id, started_at DESC)"),
    ("idx_schedule_runs_started", "CREATE INDEX IF NOT EXISTS idx_schedule_runs_started ON schedule_runs(started_at DESC)"),
    ("idx_subagent_runs_parent", "CREATE INDEX IF NOT EXISTS idx_subagent_runs_parent ON subagent_runs(parent_conversation_id, created_at)"),
    ("idx_subagent_runs_child", "CREATE INDEX IF NOT EXISTS idx_subagent_runs_child ON subagent_runs(child_conversation_id)"),
    ("idx_subagent_runs_batch", "CREATE INDEX IF NOT EXISTS idx_subagent_runs_batch ON subagent_runs(batch_id)"),
    ("idx_subagent_runs_status", "CREATE INDEX IF NOT EXISTS idx_subagent_runs_status ON subagent_runs(status)"),
    ("idx_subagent_runs_active", "CREATE INDEX IF NOT EXISTS idx_subagent_runs_active ON subagent_runs(parent_conversation_id, status) WHERE status IN ('queued', 'running')"),
    ("idx_agent_notes_updated", "CREATE INDEX IF NOT EXISTS idx_agent_notes_updated ON agent_notes(updated_at DESC)"),
    ("idx_file_owners_owner", "CREATE INDEX IF NOT EXISTS idx_file_owners_owner ON file_owners(owner_username)"),
    ("idx_model_reasoning_caps_updated", "CREATE INDEX IF NOT EXISTS idx_model_reasoning_caps_updated ON model_reasoning_caps(updated_at DESC)"),
    ("idx_llama_kv_kind_used", "CREATE INDEX IF NOT EXISTS idx_llama_kv_kind_used ON llama_kv_snapshots(kind, last_used_at)"),
    ("idx_llama_kv_conv", "CREATE INDEX IF NOT EXISTS idx_llama_kv_conv ON llama_kv_snapshots(conversation_id) WHERE conversation_id <> ''"),
    ("idx_users_lower_username", "CREATE UNIQUE INDEX IF NOT EXISTS idx_users_lower_username ON users(lower(username))"),
    ("idx_conversations_lower_owner", "CREATE INDEX IF NOT EXISTS idx_conversations_lower_owner ON conversations(lower(owner_username))"),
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

pub fn pg_schema_ddl() -> String {
    let mut out = String::from(
        "CREATE TABLE IF NOT EXISTS _schema_migrations (\n    version INTEGER PRIMARY KEY,\n    name TEXT NOT NULL,\n    applied_at DOUBLE PRECISION NOT NULL\n);\n",
    );
    for t in PG_TABLES {
        out.push_str(&create_table_sql(t));
    }
    for (_, idx_sql) in PG_INDEXES {
        out.push_str(idx_sql);
        out.push_str(";\n");
    }
    out
}

impl Database {
    pub(super) fn init_schema(&self) -> Result<()> {
        let schema = self.pool.schema().to_string();
        let now = now_ts();
        self.pool.with_client(move |client| {
            let lock_key = format!("agy_schema:{schema}");
            client
                .execute("SELECT pg_advisory_lock(hashtext($1))", &[&lock_key])
                .map_err(|e| anyhow!("pg advisory lock: {e}"))?;
            let res: Result<()> = (|| {
            let exists_mig: Option<i64> = client
                .query_opt(
                    "SELECT 1::bigint FROM information_schema.tables WHERE table_schema = $1 AND table_name = '_schema_migrations'",
                    &[&schema],
                )
                .map_err(|e| anyhow!("pg inspect _schema_migrations: {e}"))?
                .and_then(|r| r.try_get(0).ok());
            if exists_mig.is_none() {
                client
                    .batch_execute(
                        "CREATE TABLE IF NOT EXISTS _schema_migrations (
                            version INTEGER PRIMARY KEY,
                            name TEXT NOT NULL,
                            applied_at DOUBLE PRECISION NOT NULL
                        );",
                    )
                    .map_err(|e| anyhow!("pg create _schema_migrations: {e}"))?;
            }

            let existing_cols: HashSet<(String, String)> = client
                .query(
                    "SELECT table_name, column_name FROM information_schema.columns WHERE table_schema = $1",
                    &[&schema],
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
            let existing_tables: HashSet<String> =
                existing_cols.iter().map(|(t, _)| t.clone()).collect();
            let existing_indexes: HashSet<String> = client
                .query(
                    "SELECT indexname FROM pg_indexes WHERE schemaname = $1",
                    &[&schema],
                )
                .map_err(|e| anyhow!("pg inspect indexes: {e}"))?
                .into_iter()
                .filter_map(|r| r.try_get::<_, String>(0).ok())
                .collect();

            let mut changed = false;
            for t in PG_TABLES {
                if !existing_tables.contains(t.name) {
                    client
                        .batch_execute(&create_table_sql(t))
                        .map_err(|e| anyhow!("pg create table {}: {e}", t.name))?;
                    changed = true;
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
                        changed = true;
                    }
                }
            }
            for (idx_name, idx_sql) in PG_INDEXES {
                if !existing_indexes.contains(*idx_name) {
                    client
                        .batch_execute(idx_sql)
                        .map_err(|e| anyhow!("pg create index {idx_name}: {e}"))?;
                    changed = true;
                }
            }

            let applied: Option<i32> = client
                .query_opt(
                    "SELECT version FROM _schema_migrations WHERE version = $1",
                    &[&SCHEMA_VERSION],
                )
                .map_err(|e| anyhow!("pg check migration version: {e}"))?
                .and_then(|r| r.try_get(0).ok());
            if applied.is_none() || changed {
                client
                    .execute(
                        "INSERT INTO _schema_migrations (version, name, applied_at) VALUES ($1, $2, $3)
                         ON CONFLICT (version) DO UPDATE SET name = EXCLUDED.name, applied_at = EXCLUDED.applied_at",
                        &[&SCHEMA_VERSION, &SCHEMA_VERSION_NAME, &now],
                    )
                    .map_err(|e| anyhow!("pg record migration version: {e}"))?;
            }

            // One-time data migrations (idempotent via settings keys).
            let allow_mig: Option<String> = client
                .query_opt(
                    "SELECT value FROM settings WHERE key = $1",
                    &[&"allow_all_tools_default_migrated"],
                )
                .map_err(|e| anyhow!("pg read allow_all_tools_default_migrated: {e}"))?
                .and_then(|r| r.try_get(0).ok());
            if allow_mig.is_none() {
                let mut tx = client.transaction().map_err(|e| anyhow!("pg tx: {e}"))?;
                tx.execute(
                    "UPDATE conversations SET allow_all_tools = 0 WHERE allow_all_tools = 1",
                    &[],
                )
                .map_err(|e| anyhow!("pg allow_all_tools migration: {e}"))?;
                tx.execute(
                    "INSERT INTO settings (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                    &[&"allow_all_tools_default_migrated", &"true"],
                )
                .map_err(|e| anyhow!("pg allow_all_tools flag: {e}"))?;
                tx.commit().map_err(|e| anyhow!("pg tx commit: {e}"))?;
            }

            let ws_mig: Option<String> = client
                .query_opt(
                    "SELECT value FROM settings WHERE key = $1",
                    &[&"schedules_legacy_home_workspace_migrated"],
                )
                .map_err(|e| anyhow!("pg read schedules_legacy_home_workspace_migrated: {e}"))?
                .and_then(|r| r.try_get(0).ok());
            if ws_mig.is_none() {
                let mut tx = client.transaction().map_err(|e| anyhow!("pg tx: {e}"))?;
                tx.execute(
                    "UPDATE schedules SET workspace = '' WHERE workspace LIKE '/home/%'",
                    &[],
                )
                .map_err(|e| anyhow!("pg schedules migration: {e}"))?;
                tx.execute(
                    "INSERT INTO settings (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                    &[&"schedules_legacy_home_workspace_migrated", &"true"],
                )
                .map_err(|e| anyhow!("pg schedules flag: {e}"))?;
                tx.commit().map_err(|e| anyhow!("pg tx commit: {e}"))?;
            }

            // Seed built-in personas & templates idempotently.
            for (pid, pname, pinstr) in BUILTIN_PERSONAS {
                client
                    .execute(
                        "INSERT INTO personas (id, name, instructions, is_builtin, created_at)
                         VALUES ($1, $2, $3, 1, $4) ON CONFLICT (id) DO NOTHING",
                        &[pid, pname, pinstr, &now],
                    )
                    .map_err(|e| anyhow!("pg seed persona {pid}: {e}"))?;
            }
            for (tid, tname, tprompt) in BUILTIN_TEMPLATES {
                client
                    .execute(
                        "INSERT INTO templates (id, name, prompt, is_builtin, created_at)
                         VALUES ($1, $2, $3, 1, $4) ON CONFLICT (id) DO NOTHING",
                        &[tid, tname, tprompt, &now],
                    )
                    .map_err(|e| anyhow!("pg seed template {tid}: {e}"))?;
            }
            Ok(())
            })();
            let _ = client.execute("SELECT pg_advisory_unlock(hashtext($1))", &[&lock_key]);
            res
        })
    }
}
