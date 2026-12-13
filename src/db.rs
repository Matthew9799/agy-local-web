use anyhow::Result;
use rusqlite::{params, types::ValueRef, Connection, Row};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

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

pub fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn hex12() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

pub fn hex10() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..10].to_string()
}

pub fn hex8() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_string()
}

fn sanitize_reasoning_level(val: Option<&str>) -> String {
    let raw = val.unwrap_or("medium").trim().to_lowercase();
    let norm = if raw == "minimal" { "low" } else { raw.as_str() };
    if norm.is_empty() || norm.len() > 24 || !norm.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return "medium".to_string();
    }
    norm.to_string()
}

fn ensure_column(conn: &Connection, table: &str, column: &str, ddl: &str) {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({})", table)) else {
        return;
    };
    let exists = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .ok()
        .map(|rows| rows.flatten().any(|c| c == column))
        .unwrap_or(false);
    if !exists {
        let _ = conn.execute(&format!("ALTER TABLE {} ADD COLUMN {} {}", table, column, ddl), []);
    }
}

fn col_to_json(row: &Row<'_>, idx: usize) -> Value {
    match row.get_ref(idx) {
        Ok(ValueRef::Null) => Value::Null,
        Ok(ValueRef::Integer(i)) => json!(i),
        Ok(ValueRef::Real(f)) => json!(f),
        Ok(ValueRef::Text(b)) => json!(String::from_utf8_lossy(b).to_string()),
        Ok(ValueRef::Blob(b)) => json!(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b)),
        Err(_) => Value::Null,
    }
}

fn row_to_map(row: &Row<'_>) -> rusqlite::Result<serde_json::Map<String, Value>> {
    let mut map = serde_json::Map::new();
    let count = row.as_ref().column_count();
    for i in 0..count {
        if let Ok(name) = row.as_ref().column_name(i) {
            map.insert(name.to_string(), col_to_json(row, i));
        }
    }
    Ok(map)
}

fn row_to_conv(row: &Row<'_>) -> rusqlite::Result<Value> {
    let mut map = row_to_map(row)?;
    let as_bool = |m: &serde_json::Map<String, Value>, k: &str, def: bool| -> bool {
        m.get(k)
            .and_then(|v| v.as_i64().map(|n| n != 0).or_else(|| v.as_bool()))
            .unwrap_or(def)
    };
    map.insert("lightweight".to_string(), json!(as_bool(&map, "lightweight", true)));
    map.insert("allow_all_tools".to_string(), json!(as_bool(&map, "allow_all_tools", false)));
    map.insert("allow_outside_reads".to_string(), json!(as_bool(&map, "allow_outside_reads", true)));
    map.insert("review_file_edits".to_string(), json!(as_bool(&map, "review_file_edits", true)));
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
    map.insert("mcp_servers".to_string(), if mcp_val.is_array() { mcp_val } else { json!([]) });
    Ok(Value::Object(map))
}

fn row_to_msg(row: &Row<'_>) -> rusqlite::Result<Value> {
    let mut map = row_to_map(row)?;
    let tools_raw = map.remove("tools_json").and_then(|v| v.as_str().map(String::from)).unwrap_or_else(|| "[]".to_string());
    let usage_raw = map.remove("usage_json").and_then(|v| v.as_str().map(String::from)).unwrap_or_else(|| "{}".to_string());
    let seg_raw = map.remove("segments_json").and_then(|v| v.as_str().map(String::from)).unwrap_or_else(|| "[]".to_string());
    map.insert("tools".to_string(), serde_json::from_str(&tools_raw).unwrap_or_else(|_| json!([])));
    map.insert("usage".to_string(), serde_json::from_str(&usage_raw).unwrap_or_else(|_| json!({})));
    map.insert("segments".to_string(), serde_json::from_str(&seg_raw).unwrap_or_else(|_| json!([])));
    Ok(Value::Object(map))
}

fn row_to_persona(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(Value::Object(row_to_map(row)?))
}

fn row_to_passkey(row: &Row<'_>) -> rusqlite::Result<Value> {
    let mut map = row_to_map(row)?;
    let raw = map.remove("transports_json").and_then(|v| v.as_str().map(String::from)).unwrap_or_else(|| "[]".to_string());
    map.insert("transports".to_string(), serde_json::from_str(&raw).unwrap_or_else(|_| json!([])));
    Ok(Value::Object(map))
}

