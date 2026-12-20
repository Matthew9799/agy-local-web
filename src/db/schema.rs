use anyhow::Result;
use rusqlite::{params, Connection};

use super::{now_ts, Database};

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

fn ensure_column(conn: &Connection, table: &str, column: &str, ddl: &str) {
    let mut stmt = match conn.prepare(&format!("PRAGMA table_info({})", table)) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("schema table_info failed for {table}: {e}");
            return;
        }
    };
    let exists = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .ok()
        .map(|rows| rows.flatten().any(|c| c == column))
        .unwrap_or(false);
    if !exists {
        if let Err(e) = conn.execute(
            &format!("ALTER TABLE {} ADD COLUMN {} {}", table, column, ddl),
            [],
        ) {
            tracing::warn!("schema migration failed adding {table}.{column}: {e}");
        }
    }
}

impl Database {
    pub(super) fn init_schema(&self) -> Result<()> {
        let conn = self.conn();
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS conversations (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                workspace TEXT NOT NULL,
                proxy_mode TEXT NOT NULL DEFAULT 'lms2-proxy',
                backend TEXT NOT NULL DEFAULT 'strata',
                model TEXT NOT NULL DEFAULT 'auto',
                persona_id TEXT NOT NULL DEFAULT 'default',
                lightweight INTEGER NOT NULL DEFAULT 1,
                allow_all_tools INTEGER NOT NULL DEFAULT 0,
                mcp_servers_json TEXT NOT NULL DEFAULT '[]',
                sdk_conversation_id TEXT,
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL
            );
            CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                conversation_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL DEFAULT '',
                thoughts TEXT NOT NULL DEFAULT '',
                tools_json TEXT NOT NULL DEFAULT '[]',
                usage_json TEXT NOT NULL DEFAULT '{}',
                status TEXT NOT NULL DEFAULT 'done',
                created_at REAL NOT NULL,
                FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_messages_conv_created ON messages(conversation_id, created_at);
            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                username TEXT NOT NULL,
                ip TEXT NOT NULL DEFAULT '',
                user_agent TEXT NOT NULL DEFAULT '',
                created_at REAL NOT NULL,
                last_seen REAL NOT NULL,
                expires_at REAL NOT NULL,
                revoked INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_user_active ON sessions(username, revoked, expires_at);
            CREATE TABLE IF NOT EXISTS personas (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                instructions TEXT NOT NULL DEFAULT '',
                is_builtin INTEGER NOT NULL DEFAULT 0,
                created_at REAL NOT NULL
            );
            CREATE TABLE IF NOT EXISTS templates (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                prompt TEXT NOT NULL,
                is_builtin INTEGER NOT NULL DEFAULT 0,
                created_at REAL NOT NULL
            );
            CREATE TABLE IF NOT EXISTS artifacts (
                id TEXT PRIMARY KEY,
                conversation_id TEXT NOT NULL,
                title TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'markdown',
                content TEXT NOT NULL,
                created_at REAL NOT NULL,
                FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_artifacts_conv ON artifacts(conversation_id, created_at);
            CREATE TABLE IF NOT EXISTS users (
                username TEXT PRIMARY KEY,
                display_name TEXT NOT NULL DEFAULT '',
                password_hash TEXT NOT NULL DEFAULT '',
                role TEXT NOT NULL DEFAULT 'user',
                totp_enabled INTEGER NOT NULL DEFAULT 0,
                totp_secret TEXT NOT NULL DEFAULT '',
                totp_pending_secret TEXT NOT NULL DEFAULT '',
                disabled INTEGER NOT NULL DEFAULT 0,
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL,
                last_login_at REAL
            );
            CREATE INDEX IF NOT EXISTS idx_users_role ON users(role);
            CREATE TABLE IF NOT EXISTS passkeys (
                id TEXT PRIMARY KEY,
                username TEXT NOT NULL,
                name TEXT NOT NULL,
                public_key TEXT NOT NULL,
                sign_count INTEGER NOT NULL DEFAULT 0,
                transports_json TEXT NOT NULL DEFAULT '[]',
                created_at REAL NOT NULL,
                last_used_at REAL
            );
            CREATE INDEX IF NOT EXISTS idx_passkeys_user ON passkeys(username);
            CREATE TABLE IF NOT EXISTS schedules (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                cron_expr TEXT NOT NULL,
                prompt TEXT NOT NULL,
                workspace TEXT NOT NULL DEFAULT '',
                backend TEXT NOT NULL DEFAULT 'strata',
                persona_id TEXT NOT NULL DEFAULT 'homelab-ops',
                enabled INTEGER NOT NULL DEFAULT 1,
                last_run_at REAL,
                last_status TEXT NOT NULL DEFAULT '',
                last_output TEXT NOT NULL DEFAULT '',
                last_conversation_id TEXT,
                next_run_at REAL,
                created_at REAL NOT NULL,
                workflow_id TEXT NOT NULL DEFAULT '',
                steps_json TEXT NOT NULL DEFAULT '[]'
            );
            CREATE TABLE IF NOT EXISTS agent_resume_notes (
                conversation_id TEXT PRIMARY KEY,
                note TEXT NOT NULL,
                updated_at REAL NOT NULL,
                FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS plan_steps (
                conversation_id TEXT PRIMARY KEY,
                steps_json TEXT NOT NULL DEFAULT '[]',
                updated_at REAL NOT NULL,
                FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS workflows (
                id TEXT PRIMARY KEY,
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                title TEXT NOT NULL DEFAULT '',
                spec_json TEXT NOT NULL DEFAULT '[]',
                status TEXT NOT NULL DEFAULT 'running',
                created_at REAL NOT NULL,
                finished_at REAL,
                FOREIGN KEY (parent_conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_workflows_parent ON workflows(parent_conversation_id, created_at);
            CREATE TABLE IF NOT EXISTS workflow_steps (
                id TEXT PRIMARY KEY,
                workflow_id TEXT NOT NULL,
                step_no INTEGER NOT NULL,
                title TEXT NOT NULL DEFAULT '',
                prompt TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                result TEXT NOT NULL DEFAULT '',
                error TEXT NOT NULL DEFAULT '',
                log TEXT NOT NULL DEFAULT '',
                run_id TEXT NOT NULL DEFAULT '',
                child_conversation_id TEXT NOT NULL DEFAULT '',
                attempt INTEGER NOT NULL DEFAULT 0,
                tokens INTEGER NOT NULL DEFAULT 0,
                steer_text TEXT NOT NULL DEFAULT '',
                level INTEGER NOT NULL DEFAULT 0,
                depends_on_json TEXT NOT NULL DEFAULT '[]',
                use_subagent INTEGER NOT NULL DEFAULT 0,
                exec_mode TEXT NOT NULL DEFAULT 'auto',
                on_error TEXT NOT NULL DEFAULT 'stop',
                max_retries INTEGER NOT NULL DEFAULT 0,
                started_at REAL,
                finished_at REAL,
                UNIQUE(workflow_id, step_no),
                FOREIGN KEY (workflow_id) REFERENCES workflows(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_workflow_steps_wf ON workflow_steps(workflow_id, step_no);
            CREATE TABLE IF NOT EXISTS workflow_templates (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                steps_json TEXT NOT NULL DEFAULT '[]',
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL
            );
            CREATE TABLE IF NOT EXISTS schedule_runs (
                id TEXT PRIMARY KEY,
                schedule_id TEXT NOT NULL,
                schedule_name TEXT NOT NULL DEFAULT '',
                conversation_id TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'running',
                started_at REAL NOT NULL,
                finished_at REAL,
                summary TEXT NOT NULL DEFAULT '',
                output TEXT NOT NULL DEFAULT '',
                FOREIGN KEY (schedule_id) REFERENCES schedules(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_schedule_runs_sched ON schedule_runs(schedule_id, started_at DESC);
            CREATE INDEX IF NOT EXISTS idx_schedule_runs_started ON schedule_runs(started_at DESC);
            CREATE TABLE IF NOT EXISTS subagent_runs (
                id TEXT PRIMARY KEY,
                parent_conversation_id TEXT NOT NULL,
                child_conversation_id TEXT NOT NULL DEFAULT '',
                title TEXT NOT NULL DEFAULT '',
                prompt TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'running',
                result TEXT NOT NULL DEFAULT '',
                error TEXT NOT NULL DEFAULT '',
                created_at REAL NOT NULL,
                finished_at REAL,
                FOREIGN KEY (parent_conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_subagent_runs_parent ON subagent_runs(parent_conversation_id, created_at);
            "#,
        )?;

        ensure_column(
            &conn,
            "subagent_runs",
            "child_conversation_id",
            "TEXT NOT NULL DEFAULT ''",
        );
        ensure_column(
            &conn,
            "subagent_runs",
            "batch_id",
            "TEXT NOT NULL DEFAULT ''",
        );
        ensure_column(&conn, "subagent_runs", "stage", "TEXT NOT NULL DEFAULT ''");
        ensure_column(
            &conn,
            "subagent_runs",
            "messages_json",
            "TEXT NOT NULL DEFAULT '[]'",
        );
        ensure_column(
            &conn,
            "subagent_runs",
            "tokens",
            "INTEGER NOT NULL DEFAULT 0",
        );
        ensure_column(&conn, "subagent_runs", "role", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "subagent_runs", "model", "TEXT NOT NULL DEFAULT ''");
        ensure_column(
            &conn,
            "subagent_runs",
            "workspace",
            "TEXT NOT NULL DEFAULT ''",
        );
        ensure_column(
            &conn,
            "subagent_runs",
            "source",
            "TEXT NOT NULL DEFAULT 'orchestrator'",
        );
        ensure_column(
            &conn,
            "subagent_runs",
            "read_only",
            "INTEGER NOT NULL DEFAULT 0",
        );
        ensure_column(&conn, "workflow_steps", "role", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "workflow_steps", "model", "TEXT NOT NULL DEFAULT ''");
        ensure_column(
            &conn,
            "workflow_steps",
            "workspace",
            "TEXT NOT NULL DEFAULT ''",
        );
        ensure_column(
            &conn,
            "workflow_steps",
            "read_only",
            "INTEGER NOT NULL DEFAULT 0",
        );
        ensure_column(
            &conn,
            "workflow_steps",
            "conversation",
            "TEXT NOT NULL DEFAULT 'self'",
        );

        ensure_column(
            &conn,
            "conversations",
            "mcp_servers_json",
            "TEXT NOT NULL DEFAULT '[]'",
        );
        ensure_column(
            &conn,
            "conversations",
            "backend",
            "TEXT NOT NULL DEFAULT 'strata'",
        );
        ensure_column(
            &conn,
            "conversations",
            "persona_id",
            "TEXT NOT NULL DEFAULT 'default'",
        );
        ensure_column(
            &conn,
            "conversations",
            "pinned",
            "INTEGER NOT NULL DEFAULT 0",
        );
        ensure_column(
            &conn,
            "conversations",
            "allow_outside_reads",
            "INTEGER NOT NULL DEFAULT 1",
        );
        ensure_column(
            &conn,
            "conversations",
            "review_file_edits",
            "INTEGER NOT NULL DEFAULT 1",
        );
        ensure_column(
            &conn,
            "conversations",
            "summary",
            "TEXT NOT NULL DEFAULT ''",
        );
        ensure_column(
            &conn,
            "conversations",
            "summary_updated_at",
            "REAL NOT NULL DEFAULT 0",
        );
        ensure_column(
            &conn,
            "conversations",
            "reasoning_level",
            "TEXT NOT NULL DEFAULT 'medium'",
        );
        ensure_column(
            &conn,
            "conversations",
            "context_used",
            "INTEGER NOT NULL DEFAULT 0",
        );
        ensure_column(
            &conn,
            "conversations",
            "owner_username",
            "TEXT NOT NULL DEFAULT ''",
        );

        ensure_column(
            &conn,
            "messages",
            "usage_json",
            "TEXT NOT NULL DEFAULT '{}'",
        );
        ensure_column(
            &conn,
            "messages",
            "segments_json",
            "TEXT NOT NULL DEFAULT '[]'",
        );
        ensure_column(&conn, "messages", "hidden", "INTEGER NOT NULL DEFAULT 0");

        use rusqlite::OptionalExtension;
        let migrated: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params!["allow_all_tools_default_migrated"],
                |r| r.get(0),
            )
            .optional()?;
        if migrated.is_none() {
            let mut conn_guard = conn;
            let tx = conn_guard.transaction()?;
            tx.execute(
                "UPDATE conversations SET allow_all_tools = 0 WHERE allow_all_tools = 1",
                [],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                params!["allow_all_tools_default_migrated", "true"],
            )?;
            tx.commit()?;
            return self.init_schema_tail(&mut conn_guard);
        }
        let mut conn_guard = conn;
        self.init_schema_tail(&mut conn_guard)
    }

    fn init_schema_tail(&self, conn: &mut Connection) -> Result<()> {
        use rusqlite::OptionalExtension;
        ensure_column(conn, "schedules", "workflow_id", "TEXT NOT NULL DEFAULT ''");
        ensure_column(
            conn,
            "schedules",
            "steps_json",
            "TEXT NOT NULL DEFAULT '[]'",
        );

        // Migrate legacy tables missing ON DELETE CASCADE foreign keys safely,
        // pruning orphan rows before rebuilding inside a transaction.
        self.ensure_table_fk(
            conn,
            "agent_resume_notes",
            "conversation_id",
            "conversations",
            r#"CREATE TABLE agent_resume_notes__fk_new (
                conversation_id TEXT PRIMARY KEY,
                note TEXT NOT NULL,
                updated_at REAL NOT NULL,
                FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
            )"#,
            "conversation_id, note, updated_at",
            &[],
        );
        self.ensure_table_fk(
            conn,
            "plan_steps",
            "conversation_id",
            "conversations",
            r#"CREATE TABLE plan_steps__fk_new (
                conversation_id TEXT PRIMARY KEY,
                steps_json TEXT NOT NULL DEFAULT '[]',
                updated_at REAL NOT NULL,
                FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
            )"#,
            "conversation_id, steps_json, updated_at",
            &[],
        );
        self.ensure_table_fk(
            conn,
            "workflow_steps",
            "workflow_id",
            "workflows",
            r#"CREATE TABLE workflow_steps__fk_new (
                id TEXT PRIMARY KEY,
                workflow_id TEXT NOT NULL,
                step_no INTEGER NOT NULL,
                title TEXT NOT NULL DEFAULT '',
                prompt TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                result TEXT NOT NULL DEFAULT '',
                error TEXT NOT NULL DEFAULT '',
                log TEXT NOT NULL DEFAULT '',
                run_id TEXT NOT NULL DEFAULT '',
                child_conversation_id TEXT NOT NULL DEFAULT '',
                attempt INTEGER NOT NULL DEFAULT 0,
                tokens INTEGER NOT NULL DEFAULT 0,
                steer_text TEXT NOT NULL DEFAULT '',
                level INTEGER NOT NULL DEFAULT 0,
                depends_on_json TEXT NOT NULL DEFAULT '[]',
                use_subagent INTEGER NOT NULL DEFAULT 0,
                exec_mode TEXT NOT NULL DEFAULT 'auto',
                on_error TEXT NOT NULL DEFAULT 'stop',
                max_retries INTEGER NOT NULL DEFAULT 0,
                started_at REAL,
                finished_at REAL,
                role TEXT NOT NULL DEFAULT '',
                model TEXT NOT NULL DEFAULT '',
                workspace TEXT NOT NULL DEFAULT '',
                read_only INTEGER NOT NULL DEFAULT 0,
                conversation TEXT NOT NULL DEFAULT 'self',
                UNIQUE(workflow_id, step_no),
                FOREIGN KEY (workflow_id) REFERENCES workflows(id) ON DELETE CASCADE
            )"#,
            "id, workflow_id, step_no, title, prompt, status, result, error, log, run_id, child_conversation_id, attempt, tokens, steer_text, level, depends_on_json, use_subagent, exec_mode, on_error, max_retries, started_at, finished_at, role, model, workspace, read_only, conversation",
            &["CREATE INDEX IF NOT EXISTS idx_workflow_steps_wf ON workflow_steps(workflow_id, step_no)"],
        );
        self.ensure_table_fk(
            conn,
            "schedule_runs",
            "schedule_id",
            "schedules",
            r#"CREATE TABLE schedule_runs__fk_new (
                id TEXT PRIMARY KEY,
                schedule_id TEXT NOT NULL,
                schedule_name TEXT NOT NULL DEFAULT '',
                conversation_id TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'running',
                started_at REAL NOT NULL,
                finished_at REAL,
                summary TEXT NOT NULL DEFAULT '',
                output TEXT NOT NULL DEFAULT '',
                FOREIGN KEY (schedule_id) REFERENCES schedules(id) ON DELETE CASCADE
            )"#,
            "id, schedule_id, schedule_name, conversation_id, status, started_at, finished_at, summary, output",
            &[
                "CREATE INDEX IF NOT EXISTS idx_schedule_runs_sched ON schedule_runs(schedule_id, started_at DESC)",
                "CREATE INDEX IF NOT EXISTS idx_schedule_runs_started ON schedule_runs(started_at DESC)",
            ],
        );

        // v5.5.9: neutralize the machine-specific default workspace baked into
        // old schema DDL — gated behind a one-time settings key so intentional
        // operator workspaces under /home/... are preserved after first run.
        let ws_migrated: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params!["schedules_legacy_home_workspace_migrated"],
                |r| r.get(0),
            )
            .optional()?;
        if ws_migrated.is_none() {
            let tx = conn.transaction()?;
            tx.execute(
                "UPDATE schedules SET workspace = '' WHERE workspace LIKE '/home/%'",
                [],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                params!["schedules_legacy_home_workspace_migrated", "true"],
            )?;
            tx.commit()?;
        }

        conn.execute_batch(
            r#"
            CREATE INDEX IF NOT EXISTS idx_workflows_status_created ON workflows(status, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_subagent_runs_child ON subagent_runs(child_conversation_id);
            CREATE INDEX IF NOT EXISTS idx_subagent_runs_batch ON subagent_runs(batch_id);
            CREATE INDEX IF NOT EXISTS idx_subagent_runs_status ON subagent_runs(status);
            CREATE INDEX IF NOT EXISTS idx_conversations_pinned_updated ON conversations(pinned, updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_conversations_owner_pinned_updated ON conversations(owner_username, pinned DESC, updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_messages_streaming ON messages(status) WHERE status = 'streaming';
            CREATE INDEX IF NOT EXISTS idx_messages_conv_visible_created ON messages(conversation_id, created_at DESC) WHERE hidden = 0;
            CREATE INDEX IF NOT EXISTS idx_sessions_expires ON sessions(expires_at);
            CREATE INDEX IF NOT EXISTS idx_sessions_active_partial ON sessions(id, username, expires_at) WHERE revoked = 0;
            CREATE INDEX IF NOT EXISTS idx_schedules_enabled_next ON schedules(enabled, next_run_at) WHERE enabled = 1;
            CREATE INDEX IF NOT EXISTS idx_subagent_runs_active ON subagent_runs(parent_conversation_id, status) WHERE status IN ('queued', 'running');
            CREATE INDEX IF NOT EXISTS idx_workflows_running ON workflows(status) WHERE status = 'running';
            CREATE INDEX IF NOT EXISTS idx_artifacts_created ON artifacts(created_at DESC);
            "#,
        )?;

        let now = now_ts();
        for (pid, pname, pinstr) in BUILTIN_PERSONAS {
            conn.execute(
                "INSERT OR IGNORE INTO personas (id, name, instructions, is_builtin, created_at) VALUES (?1, ?2, ?3, 1, ?4)",
                params![pid, pname, pinstr, now],
            )?;
        }
        for (tid, tname, tprompt) in BUILTIN_TEMPLATES {
            conn.execute(
                "INSERT OR IGNORE INTO templates (id, name, prompt, is_builtin, created_at) VALUES (?1, ?2, ?3, 1, ?4)",
                params![tid, tname, tprompt, now],
            )?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_table_fk(
        &self,
        conn: &mut Connection,
        table: &str,
        fk_col: &str,
        parent_table: &str,
        create_new_sql: &str,
        cols: &str,
        indexes_sql: &[&str],
    ) {
        let has_fk = conn
            .prepare(&format!("PRAGMA foreign_key_list({table})"))
            .and_then(|mut stmt| {
                let rows = stmt.query_map([], |r| r.get::<_, String>(2))?;
                Ok(rows.flatten().any(|t| t == parent_table))
            })
            .unwrap_or(false);
        if has_fk {
            return;
        }
        let _ = conn.execute_batch("PRAGMA foreign_keys = OFF;");
        let tmp_name = format!("{table}__fk_new");
        let res = (|| -> rusqlite::Result<()> {
            let tx = conn.transaction()?;
            tx.execute_batch(&format!("DROP TABLE IF EXISTS {tmp_name};"))?;
            tx.execute_batch(create_new_sql)?;
            tx.execute_batch(&format!(
                "INSERT INTO {tmp_name} ({cols})
                 SELECT {cols} FROM {table}
                 WHERE {fk_col} IN (SELECT id FROM {parent_table});"
            ))?;
            tx.execute_batch(&format!(
                "DROP TABLE {table}; ALTER TABLE {tmp_name} RENAME TO {table};"
            ))?;
            for idx_sql in indexes_sql {
                tx.execute_batch(idx_sql)?;
            }
            tx.commit()
        })();
        let _ = conn.execute_batch("PRAGMA foreign_keys = ON;");
        if let Err(e) = res {
            tracing::warn!(table, error = %e, "failed migrating table to add foreign key constraint");
        }
    }
}