pub struct Database {
    conn: Mutex<Connection>,
    db_path: PathBuf,
    db_dir: PathBuf,
    session_cache: Mutex<HashMap<String, (Instant, Option<Value>)>>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             PRAGMA cache_size=-1500;
             PRAGMA mmap_size=0;
             PRAGMA wal_autocheckpoint=100;
             PRAGMA temp_store=MEMORY;
             PRAGMA busy_timeout=5000;",
        )?;
        let db = Self {
            conn: Mutex::new(conn),
            db_path: path.to_path_buf(),
            db_dir: path.parent().unwrap_or_else(|| Path::new("/data")).to_path_buf(),
            session_cache: Mutex::new(HashMap::new()),
        };
        db.init_schema()?;
        Ok(db)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn db_dir(&self) -> &Path {
        &self.db_dir
    }

    pub fn checkpoint_wal(&self) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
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
            CREATE TABLE IF NOT EXISTS schedules (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                cron_expr TEXT NOT NULL,
                prompt TEXT NOT NULL,
                workspace TEXT NOT NULL DEFAULT '/home/matt',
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
                updated_at REAL NOT NULL
            );
            CREATE TABLE IF NOT EXISTS plan_steps (
                conversation_id TEXT PRIMARY KEY,
                steps_json TEXT NOT NULL DEFAULT '[]',
                updated_at REAL NOT NULL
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
                UNIQUE(workflow_id, step_no)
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
                output TEXT NOT NULL DEFAULT ''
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

        ensure_column(&conn, "subagent_runs", "child_conversation_id", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "subagent_runs", "batch_id", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "subagent_runs", "stage", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "subagent_runs", "messages_json", "TEXT NOT NULL DEFAULT '[]'");
        ensure_column(&conn, "subagent_runs", "tokens", "INTEGER NOT NULL DEFAULT 0");
        ensure_column(&conn, "subagent_runs", "role", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "subagent_runs", "model", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "subagent_runs", "workspace", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "subagent_runs", "source", "TEXT NOT NULL DEFAULT 'orchestrator'");

        ensure_column(&conn, "conversations", "mcp_servers_json", "TEXT NOT NULL DEFAULT '[]'");
        ensure_column(&conn, "conversations", "backend", "TEXT NOT NULL DEFAULT 'strata'");
        ensure_column(&conn, "conversations", "persona_id", "TEXT NOT NULL DEFAULT 'default'");
        ensure_column(&conn, "conversations", "pinned", "INTEGER NOT NULL DEFAULT 0");
        ensure_column(&conn, "conversations", "allow_outside_reads", "INTEGER NOT NULL DEFAULT 1");
        ensure_column(&conn, "conversations", "review_file_edits", "INTEGER NOT NULL DEFAULT 1");
        ensure_column(&conn, "conversations", "summary", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "conversations", "summary_updated_at", "REAL NOT NULL DEFAULT 0");
        ensure_column(&conn, "conversations", "reasoning_level", "TEXT NOT NULL DEFAULT 'medium'");

        ensure_column(&conn, "messages", "usage_json", "TEXT NOT NULL DEFAULT '{}'");
        ensure_column(&conn, "messages", "segments_json", "TEXT NOT NULL DEFAULT '[]'");
        // v5.1.5: hidden messages are internal bookkeeping rows (currently the
        // LLM-authored push-notification summary). They replay into the LLM
        // context like any other assistant message — so every later request
        // carries the conversation prefix and the engine's KV cache stays warm —
        // but the chat UI never renders them.
        ensure_column(&conn, "messages", "hidden", "INTEGER NOT NULL DEFAULT 0");

        // Audit H1 (v5.1.1): the agent approval gate used to default to "yolo"
        // (allow_all_tools = 1), so every tool executed without human review.
        // The default is now false; migrate existing conversations to the safe
        // default exactly once (guarded by a settings flag so an intentional
        // later opt-in is never overwritten on subsequent boots).
        let migrated: Option<String> = conn.query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params!["allow_all_tools_default_migrated"],
            |r| r.get(0),
        ).ok();
        if migrated.is_none() {
            let _ = conn.execute(
                "UPDATE conversations SET allow_all_tools = 0 WHERE allow_all_tools = 1",
                [],
            );
            let _ = conn.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                params!["allow_all_tools_default_migrated", "true"],
            );
        }

        ensure_column(&conn, "schedules", "workflow_id", "TEXT NOT NULL DEFAULT ''");
        ensure_column(&conn, "schedules", "steps_json", "TEXT NOT NULL DEFAULT '[]'");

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

    pub fn recover_orphaned_state(&self) -> Value {
        let now = now_ts();
        let mut interrupted: Vec<Value> = Vec::new();
        let mut settled_plans: Vec<String> = Vec::new();
        let (c_sub, c_sched, c_sruns, c_msg);
        {
            let conn = self.conn.lock().unwrap();
            let mut streaming_rows = Vec::new();
            if let Ok(mut stmt) = conn.prepare(
                "SELECT id, conversation_id, content, created_at FROM messages WHERE status = 'streaming' ORDER BY created_at ASC",
            ) {
                if let Ok(iter) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, f64>(3)?,
                    ))
                }) {
                    for row in iter.flatten() {
                        streaming_rows.push(row);
                    }
                }
            }
            let mut seen = std::collections::HashSet::new();
            for (mid, cid, content, cts) in streaming_rows {
                if !seen.insert(cid.clone()) {
                    continue;
                }
                let user_prompt: String = conn
                    .query_row(
                        "SELECT content FROM messages WHERE conversation_id = ?1 AND role = 'user' AND created_at <= ?2 ORDER BY created_at DESC LIMIT 1",
                        params![cid, cts],
                        |r| r.get(0),
                    )
                    .unwrap_or_default();
                let partial = content.trim().chars().take(4000).collect::<String>();
                // v5.3.2: settle the conversation's persisted task card. A turn
                // killed mid-flight by a server restart leaves its plan frozen
                // with rows stuck `in_progress`/`pending` forever — the stale
                // card then renders in the chat as if the work were unfinished.
                // Mark any still-open rows `failed` so the frozen card honestly
                // reflects the interruption; the resume note tells the next turn
                // to verify and repair the real state via `update_steps`.
                if let Ok(rows) = self.plan_steps_get_inner(&conn, &cid) {
                    if !rows.is_empty() && rows.iter().any(|s| !crate::tools::is_complete_step_status(s["status"].as_str().unwrap_or(""))) {
                        let settled: Vec<Value> = rows
                            .iter()
                            .map(|s| {
                                let st = s["status"].as_str().unwrap_or("pending");
                                if st == "in_progress" || st == "pending" {
                                    json!({"title": s["title"].as_str().unwrap_or(""), "status": "failed"})
                                } else {
                                    s.clone()
                                }
                            })
                            .collect();
                        let _ = conn.execute(
                            "INSERT INTO plan_steps (conversation_id, steps_json, updated_at) VALUES (?1, ?2, ?3)
                             ON CONFLICT(conversation_id) DO UPDATE SET steps_json = excluded.steps_json, updated_at = excluded.updated_at",
                            params![cid, serde_json::to_string(&settled).unwrap_or_else(|_| "[]".to_string()), now],
                        );
                        settled_plans.push(cid.clone());
                    }
                }
                // Also settle the steps segment frozen into the interrupted
                // message itself, so the chat-history render of that card is
                // honest too (not just the live plan table).
                let _ = self.settle_message_steps_segment(&conn, &mid);
                interrupted.push(json!({
                    "conversation_id": cid,
                    "message_id": mid,
                    "user_prompt": user_prompt.chars().take(4000).collect::<String>(),
                    "partial_content": partial,
                }));
            }
            c_sub = conn
                .execute(
                    "UPDATE subagent_runs SET status = 'error', error = 'Interrupted by server restart', finished_at = ?1 WHERE status = 'running'",
                    params![now],
                )
                .unwrap_or(0);
            c_sched = conn
                .execute("UPDATE schedules SET last_status = 'interrupted' WHERE last_status = 'running'", [])
                .unwrap_or(0);
            c_sruns = conn
                .execute(
                    "UPDATE schedule_runs SET status = 'interrupted', finished_at = ?1 WHERE status = 'running'",
                    params![now],
                )
                .unwrap_or(0);
            c_msg = conn
                .execute("UPDATE messages SET status = 'error' WHERE status = 'streaming'", [])
                .unwrap_or(0);
        }
        for item in &interrupted {
            if let Some(cid) = item["conversation_id"].as_str() {
                let up: String = item["user_prompt"].as_str().unwrap_or("").chars().take(800).collect();
                let pt: String = item["partial_content"].as_str().unwrap_or("").chars().take(1200).collect();
                let existing = self.agent_note_get(cid).and_then(|v| v["note"].as_str().map(String::from)).unwrap_or_default();
                let mut cp = format!(
                    "[Auto-Resume Checkpoint] Previous turn was interrupted by a server restart.\nInterrupted request: {}\n",
                    up
                );
                if !pt.is_empty() {
                    cp.push_str(&format!("Partial output before restart:\n{}\n", pt));
                }
                if settled_plans.iter().any(|c| c == cid) {
                    cp.push_str(
                        "Task-card note: the previous turn's plan card was auto-settled (open rows marked failed) \n\
                         because the restart froze it mid-flight. Verify the ACTUAL state of each stage and repair \n\
                         the card with `update_steps` (done for verified-complete work, failed/skipped for what \n\
                         truly did not finish) before continuing.\n",
                    );
                }
                let merged = if existing.trim().is_empty() {
                    cp.trim().to_string()
                } else {
                    format!("{}\n\n{}", existing.trim(), cp.trim())
                };
                let _ = self.agent_note_set(cid, &merged);
            }
        }
        json!({
            "subagent_runs": c_sub,
            "schedules": c_sched,
            "schedule_runs": c_sruns,
            "messages": c_msg,
            "settled_plans": settled_plans,
            "interrupted_conversations": interrupted,
        })
    }

    /// plan_steps_get without re-locking the connection (internal helper for
    /// recovery paths that already hold the lock).
    fn plan_steps_get_inner(&self, conn: &rusqlite::Connection, cid: &str) -> rusqlite::Result<Vec<Value>> {
        let mut stmt = conn.prepare("SELECT steps_json FROM plan_steps WHERE conversation_id = ?1")?;
        let raw: String = stmt
            .query_row(params![cid], |r| r.get::<_, String>(0))
            .unwrap_or_else(|_| "[]".to_string());
        Ok(serde_json::from_str::<Value>(&raw).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default())
    }

    /// Settle the `steps` segment stored on an interrupted message's
    /// `segments_json` so the frozen card rendered from chat history reflects
    /// the interruption (open rows -> failed) instead of looking like live,
    /// unfinished work. Idempotent: messages without a steps segment are
    /// untouched.
    fn settle_message_steps_segment(&self, conn: &rusqlite::Connection, mid: &str) -> rusqlite::Result<()> {
        let raw: String = conn.query_row(
            "SELECT segments_json FROM messages WHERE id = ?1",
            params![mid],
            |r| r.get::<_, String>(0),
        )?;
        let Ok(Value::Array(mut segs)) = serde_json::from_str::<Value>(&raw) else {
            return Ok(());
        };
        let mut changed = false;
        for seg in segs.iter_mut() {
            if seg.get("type").and_then(|v| v.as_str()) == Some("steps") {
                if let Some(rows) = seg.get_mut("steps").and_then(|v| v.as_array_mut()) {
                    for row in rows.iter_mut() {
                        let st = row.get("status").and_then(|v| v.as_str()).unwrap_or("pending");
                        if st == "in_progress" || st == "pending" {
                            row["status"] = json!("failed");
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed {
            conn.execute(
                "UPDATE messages SET segments_json = ?1 WHERE id = ?2",
                params![serde_json::to_string(&segs).unwrap_or_else(|_| "[]".to_string()), mid],
            )?;
        }
        Ok(())
    }

    // ---------- Settings ----------
    pub fn get_setting(&self, key: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        let raw: String = conn
            .query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| r.get(0))
            .ok()?;
        serde_json::from_str(&raw).ok().or(Some(Value::String(raw)))
    }

    pub fn set_setting(&self, key: &str, value: &Value) -> Result<()> {
        let serialized = serde_json::to_string(value)?;
        {
            let conn = self.conn.lock().unwrap();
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
            let conn = self.conn.lock().unwrap();
            conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?;
        }
        if key == "llm_connection" {
            crate::config::invalidate_config_cache();
        }
        Ok(())
    }

    // ---------- Sessions ----------
    pub fn invalidate_session_cache(&self, session_id: Option<&str>) {
        let mut cache = self.session_cache.lock().unwrap();
        match session_id {
            Some(sid) => {
                cache.remove(sid);
            }
            None => cache.clear(),
        }
    }

    pub fn create_session(&self, sid: &str, username: &str, ip: &str, ua: &str, expires_at: f64) -> Result<()> {
        let now = now_ts();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions (id, username, ip, user_agent, created_at, last_seen, expires_at, revoked) VALUES (?1,?2,?3,?4,?5,?6,?7,0)",
            params![sid, username, ip, &ua.chars().take(240).collect::<String>(), now, now, expires_at],
        )?;
        Ok(())
    }

    pub fn touch_session(&self, sid: &str) -> Option<Value> {
        let now = now_ts();
        {
            let mut cache = self.session_cache.lock().unwrap();
            if let Some((cached_at, val_opt)) = cache.get(sid) {
                if cached_at.elapsed().as_secs_f64() < 30.0 {
                    if let Some(ref val) = val_opt {
                        if val["expires_at"].as_f64().unwrap_or(0.0) < now {
                            cache.remove(sid);
                        } else {
                            return Some(val.clone());
                        }
                    } else {
                        return None;
                    }
                }
            }
        }
        let val = {
            let conn = self.conn.lock().unwrap();
            let row = conn
                .query_row("SELECT * FROM sessions WHERE id = ?1", params![sid], row_to_map)
                .ok()?;
            let v = Value::Object(row);
            let revoked = v["revoked"].as_i64().unwrap_or(0) != 0;
            let exp = v["expires_at"].as_f64().unwrap_or(0.0);
            if revoked || exp < now {
                drop(conn);
                let mut cache = self.session_cache.lock().unwrap();
                cache.insert(sid.to_string(), (Instant::now(), None));
                return None;
            }
            let _ = conn.execute("UPDATE sessions SET last_seen = ?1 WHERE id = ?2", params![now, sid]);
            v
        };
        self.session_cache.lock().unwrap().insert(sid.to_string(), (Instant::now(), Some(val.clone())));
        Some(val)
    }

    pub fn list_sessions(&self, username: &str) -> Vec<Value> {
        let now = now_ts();
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare(
            "SELECT id, username, ip, user_agent, created_at, last_seen, expires_at FROM sessions WHERE username = ?1 AND revoked = 0 AND expires_at > ?2 ORDER BY last_seen DESC",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![username, now], row_to_persona)
            .ok()
            .map(|r| r.flatten().collect())
            .unwrap_or_default()
    }

    pub fn revoke_session(&self, sid: &str) -> bool {
        let changed = {
            let conn = self.conn.lock().unwrap();
            conn.execute("UPDATE sessions SET revoked = 1 WHERE id = ?1", params![sid]).unwrap_or(0)
        };
        self.invalidate_session_cache(Some(sid));
        changed > 0
    }

    pub fn revoke_other_sessions(&self, username: &str, keep_sid: &str) -> usize {
        let changed = {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "UPDATE sessions SET revoked = 1 WHERE username = ?1 AND id != ?2 AND revoked = 0",
                params![username, keep_sid],
            )
            .unwrap_or(0)
        };
        self.invalidate_session_cache(None);
        changed
    }

    pub fn prune_expired_sessions(&self) {
        let now = now_ts();
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM sessions WHERE expires_at < ?1 OR revoked = 1", params![now - 86400.0]);
    }

    /// v5.3.7: the session cache previously only lost entries on revoke; expired
    /// and stale entries lingered for the process lifetime. Drop entries older
    /// than 1h (cache TTL for a hit is 30s, so nothing live is affected).
    pub fn prune_session_cache(&self) {
        let mut cache = self.session_cache.lock().unwrap();
        cache.retain(|_, (ts, _)| ts.elapsed().as_secs_f64() < 3600.0);
    }

    // ---------- Personas, Templates, Artifacts ----------
    pub fn list_personas(&self) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare("SELECT * FROM personas ORDER BY is_builtin DESC, created_at ASC") else {
            return Vec::new();
        };
        stmt.query_map([], row_to_persona).ok().map(|r| r.flatten().collect()).unwrap_or_default()
    }

    pub fn get_persona(&self, pid: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT * FROM personas WHERE id = ?1", params![pid], row_to_persona).ok()
    }

    pub fn create_persona(&self, name: &str, instructions: &str) -> Result<Value> {
        let pid = hex10();
        let now = now_ts();
        {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO personas (id, name, instructions, is_builtin, created_at) VALUES (?1, ?2, ?3, 0, ?4)",
                params![pid, name.trim(), instructions.trim(), now],
            )?;
        }
        Ok(self.get_persona(&pid).unwrap_or_else(|| json!({"id": pid})))
    }

    pub fn delete_persona(&self, pid: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM personas WHERE id = ?1 AND is_builtin = 0", params![pid]).unwrap_or(0) > 0
    }

    pub fn list_templates(&self) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare("SELECT * FROM templates ORDER BY is_builtin DESC, created_at ASC") else {
            return Vec::new();
        };
        stmt.query_map([], row_to_persona).ok().map(|r| r.flatten().collect()).unwrap_or_default()
    }

    pub fn create_template(&self, name: &str, prompt: &str) -> Result<Value> {
        let tid = hex10();
        let now = now_ts();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO templates (id, name, prompt, is_builtin, created_at) VALUES (?1, ?2, ?3, 0, ?4)",
            params![tid, name.trim(), prompt.trim(), now],
        )?;
        conn.query_row("SELECT * FROM templates WHERE id = ?1", params![tid], row_to_persona)
            .map_err(Into::into)
    }

    pub fn delete_template(&self, tid: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM templates WHERE id = ?1 AND is_builtin = 0", params![tid]).unwrap_or(0) > 0
    }

    pub fn list_artifacts(&self, conversation_id: Option<&str>) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        if let Some(cid) = conversation_id {
            let Ok(mut stmt) = conn.prepare("SELECT * FROM artifacts WHERE conversation_id = ?1 ORDER BY created_at DESC LIMIT 100") else {
                return Vec::new();
            };
            stmt.query_map(params![cid], row_to_persona).ok().map(|r| r.flatten().collect()).unwrap_or_default()
        } else {
            let Ok(mut stmt) = conn.prepare("SELECT * FROM artifacts ORDER BY created_at DESC LIMIT 100") else {
                return Vec::new();
            };
            stmt.query_map([], row_to_persona).ok().map(|r| r.flatten().collect()).unwrap_or_default()
        }
    }

    pub fn create_artifact(&self, cid: &str, title: &str, content: &str, kind: &str) -> Result<Value> {
        let aid = hex12();
        let now = now_ts();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO artifacts (id, conversation_id, title, kind, content, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![aid, cid, &title.trim().chars().take(120).collect::<String>(), kind, content, now],
        )?;
        conn.query_row("SELECT * FROM artifacts WHERE id = ?1", params![aid], row_to_persona)
            .map_err(Into::into)
    }

    pub fn delete_artifact(&self, aid: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM artifacts WHERE id = ?1", params![aid]).unwrap_or(0) > 0
    }

    // ---------- Conversations & Messages ----------
    #[allow(clippy::too_many_arguments)]
    pub fn create_conversation(
        &self,
        title: &str,
        workspace: &str,
        proxy_mode: &str,
        backend: &str,
        model: &str,
        persona_id: &str,
        lightweight: bool,
        allow_all_tools: bool,
        allow_outside_reads: bool,
        review_file_edits: bool,
        mcp_servers: &[String],
        reasoning_level: &str,
    ) -> Result<Value> {
        let cid = hex12();
        let now = now_ts();
        let mcp_json = serde_json::to_string(mcp_servers)?;
        let clean_rl = sanitize_reasoning_level(Some(reasoning_level));
        {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO conversations (id, title, workspace, proxy_mode, backend, model, persona_id, lightweight, allow_all_tools, allow_outside_reads, review_file_edits, mcp_servers_json, reasoning_level, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    cid,
                    title,
                    workspace,
                    proxy_mode,
                    backend,
                    model,
                    persona_id,
                    lightweight as i64,
                    allow_all_tools as i64,
                    allow_outside_reads as i64,
                    review_file_edits as i64,
                    mcp_json,
                    clean_rl,
                    now,
                    now
                ],
            )?;
        }
        Ok(self.get_conversation(&cid).unwrap())
    }

    pub fn get_conversation(&self, cid: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT * FROM conversations WHERE id = ?1", params![cid], row_to_conv).ok()
    }

    pub fn list_conversations(&self, query: &str) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let q = query.trim();
        let sql = if q.is_empty() {
            "SELECT * FROM conversations ORDER BY pinned DESC, updated_at DESC".to_string()
        } else {
            "SELECT DISTINCT c.* FROM conversations c LEFT JOIN messages m ON m.conversation_id = c.id
             WHERE c.title LIKE ?1 OR c.workspace LIKE ?1 OR m.content LIKE ?1
             ORDER BY c.pinned DESC, c.updated_at DESC".to_string()
        };
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return Vec::new();
        };
        let rows = if q.is_empty() {
            stmt.query_map([], row_to_conv)
        } else {
            let like = format!("%{}%", q);
            stmt.query_map(params![like], row_to_conv)
        };
        rows.ok().map(|r| r.flatten().collect()).unwrap_or_default()
    }

    pub fn update_conversation_fields(&self, cid: &str, updates: &serde_json::Map<String, Value>) -> Option<Value> {
        let mut set_parts = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        let summary_only = updates.len() == 1 && updates.contains_key("summary");

        let push_str = |k: &str, v: &Value, sp: &mut Vec<String>, vv: &mut Vec<rusqlite::types::Value>| {
            if let Some(s) = v.as_str() {
                sp.push(format!("{} = ?", k));
                vv.push(rusqlite::types::Value::Text(s.to_string()));
            }
        };
        let push_bool = |k: &str, v: &Value, sp: &mut Vec<String>, vv: &mut Vec<rusqlite::types::Value>| {
            if let Some(b) = v.as_bool() {
                sp.push(format!("{} = ?", k));
                vv.push(rusqlite::types::Value::Integer(b as i64));
            }
        };

        for (k, v) in updates {
            match k.as_str() {
                "title" | "workspace" | "proxy_mode" | "backend" | "model" | "persona_id" | "sdk_conversation_id" | "summary" => {
                    push_str(k, v, &mut set_parts, &mut vals);
                }
                "reasoning_level" => {
                    let s = sanitize_reasoning_level(v.as_str());
                    set_parts.push("reasoning_level = ?".to_string());
                    vals.push(rusqlite::types::Value::Text(s));
                }
                "lightweight" | "allow_all_tools" | "allow_outside_reads" | "review_file_edits" | "pinned" => {
                    push_bool(k, v, &mut set_parts, &mut vals);
                }
                "mcp_servers" => {
                    let js = serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string());
                    set_parts.push("mcp_servers_json = ?".to_string());
                    vals.push(rusqlite::types::Value::Text(js));
                }
                _ => {}
            }
        }
        if set_parts.is_empty() {
            return self.get_conversation(cid);
        }
        let now = now_ts();
        if summary_only {
            set_parts.push("summary_updated_at = ?".to_string());
            vals.push(rusqlite::types::Value::Real(now));
        } else {
            set_parts.push("updated_at = ?".to_string());
            vals.push(rusqlite::types::Value::Real(now));
        }
        vals.push(rusqlite::types::Value::Text(cid.to_string()));
        let sql = format!("UPDATE conversations SET {} WHERE id = ?", set_parts.join(", "));
        {
            let conn = self.conn.lock().unwrap();
            let _ = conn.execute(&sql, rusqlite::params_from_iter(vals));
        }
        self.get_conversation(cid)
    }

    pub fn delete_conversation(&self, cid: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        let count = conn.execute("DELETE FROM conversations WHERE id = ?1", params![cid]).unwrap_or(0);
        let _ = conn.execute("DELETE FROM agent_resume_notes WHERE conversation_id = ?1", params![cid]);
        let _ = conn.execute("DELETE FROM plan_steps WHERE conversation_id = ?1", params![cid]);
        let _ = conn.execute("DELETE FROM settings WHERE key = ?1", params![format!("compaction_anchor:{}", cid)]);
        let _ = conn.execute("DELETE FROM settings WHERE key = ?1", params![format!("live_transcript:{}", cid)]);
        count > 0
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_message(
        &self,
        cid: &str,
        role: &str,
        content: &str,
        thoughts: &str,
        tools: &Value,
        usage: &Value,
        segments: &Value,
        status: &str,
    ) -> Result<Value> {
        self.add_message_with_flags(cid, role, content, thoughts, tools, usage, segments, status, false)
    }

    /// v5.1.5: variant with the `hidden` flag. Hidden messages are internal
    /// bookkeeping rows (currently: the LLM-generated push-notification summary)
    /// that replay into the LLM context like any other assistant message — so the
    /// summary request carries the conversation prefix and the KV cache stays
    /// warm — but the chat UI never renders them.
    #[allow(clippy::too_many_arguments)]
    pub fn add_message_with_flags(
        &self,
        cid: &str,
        role: &str,
        content: &str,
        thoughts: &str,
        tools: &Value,
        usage: &Value,
        segments: &Value,
        status: &str,
        hidden: bool,
    ) -> Result<Value> {
        let mid = hex12();
        let now = now_ts();
        let tj = serde_json::to_string(tools)?;
        let uj = serde_json::to_string(usage)?;
        let sj = serde_json::to_string(segments)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO messages (id, conversation_id, role, content, thoughts, tools_json, usage_json, segments_json, hidden, status, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![mid, cid, role, content, thoughts, tj, uj, sj, hidden as i64, status, now],
        )?;
        conn.execute("UPDATE conversations SET updated_at = ?1 WHERE id = ?2", params![now, cid])?;
        conn.query_row("SELECT * FROM messages WHERE id = ?1", params![mid], row_to_msg)
            .map_err(Into::into)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_message(
        &self,
        mid: &str,
        content: Option<&str>,
        thoughts: Option<&str>,
        tools: Option<&Value>,
        usage: Option<&Value>,
        segments: Option<&Value>,
        status: Option<&str>,
    ) -> Result<()> {
        let mut set_parts = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(c) = content {
            set_parts.push("content = ?".to_string());
            vals.push(rusqlite::types::Value::Text(c.to_string()));
        }
        if let Some(t) = thoughts {
            set_parts.push("thoughts = ?".to_string());
            vals.push(rusqlite::types::Value::Text(t.to_string()));
        }
        if let Some(t) = tools {
            set_parts.push("tools_json = ?".to_string());
            vals.push(rusqlite::types::Value::Text(serde_json::to_string(t)?));
        }
        if let Some(u) = usage {
            set_parts.push("usage_json = ?".to_string());
            vals.push(rusqlite::types::Value::Text(serde_json::to_string(u)?));
        }
        if let Some(s) = segments {
            set_parts.push("segments_json = ?".to_string());
            vals.push(rusqlite::types::Value::Text(serde_json::to_string(s)?));
        }
        if let Some(st) = status {
            set_parts.push("status = ?".to_string());
            vals.push(rusqlite::types::Value::Text(st.to_string()));
        }
        if set_parts.is_empty() {
            return Ok(());
        }
        vals.push(rusqlite::types::Value::Text(mid.to_string()));
        let conn = self.conn.lock().unwrap();
        let sql = format!("UPDATE messages SET {} WHERE id = ?", set_parts.join(", "));
        conn.execute(&sql, rusqlite::params_from_iter(vals))?;
        Ok(())
    }

    pub fn get_messages(&self, cid: &str) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare("SELECT * FROM messages WHERE conversation_id = ?1 ORDER BY created_at ASC") else {
            return Vec::new();
        };
        stmt.query_map(params![cid], row_to_msg).ok().map(|r| r.flatten().collect()).unwrap_or_default()
    }

    pub fn count_messages(&self, cid: &str) -> i64 {
        let conn = self.conn.lock().unwrap();
        // v5.1.5: UI-facing count — hidden bookkeeping rows are excluded.
        conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1 AND hidden = 0",
            params![cid],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    pub fn count_messages_since(&self, cid: &str, since_ts: f64) -> i64 {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1 AND created_at > ?2",
            params![cid, since_ts],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    pub fn get_messages_for_summary(&self, cid: &str, limit: usize) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, conversation_id, role, content, '' AS thoughts, '[]' AS tools_json, '{}' AS usage_json, '[]' AS segments_json, status, created_at
             FROM messages WHERE conversation_id = ?1 ORDER BY created_at DESC LIMIT ?2",
        ) else {
            return Vec::new();
        };
        let mut rows: Vec<Value> = stmt
            .query_map(params![cid, limit as i64], row_to_msg)
            .ok()
            .map(|r| r.flatten().collect())
            .unwrap_or_default();
        rows.reverse();
        rows
    }

    /// v5.1.5: UI-facing paginated message view. Hidden messages (internal
    /// bookkeeping rows like the LLM-authored push summary) are excluded here —
    /// the chat never renders them. The full transcript INCLUDING hidden rows
    /// stays available via `get_messages`, so the LLM context replay still
    /// carries them and the engine's KV prefix remains warm.
    pub fn get_messages_page(&self, cid: &str, limit: usize, before_id: Option<&str>) -> Value {
        let conn = self.conn.lock().unwrap();
        let total: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1 AND hidden = 0",
                params![cid],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if limit == 0 {
            let Ok(mut stmt) = conn.prepare(
                "SELECT * FROM messages WHERE conversation_id = ?1 AND hidden = 0 ORDER BY created_at ASC",
            ) else {
                return json!({"messages": [], "total_messages": 0, "has_more": false, "oldest_id": Value::Null});
            };
            let msgs: Vec<Value> = stmt.query_map(params![cid], row_to_msg).ok().map(|r| r.flatten().collect()).unwrap_or_default();
            let oldest = msgs.first().and_then(|m| m["id"].as_str()).map(String::from);
            return json!({"messages": msgs, "total_messages": total, "has_more": false, "oldest_id": oldest});
        }
        let lim = limit.min(500) as i64;
        let rows: Vec<Value> = if let Some(bid) = before_id.filter(|s| !s.is_empty()) {
            let cutoff: Option<(f64, i64)> = conn
                .query_row("SELECT created_at, rowid FROM messages WHERE id = ?1 AND conversation_id = ?2", params![bid, cid], |r| Ok((r.get(0)?, r.get(1)?)))
                .ok();
            if let Some((cts, rid)) = cutoff {
                let Ok(mut stmt) = conn.prepare(
                    "SELECT * FROM messages WHERE conversation_id = ?1 AND hidden = 0 AND (created_at < ?2 OR (created_at = ?2 AND rowid < ?3)) ORDER BY created_at DESC, rowid DESC LIMIT ?4",
                ) else {
                    return json!({"messages": [], "total_messages": total, "has_more": false, "oldest_id": Value::Null});
                };
                stmt.query_map(params![cid, cts, rid, lim + 1], row_to_msg).ok().map(|r| r.flatten().collect()).unwrap_or_default()
            } else {
                let Ok(mut stmt) = conn.prepare("SELECT * FROM messages WHERE conversation_id = ?1 AND hidden = 0 ORDER BY created_at DESC, rowid DESC LIMIT ?2") else {
                    return json!({"messages": [], "total_messages": total, "has_more": false, "oldest_id": Value::Null});
                };
                stmt.query_map(params![cid, lim + 1], row_to_msg).ok().map(|r| r.flatten().collect()).unwrap_or_default()
            }
        } else {
            let Ok(mut stmt) = conn.prepare("SELECT * FROM messages WHERE conversation_id = ?1 AND hidden = 0 ORDER BY created_at DESC, rowid DESC LIMIT ?2") else {
                return json!({"messages": [], "total_messages": total, "has_more": false, "oldest_id": Value::Null});
            };
            stmt.query_map(params![cid, lim + 1], row_to_msg).ok().map(|r| r.flatten().collect()).unwrap_or_default()
        };

        let has_more = rows.len() as i64 > lim;
        let mut sliced: Vec<Value> = rows.into_iter().take(limit).collect();
        sliced.reverse();
        let oldest = sliced.first().and_then(|m| m["id"].as_str()).map(String::from);
        json!({
            "messages": sliced,
            "total_messages": total,
            "has_more": has_more,
            "oldest_id": oldest,
        })
    }

    pub fn get_tool_output(&self, mid: &str, tool_id: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        let raw: String = conn.query_row("SELECT tools_json FROM messages WHERE id = ?1", params![mid], |r| r.get(0)).ok()?;
        let arr = serde_json::from_str::<Value>(&raw).ok()?.as_array()?.clone();
        arr.into_iter().find(|t| t["id"].as_str() == Some(tool_id))
    }

    pub fn fork_conversation(&self, cid: &str, up_to_message_id: Option<&str>) -> Option<Value> {
        let orig = self.get_conversation(cid)?;
        let msgs = self.get_messages(cid);
        let mut kept = Vec::new();
        for m in msgs {
            if let Some(stop_id) = up_to_message_id {
                if m["id"].as_str() == Some(stop_id) {
                    break;
                }
            }
            kept.push(m);
        }
        let mcps: Vec<String> = orig["mcp_servers"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let new_conv = self
            .create_conversation(
                &format!("{} (fork)", orig["title"].as_str().unwrap_or("Chat")),
                orig["workspace"].as_str().unwrap_or("/workspace"),
                orig["proxy_mode"].as_str().unwrap_or("direct"),
                orig["backend"].as_str().unwrap_or("strata"),
                orig["model"].as_str().unwrap_or("auto"),
                orig["persona_id"].as_str().unwrap_or("default"),
                orig["lightweight"].as_bool().unwrap_or(true),
                orig["allow_all_tools"].as_bool().unwrap_or(false),
                orig["allow_outside_reads"].as_bool().unwrap_or(true),
                orig["review_file_edits"].as_bool().unwrap_or(true),
                &mcps,
                orig["reasoning_level"].as_str().unwrap_or("medium"),
            )
            .ok()?;
        let new_cid = new_conv["id"].as_str().unwrap_or("");
        for m in kept {
            // v5.1.5: preserve the hidden flag so forked transcripts keep their
            // internal bookkeeping rows (push summaries) intact for the LLM context.
            let hidden = m["hidden"].as_i64().unwrap_or(0) != 0;
            let _ = self.add_message_with_flags(
                new_cid,
                m["role"].as_str().unwrap_or("user"),
                m["content"].as_str().unwrap_or(""),
                m["thoughts"].as_str().unwrap_or(""),
                &m["tools"],
                &m["usage"],
                &m["segments"],
                m["status"].as_str().unwrap_or("done"),
                hidden,
            );
        }
        Some(new_conv)
    }

    pub fn delete_last_turn(&self, cid: &str) -> Option<String> {
        // v5.1.5: hidden bookkeeping rows (push summaries) are skipped — they
        // never represent a visible turn, so regenerate must delete the last
        // VISIBLE assistant + user pair instead.
        let mut msgs: Vec<Value> = self
            .get_messages(cid)
            .into_iter()
            .filter(|m| m["hidden"].as_i64().unwrap_or(0) == 0)
            .collect();
        if msgs.is_empty() {
            return None;
        }
        let mut to_del = Vec::new();
        let mut prompt = None;
        let mut last_del_ts = 0f64;
        if msgs.last().and_then(|m| m["role"].as_str()) == Some("assistant") {
            let m = msgs.pop().unwrap();
            if let Some(id) = m["id"].as_str() {
                to_del.push(id.to_string());
            }
            last_del_ts = m["created_at"].as_f64().unwrap_or(0.0);
        }
        if msgs.last().and_then(|m| m["role"].as_str()) == Some("user") {
            let m = msgs.pop().unwrap();
            prompt = m["content"].as_str().map(String::from);
            if let Some(id) = m["id"].as_str() {
                to_del.push(id.to_string());
            }
            last_del_ts = last_del_ts.max(m["created_at"].as_f64().unwrap_or(0.0));
        }
        if !to_del.is_empty() {
            let conn = self.conn.lock().unwrap();
            for mid in &to_del {
                let _ = conn.execute("DELETE FROM messages WHERE id = ?1", params![mid]);
            }
            // v5.1.6: also drop hidden bookkeeping rows (push summaries) written
            // AFTER the deleted pair — they belong to the turn being regenerated,
            // and leaving them would splice a stale summary into the middle of
            // the regenerated transcript. Hidden rows from EARLIER turns
            // (created before the deleted pair) stay intact.
            if last_del_ts > 0.0 {
                let _ = conn.execute(
                    "DELETE FROM messages WHERE conversation_id = ?1 AND hidden = 1 AND created_at >= ?2",
                    params![cid, last_del_ts],
                );
            }
            // v5.4.0: invalidate persisted live transcript so regeneration
            // rebuilds cleanly from the remaining messages without stale turns.
            let _ = conn.execute(
                "DELETE FROM settings WHERE key = ?1",
                params![format!("live_transcript:{}", cid)],
            );
        }
        prompt
    }

    // ---------- Resume Notes ----------
    pub fn agent_note_get(&self, cid: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT * FROM agent_resume_notes WHERE conversation_id = ?1",
            params![cid],
            row_to_persona,
        )
        .ok()
    }

    pub fn agent_note_set(&self, cid: &str, note: &str) -> Result<Value> {
        let clean: String = note.trim().chars().take(64000).collect();
        let now = now_ts();
        {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO agent_resume_notes (conversation_id, note, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(conversation_id) DO UPDATE SET note = excluded.note, updated_at = excluded.updated_at",
                params![cid, clean, now],
            )?;
        }
        Ok(self.agent_note_get(cid).unwrap_or_else(|| json!({"conversation_id": cid, "note": clean, "updated_at": now})))
    }

    pub fn agent_note_delete(&self, cid: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM agent_resume_notes WHERE conversation_id = ?1", params![cid]).unwrap_or(0) > 0
    }

    // ---------- Plan Steps (v5.2.0) ----------
    /// The conversation's persisted task-card plan (empty when none was declared).
    /// Rehydrated at turn start so an in-flight plan survives restarts, cancels,
    /// and steers; `get_steps` reads it back for the model.
    pub fn plan_steps_get(&self, cid: &str) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT steps_json FROM plan_steps WHERE conversation_id = ?1",
            params![cid],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
    }

    /// True when at least one row is still open (not done/skipped/failed/cancelled).
    pub fn plan_steps_has_open(&self, cid: &str) -> bool {
        self.plan_steps_get(cid)
            .iter()
            .any(|s| !crate::tools::is_complete_step_status(s["status"].as_str().unwrap_or("")))
    }

    pub fn plan_steps_set(&self, cid: &str, steps: &[Value]) -> Result<()> {
        let payload = serde_json::to_string(steps).unwrap_or_else(|_| "[]".to_string());
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO plan_steps (conversation_id, steps_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(conversation_id) DO UPDATE SET steps_json = excluded.steps_json, updated_at = excluded.updated_at",
            params![cid, payload, now_ts()],
        )?;
        Ok(())
    }

    pub fn plan_steps_delete(&self, cid: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM plan_steps WHERE conversation_id = ?1", params![cid]).unwrap_or(0) > 0
    }

    // ---------- Subagents ----------
    #[allow(clippy::too_many_arguments)]
    pub fn subagent_run_create(
        &self,
        parent_cid: &str,
        title: &str,
        prompt: &str,
        child_cid: &str,
        batch_id: &str,
        role: &str,
        model: &str,
        workspace: &str,
        source: &str,
    ) -> Result<Value> {
        let rid = hex12();
        let now = now_ts();
        {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO subagent_runs (id, parent_conversation_id, child_conversation_id, title, prompt, status, created_at, batch_id, role, model, workspace, source)
                 VALUES (?1,?2,?3,?4,?5,'running',?6,?7,?8,?9,?10,?11)",
                params![
                    rid,
                    parent_cid,
                    child_cid,
                    title.trim().chars().take(120).collect::<String>(),
                    prompt,
                    now,
                    batch_id,
                    role.chars().take(60).collect::<String>(),
                    model.chars().take(120).collect::<String>(),
                    workspace.chars().take(300).collect::<String>(),
                    source.chars().take(30).collect::<String>()
                ],
            )?;
        }
        Ok(self.subagent_run_get(&rid).unwrap())
    }

    pub fn subagent_run_get(&self, rid: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT * FROM subagent_runs WHERE id = ?1", params![rid], row_to_persona).ok()
    }

    pub fn subagent_run_update(
        &self,
        rid: &str,
        status: Option<&str>,
        result: Option<&str>,
        error: Option<&str>,
        stage: Option<&str>,
        tokens: Option<u64>,
    ) -> Option<Value> {
        let mut fields = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(st) = status {
            fields.push("status = ?");
            vals.push(rusqlite::types::Value::Text(st.to_string()));
            if matches!(st, "done" | "error" | "cancelled") {
                fields.push("finished_at = ?");
                vals.push(rusqlite::types::Value::Real(now_ts()));
            }
        }
        if let Some(r) = result {
            fields.push("result = ?");
            vals.push(rusqlite::types::Value::Text(r.chars().take(20000).collect()));
        }
        if let Some(e) = error {
            fields.push("error = ?");
            vals.push(rusqlite::types::Value::Text(e.chars().take(4000).collect()));
        }
        if let Some(s) = stage {
            fields.push("stage = ?");
            vals.push(rusqlite::types::Value::Text(s.chars().take(200).collect()));
        }
        if let Some(t) = tokens {
            fields.push("tokens = ?");
            vals.push(rusqlite::types::Value::Integer(t as i64));
        }
        if fields.is_empty() {
            return self.subagent_run_get(rid);
        }
        vals.push(rusqlite::types::Value::Text(rid.to_string()));
        {
            let conn = self.conn.lock().unwrap();
            let _ = conn.execute(
                &format!("UPDATE subagent_runs SET {} WHERE id = ?", fields.join(", ")),
                rusqlite::params_from_iter(vals),
            );
        }
        self.subagent_run_get(rid)
    }

    pub fn subagent_runs_list(&self, parent_cid: Option<&str>, limit: usize, batch_id: &str) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let mut clauses = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(p) = parent_cid.filter(|s| !s.is_empty()) {
            clauses.push("parent_conversation_id = ?");
            vals.push(rusqlite::types::Value::Text(p.to_string()));
        }
        if !batch_id.is_empty() {
            clauses.push("batch_id = ?");
            vals.push(rusqlite::types::Value::Text(batch_id.to_string()));
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", clauses.join(" AND "))
        };
        let order = if !batch_id.is_empty() && parent_cid.map(|s| s.is_empty()).unwrap_or(true) {
            "ASC"
        } else {
            "DESC"
        };
        vals.push(rusqlite::types::Value::Integer(limit as i64));
        let sql = format!("SELECT * FROM subagent_runs {}ORDER BY created_at {} LIMIT ?", where_sql, order);
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return Vec::new();
        };
        stmt.query_map(rusqlite::params_from_iter(vals), row_to_persona)
            .ok()
            .map(|r| r.flatten().collect())
            .unwrap_or_default()
    }

    pub fn subagent_active_count(&self, parent_cid: Option<&str>) -> usize {
        let conn = self.conn.lock().unwrap();
        if let Some(p) = parent_cid.filter(|s| !s.is_empty()) {
            conn.query_row(
                "SELECT COUNT(*) FROM subagent_runs WHERE status = 'running' AND parent_conversation_id = ?1",
                params![p],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0) as usize
        } else {
            conn.query_row(
                "SELECT COUNT(*) FROM subagent_runs WHERE status = 'running'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0) as usize
        }
    }

    pub fn subagent_batches_list(&self, parent_cid: Option<&str>, limit: usize) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        if let Some(p) = parent_cid.filter(|s| !s.is_empty()) {
            let Ok(mut stmt) = conn.prepare(
                "SELECT batch_id, COUNT(*) AS n, SUM(tokens) AS tokens, MIN(created_at) AS started, MAX(COALESCE(finished_at, created_at)) AS ended
                 FROM subagent_runs WHERE batch_id != '' AND parent_conversation_id = ?1 GROUP BY batch_id ORDER BY started DESC LIMIT ?2",
            ) else {
                return Vec::new();
            };
            stmt.query_map(params![p, limit as i64], row_to_persona).ok().map(|r| r.flatten().collect()).unwrap_or_default()
        } else {
            let Ok(mut stmt) = conn.prepare(
                "SELECT batch_id, COUNT(*) AS n, SUM(tokens) AS tokens, MIN(created_at) AS started, MAX(COALESCE(finished_at, created_at)) AS ended
                 FROM subagent_runs WHERE batch_id != '' GROUP BY batch_id ORDER BY started DESC LIMIT ?1",
            ) else {
                return Vec::new();
            };
            stmt.query_map(params![limit as i64], row_to_persona).ok().map(|r| r.flatten().collect()).unwrap_or_default()
        }
    }

    pub fn subagent_run_add_message(&self, rid: &str, role: &str, text: &str) -> Option<Value> {
        {
            let conn = self.conn.lock().unwrap();
            let raw: String = conn.query_row("SELECT messages_json FROM subagent_runs WHERE id = ?1", params![rid], |r| r.get(0)).ok()?;
            let mut arr: Vec<Value> = serde_json::from_str::<Value>(&raw).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default();
            arr.push(json!({
                "role": role.chars().take(20).collect::<String>(),
                "text": text.chars().take(8000).collect::<String>(),
                "ts": now_ts(),
            }));
            let js = serde_json::to_string(&arr).unwrap_or_else(|_| "[]".to_string());
            let _ = conn.execute("UPDATE subagent_runs SET messages_json = ?1 WHERE id = ?2", params![js, rid]);
        }
        self.subagent_run_get(rid)
    }

    pub fn subagent_run_messages(&self, rid: &str) -> Vec<Value> {
        let Some(run) = self.subagent_run_get(rid) else {
            return Vec::new();
        };
        let raw = run["messages_json"].as_str().unwrap_or("[]");
        serde_json::from_str::<Value>(raw).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default()
    }

    pub fn subagent_batch_stats(&self, batch_id: &str) -> Value {
        let runs = self.subagent_runs_list(None, 500, batch_id);
        let total = runs.len();
        let done = runs.iter().filter(|r| r["status"].as_str() == Some("done")).count();
        let failed = runs.iter().filter(|r| matches!(r["status"].as_str(), Some("error" | "cancelled"))).count();
        let running = runs.iter().filter(|r| r["status"].as_str() == Some("running")).count();
        let tokens: u64 = runs.iter().filter_map(|r| r["tokens"].as_u64()).sum();
        json!({
            "batch_id": batch_id,
            "total": total,
            "done": done,
            "failed": failed,
            "running": running,
            "tokens": tokens,
            "finished": total > 0 && (done + failed) >= total,
        })
    }

    // ---------- Passkeys ----------
    pub fn add_passkey(&self, cred_id: &str, username: &str, name: &str, public_key: &str, sign_count: u64, transports: &[String]) -> Result<Value> {
        let now = now_ts();
        let tj = serde_json::to_string(transports)?;
        let clean_name = if name.trim().is_empty() { "Passkey" } else { name.trim() };
        {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO passkeys (id, username, name, public_key, sign_count, transports_json, created_at, last_used_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL)",
                params![cred_id, username, clean_name, public_key, sign_count as i64, tj, now],
            )?;
        }
        Ok(self.get_passkey(cred_id).unwrap())
    }

    pub fn get_passkey(&self, cred_id: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT * FROM passkeys WHERE id = ?1", params![cred_id], row_to_passkey).ok()
    }

    pub fn list_passkeys(&self, username: &str) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare("SELECT * FROM passkeys WHERE username = ?1 ORDER BY created_at DESC") else {
            return Vec::new();
        };
        stmt.query_map(params![username], row_to_passkey).ok().map(|r| r.flatten().collect()).unwrap_or_default()
    }

    pub fn update_passkey_usage(&self, cred_id: &str, sign_count: u64) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE passkeys SET sign_count = ?1, last_used_at = ?2 WHERE id = ?3",
            params![sign_count as i64, now_ts(), cred_id],
        );
    }

    pub fn delete_passkey(&self, cred_id: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM passkeys WHERE id = ?1", params![cred_id]).unwrap_or(0) > 0
    }

    // ---------- Schedules & Runs ----------
    pub fn list_schedules(&self) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare("SELECT * FROM schedules ORDER BY created_at ASC") else {
            return Vec::new();
        };
        stmt.query_map([], row_to_persona).ok().map(|r| r.flatten().collect()).unwrap_or_default()
    }

    pub fn get_schedule(&self, sid: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT * FROM schedules WHERE id = ?1", params![sid], row_to_persona).ok()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_schedule(
        &self,
        name: &str,
        cron_expr: &str,
        prompt: &str,
        workspace: &str,
        backend: &str,
        persona_id: &str,
        enabled: bool,
        next_run_at: Option<f64>,
        steps: &[Value],
    ) -> Result<Value> {
        let sid = hex10();
        let now = now_ts();
        let steps_json = serde_json::to_string(steps)?;
        {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO schedules (id, name, cron_expr, prompt, workspace, backend, persona_id, enabled, next_run_at, created_at, steps_json)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![sid, name.trim(), cron_expr.trim(), prompt, workspace, backend, persona_id, enabled as i64, next_run_at, now, steps_json],
            )?;
        }
        Ok(self.get_schedule(&sid).unwrap())
    }

    pub fn update_schedule_fields(&self, sid: &str, updates: &serde_json::Map<String, Value>) -> Option<Value> {
        let mut set_parts = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        for (k, v) in updates {
            match k.as_str() {
                "name" | "cron_expr" | "prompt" | "workspace" | "backend" | "persona_id" | "last_status" | "last_output" | "last_conversation_id" | "workflow_id" | "steps_json" => {
                    if let Some(s) = v.as_str() {
                        set_parts.push(format!("{} = ?", k));
                        vals.push(rusqlite::types::Value::Text(s.to_string()));
                    }
                }
                "enabled" => {
                    if let Some(b) = v.as_bool() {
                        set_parts.push("enabled = ?".to_string());
                        vals.push(rusqlite::types::Value::Integer(b as i64));
                    }
                }
                "last_run_at" | "next_run_at" => {
                    if let Some(f) = v.as_f64() {
                        set_parts.push(format!("{} = ?", k));
                        vals.push(rusqlite::types::Value::Real(f));
                    }
                }
                _ => {}
            }
        }
        if set_parts.is_empty() {
            return self.get_schedule(sid);
        }
        vals.push(rusqlite::types::Value::Text(sid.to_string()));
        {
            let conn = self.conn.lock().unwrap();
            let _ = conn.execute(
                &format!("UPDATE schedules SET {} WHERE id = ?", set_parts.join(", ")),
                rusqlite::params_from_iter(vals),
            );
        }
        self.get_schedule(sid)
    }

    pub fn delete_schedule(&self, sid: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM schedules WHERE id = ?1", params![sid]).unwrap_or(0) > 0
    }

    pub fn create_schedule_run(&self, schedule_id: &str, schedule_name: &str, status: &str) -> Result<Value> {
        let rid = hex12();
        let now = now_ts();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO schedule_runs (id, schedule_id, schedule_name, conversation_id, status, started_at, summary, output)
             VALUES (?1,?2,?3,'',?4,?5,'','')",
            params![rid, schedule_id, schedule_name, status, now],
        )?;
        conn.query_row("SELECT * FROM schedule_runs WHERE id = ?1", params![rid], row_to_persona).map_err(Into::into)
    }

    pub fn update_schedule_run(&self, run_id: &str, updates: &serde_json::Map<String, Value>) {
        let mut set_parts = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        for (k, v) in updates {
            match k.as_str() {
                "conversation_id" | "status" => {
                    if let Some(s) = v.as_str() {
                        set_parts.push(format!("{} = ?", k));
                        vals.push(rusqlite::types::Value::Text(s.to_string()));
                    }
                }
                "summary" => {
                    if let Some(s) = v.as_str() {
                        set_parts.push("summary = ?".to_string());
                        vals.push(rusqlite::types::Value::Text(s.chars().take(1000).collect()));
                    }
                }
                "output" => {
                    if let Some(s) = v.as_str() {
                        set_parts.push("output = ?".to_string());
                        vals.push(rusqlite::types::Value::Text(s.chars().take(8000).collect()));
                    }
                }
                "finished_at" => {
                    if let Some(f) = v.as_f64() {
                        set_parts.push("finished_at = ?".to_string());
                        vals.push(rusqlite::types::Value::Real(f));
                    }
                }
                _ => {}
            }
        }
        if set_parts.is_empty() {
            return;
        }
        vals.push(rusqlite::types::Value::Text(run_id.to_string()));
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            &format!("UPDATE schedule_runs SET {} WHERE id = ?", set_parts.join(", ")),
            rusqlite::params_from_iter(vals),
        );
    }

    pub fn list_schedule_runs(&self, schedule_id: Option<&str>, limit: usize) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        if let Some(sid) = schedule_id.filter(|s| !s.is_empty()) {
            let Ok(mut stmt) = conn.prepare("SELECT * FROM schedule_runs WHERE schedule_id = ?1 ORDER BY started_at DESC LIMIT ?2") else {
                return Vec::new();
            };
            stmt.query_map(params![sid, limit as i64], row_to_persona).ok().map(|r| r.flatten().collect()).unwrap_or_default()
        } else {
            let Ok(mut stmt) = conn.prepare("SELECT * FROM schedule_runs ORDER BY started_at DESC LIMIT ?1") else {
                return Vec::new();
            };
            stmt.query_map(params![limit as i64], row_to_persona).ok().map(|r| r.flatten().collect()).unwrap_or_default()
        }
    }

    // ---------- Context Snippet & Backup ----------
    pub fn build_conversation_context_snippet(&self, cid: &str, max_chars: usize) -> Option<Value> {
        let conv = self.get_conversation(cid)?;
        let msgs = self.get_messages(cid);
        let mut parts = vec![
            format!("Title: {}", conv["title"].as_str().unwrap_or("")),
            format!("Workspace: {}", conv["workspace"].as_str().unwrap_or("")),
        ];
        if let Some(s) = conv["summary"].as_str().filter(|s| !s.is_empty()) {
            parts.push(format!("Summary: {}", s));
        }
        if let Some(note) = self.agent_note_get(cid).and_then(|n| n["note"].as_str().map(String::from)) {
            if !note.trim().is_empty() {
                parts.push(format!("Resume note: {}", note.trim().chars().take(1200).collect::<String>()));
            }
        }
        let mut blocks = Vec::new();
        let mut used = 0usize;
        for m in msgs.iter().rev() {
            let role = m["role"].as_str().unwrap_or("");
            if !matches!(role, "user" | "assistant") {
                continue;
            }
            let txt = m["content"].as_str().unwrap_or("").trim();
            if txt.is_empty() {
                continue;
            }
            let block = format!("{}: {}", role.to_uppercase(), txt);
            let block_len = block.len();
            if used + block_len > max_chars && !blocks.is_empty() {
                break;
            }
            blocks.push(block);
            used += block_len;
        }
        blocks.reverse();
        let mut full = parts.join("\n");
        if !blocks.is_empty() {
            full.push_str("\n---\n");
            full.push_str(&blocks.join("\n\n"));
        }
        let clipped: String = full.chars().take(max_chars).collect();
        Some(json!({
            "conversation_id": cid,
            "title": conv["title"],
            "workspace": conv["workspace"],
            "summary": conv["summary"],
            "snippet": clipped,
        }))
    }

    pub fn backup_sqlite_to_file(&self, dest: &Path) -> Result<()> {
        let src = self.conn.lock().unwrap();
        let mut dst = Connection::open(dest)?;
        let backup = rusqlite::backup::Backup::new(&src, &mut dst)?;
        backup.run_to_completion(50, std::time::Duration::from_millis(5), None)?;
        Ok(())
    }

    // ---------- Workflows & Workflow Templates ----------
    pub fn workflow_create(&self, parent_cid: &str, title: &str, steps: &[Value]) -> Result<Value> {
        let wid = hex10();
        let now = now_ts();
        let spec_json = serde_json::to_string(steps)?;
        {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO workflows (id, parent_conversation_id, title, spec_json, status, created_at) VALUES (?1, ?2, ?3, ?4, 'running', ?5)",
                params![wid, parent_cid, title.trim().chars().take(120).collect::<String>(), spec_json, now],
            )?;
            for (i, s) in steps.iter().enumerate() {
                let sid = hex12();
                let stitle: String = s["title"].as_str().unwrap_or("").chars().take(120).collect();
                let sprompt = s["prompt"].as_str().unwrap_or("");
                let level = s["level"].as_i64().unwrap_or(0);
                let deps_json = serde_json::to_string(&s["depends_on"]).unwrap_or_else(|_| "[]".to_string());
                let use_sub = s["use_subagent"].as_bool().unwrap_or(false) as i64;
                let exec_mode = s["exec"].as_str().or_else(|| s["exec_mode"].as_str()).unwrap_or("auto");
                let on_err = s["on_error"].as_str().unwrap_or("stop");
                let max_retries = s["max_retries"].as_i64().unwrap_or(0);
                conn.execute(
                    "INSERT INTO workflow_steps (id, workflow_id, step_no, title, prompt, status, level, depends_on_json, use_subagent, exec_mode, on_error, max_retries)
                     VALUES (?1,?2,?3,?4,?5,'pending',?6,?7,?8,?9,?10,?11)",
                    params![sid, wid, (i + 1) as i64, stitle, sprompt, level, deps_json, use_sub, exec_mode, on_err, max_retries],
                )?;
            }
        }
        Ok(self.workflow_get(&wid).unwrap())
    }

    pub fn workflow_get(&self, wid: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT * FROM workflows WHERE id = ?1", params![wid], row_to_persona).ok()
    }

    pub fn workflow_update(&self, wid: &str, status: Option<&str>, title: Option<&str>, finished_at: Option<f64>) -> Option<Value> {
        let mut parts = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(s) = status {
            parts.push("status = ?");
            vals.push(rusqlite::types::Value::Text(s.to_string()));
        }
        if let Some(t) = title {
            parts.push("title = ?");
            vals.push(rusqlite::types::Value::Text(t.to_string()));
        }
        if let Some(f) = finished_at {
            parts.push("finished_at = ?");
            vals.push(rusqlite::types::Value::Real(f));
        }
        if parts.is_empty() {
            return self.workflow_get(wid);
        }
        vals.push(rusqlite::types::Value::Text(wid.to_string()));
        {
            let conn = self.conn.lock().unwrap();
            let _ = conn.execute(
                &format!("UPDATE workflows SET {} WHERE id = ?", parts.join(", ")),
                rusqlite::params_from_iter(vals),
            );
        }
        self.workflow_get(wid)
    }

    pub fn workflows_list(&self, parent_cid: Option<&str>, limit: usize, status: &str) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let mut clauses = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(p) = parent_cid.filter(|s| !s.is_empty()) {
            clauses.push("parent_conversation_id = ?");
            vals.push(rusqlite::types::Value::Text(p.to_string()));
        }
        if !status.is_empty() {
            clauses.push("status = ?");
            vals.push(rusqlite::types::Value::Text(status.to_string()));
        }
        let where_sql = if clauses.is_empty() { String::new() } else { format!(" WHERE {}", clauses.join(" AND ")) };
        vals.push(rusqlite::types::Value::Integer(limit as i64));
        let sql = format!("SELECT * FROM workflows{} ORDER BY created_at DESC LIMIT ?", where_sql);
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return Vec::new();
        };
        stmt.query_map(rusqlite::params_from_iter(vals), row_to_persona).ok().map(|r| r.flatten().collect()).unwrap_or_default()
    }

    pub fn workflow_steps_list(&self, wid: &str) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare("SELECT * FROM workflow_steps WHERE workflow_id = ?1 ORDER BY step_no ASC") else {
            return Vec::new();
        };
        stmt.query_map(params![wid], row_to_persona).ok().map(|r| r.flatten().collect()).unwrap_or_default()
    }

    pub fn workflow_step_get(&self, wid: &str, step_no: i64) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT * FROM workflow_steps WHERE workflow_id = ?1 AND step_no = ?2",
            params![wid, step_no],
            row_to_persona,
        )
        .ok()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn workflow_step_update(
        &self,
        wid: &str,
        step_no: i64,
        status: Option<&str>,
        result: Option<&str>,
        error: Option<&str>,
        run_id: Option<&str>,
        child_cid: Option<&str>,
        attempt: Option<i64>,
        tokens: Option<u64>,
        steer_text: Option<&str>,
        log_append: Option<&str>,
    ) -> Option<Value> {
        let mut fields = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        let now = now_ts();
        if let Some(st) = status {
            fields.push("status = ?");
            vals.push(rusqlite::types::Value::Text(st.to_string()));
            if st == "running" {
                fields.push("started_at = COALESCE(started_at, ?)");
                vals.push(rusqlite::types::Value::Real(now));
            }
            if matches!(st, "done" | "error" | "cancelled" | "skipped") {
                fields.push("finished_at = ?");
                vals.push(rusqlite::types::Value::Real(now));
            }
        }
        if let Some(r) = result {
            fields.push("result = ?");
            vals.push(rusqlite::types::Value::Text(r.chars().take(20000).collect()));
        }
        if let Some(e) = error {
            fields.push("error = ?");
            vals.push(rusqlite::types::Value::Text(e.chars().take(4000).collect()));
        }
        if let Some(rid) = run_id {
            fields.push("run_id = ?");
            vals.push(rusqlite::types::Value::Text(rid.to_string()));
        }
        if let Some(c) = child_cid {
            fields.push("child_conversation_id = ?");
            vals.push(rusqlite::types::Value::Text(c.to_string()));
        }
        if let Some(a) = attempt {
            fields.push("attempt = ?");
            vals.push(rusqlite::types::Value::Integer(a));
        }
        if let Some(t) = tokens {
            fields.push("tokens = ?");
            vals.push(rusqlite::types::Value::Integer(t as i64));
        }
        if let Some(s) = steer_text {
            fields.push("steer_text = ?");
            vals.push(rusqlite::types::Value::Text(s.chars().take(2000).collect()));
        }
        if let Some(la) = log_append {
            let old: String = {
                let conn = self.conn.lock().unwrap();
                conn.query_row(
                    "SELECT log FROM workflow_steps WHERE workflow_id = ?1 AND step_no = ?2",
                    params![wid, step_no],
                    |r| r.get(0),
                )
                .unwrap_or_default()
            };
            let merged = format!("{}\n{}", old, la).trim_matches('\n').to_string();
            let lines: Vec<&str> = merged.lines().collect();
            let tail = &lines[lines.len().saturating_sub(40)..];
            fields.push("log = ?");
            vals.push(rusqlite::types::Value::Text(tail.join("\n")));
        }
        if fields.is_empty() {
            return self.workflow_step_get(wid, step_no);
        }
        vals.push(rusqlite::types::Value::Text(wid.to_string()));
        vals.push(rusqlite::types::Value::Integer(step_no));
        {
            let conn = self.conn.lock().unwrap();
            let _ = conn.execute(
                &format!("UPDATE workflow_steps SET {} WHERE workflow_id = ? AND step_no = ?", fields.join(", ")),
                rusqlite::params_from_iter(vals),
            );
        }
        self.workflow_step_get(wid, step_no)
    }

    pub fn workflow_delete(&self, wid: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM workflow_steps WHERE workflow_id = ?1", params![wid]);
        conn.execute("DELETE FROM workflows WHERE id = ?1", params![wid]).unwrap_or(0) > 0
    }

    pub fn workflow_stats(&self, wid: &str) -> Value {
        let steps = self.workflow_steps_list(wid);
        let total = steps.len();
        let done = steps.iter().filter(|s| s["status"].as_str() == Some("done")).count();
        let failed = steps.iter().filter(|s| matches!(s["status"].as_str(), Some("error" | "cancelled"))).count();
        let running = steps.iter().filter(|s| s["status"].as_str() == Some("running")).count();
        let pending = steps.iter().filter(|s| s["status"].as_str() == Some("pending")).count();
        let skipped = steps.iter().filter(|s| s["status"].as_str() == Some("skipped")).count();
        let tokens: u64 = steps.iter().filter_map(|s| s["tokens"].as_u64()).sum();
        json!({
            "workflow_id": wid,
            "total": total,
            "done": done,
            "failed": failed,
            "running": running,
            "pending": pending,
            "tokens": tokens,
            "finished": total > 0 && (done + failed + skipped) >= total,
        })
    }

    pub fn wf_template_create(&self, name: &str, steps: &[Value]) -> Result<Value> {
        let tid = hex10();
        let now = now_ts();
        let sj = serde_json::to_string(steps)?;
        {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO workflow_templates (id, name, steps_json, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![tid, name.trim().chars().take(120).collect::<String>(), sj, now, now],
            )?;
        }
        Ok(self.wf_template_get(&tid).unwrap())
    }

    pub fn wf_template_get(&self, tid: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        let mut map = conn
            .query_row("SELECT * FROM workflow_templates WHERE id = ?1", params![tid], row_to_map)
            .ok()?;
        let raw = map.remove("steps_json").and_then(|v| v.as_str().map(String::from)).unwrap_or_else(|| "[]".to_string());
        map.insert("steps".to_string(), serde_json::from_str(&raw).unwrap_or_else(|_| json!([])));
        Some(Value::Object(map))
    }

    pub fn wf_templates_list(&self, limit: usize) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare("SELECT * FROM workflow_templates ORDER BY updated_at DESC LIMIT ?1") else {
            return Vec::new();
        };
        stmt.query_map(params![limit as i64], |r| {
            let mut map = row_to_map(r)?;
            let raw = map.remove("steps_json").and_then(|v| v.as_str().map(String::from)).unwrap_or_else(|| "[]".to_string());
            map.insert("steps".to_string(), serde_json::from_str(&raw).unwrap_or_else(|_| json!([])));
            Ok(Value::Object(map))
        })
        .ok()
        .map(|r| r.flatten().collect())
        .unwrap_or_default()
    }

    pub fn wf_template_update(&self, tid: &str, name: Option<&str>, steps: Option<&[Value]>) -> Option<Value> {
        let mut fields = vec!["updated_at = ?"];
        let mut vals: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Real(now_ts())];
        if let Some(n) = name {
            fields.push("name = ?");
            vals.push(rusqlite::types::Value::Text(n.trim().chars().take(120).collect()));
        }
        if let Some(st) = steps {
            fields.push("steps_json = ?");
            vals.push(rusqlite::types::Value::Text(serde_json::to_string(st).unwrap_or_else(|_| "[]".to_string())));
        }
        vals.push(rusqlite::types::Value::Text(tid.to_string()));
        {
            let conn = self.conn.lock().unwrap();
            let _ = conn.execute(
                &format!("UPDATE workflow_templates SET {} WHERE id = ?", fields.join(", ")),
                rusqlite::params_from_iter(vals),
            );
        }
        self.wf_template_get(tid)
    }

    pub fn wf_template_delete(&self, tid: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM workflow_templates WHERE id = ?1", params![tid]).unwrap_or(0) > 0
    }
}
