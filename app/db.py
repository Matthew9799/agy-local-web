"""SQLite persistence for conversations, messages, sessions, settings, personas, templates, and artifacts."""

from __future__ import annotations

import json
import os
import sqlite3
import threading
import time
import uuid
from pathlib import Path
from typing import Any

DB_PATH = Path(os.environ.get("AGY_WEB_DB_PATH", "/data/agy_local.db"))
_LOCK = threading.Lock()
_POOL: sqlite3.Connection | None = None

BUILTIN_PERSONAS = [
    ("default", "Default", ""),
    (
        "homelab-ops",
        "Systems & Ops",
        "You are a senior Linux & Docker systems engineer managing this environment. "
        "Be concise, verify live system state with tools before recommending changes, and present findings in clean Markdown tables.",
    ),
    (
        "code-reviewer",
        "Code Reviewer",
        "You are a thorough code reviewer. Focus on bugs, edge cases, security issues, performance, and maintainability. "
        "Cite exact file paths and line numbers, and propose minimal, surgical fixes.",
    ),
    (
        "concise-cli",
        "Concise CLI",
        "Answer as tersely as possible with exact commands, code snippets, or compact tables. Skip filler and preamble.",
    ),
]

BUILTIN_TEMPLATES = [
    ("docker-health", "Docker Health Audit", "Check `docker ps` and highlight any unhealthy, restarting, or exited containers in a clean Markdown table."),
    ("git-status", "Repo Status & Recent Commits", "Run `git status` and `git log -n 10 --oneline` in the active workspace and summarize pending changes."),
    ("sys-resources", "System Resources", "Show CPU load, RAM, disk usage (`df -h`), and top 5 memory-consuming processes in a table."),
    ("project-overview", "Project Overview", "Inspect the active workspace directory structure and summarize key files, dependencies, and how to build/run it."),
]


def _connect() -> sqlite3.Connection:
    """Return the process-wide pooled SQLite connection.

    Historically every query opened a fresh connection and re-ran the WAL /
    foreign-key PRAGMAs; that per-call open+pragma cost dominated small
    queries (session verify runs on EVERY HTTP request, settings reads on
    every turn). All access is serialized under _LOCK, so one pooled
    connection is equivalent and ~50x cheaper per call. Callers must NOT
    close the returned connection.

    PRAGMA synchronous=NORMAL is WAL-safe and removes an fsync from every
    commit (durability across process crash is preserved; only power-loss
    could lose the last transactions, which is the accepted tradeoff for an
    interactive console DB).
    """
    global _POOL
    if _POOL is not None:
        try:
            _POOL.execute("SELECT 1")
            return _POOL
        except sqlite3.ProgrammingError:
            # Closed externally (e.g. a test fixture swapped/closed the DB):
            # drop the dead handle and reopen against the current DB_PATH.
            _POOL = None
    DB_PATH.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(str(DB_PATH), check_same_thread=False)
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA journal_mode=WAL;")
    conn.execute("PRAGMA synchronous=NORMAL;")
    conn.execute("PRAGMA foreign_keys=ON;")
    conn.execute("PRAGMA cache_size=-8192;")  # 8 MiB page cache
    conn.execute("PRAGMA temp_store=MEMORY;")
    conn.execute("PRAGMA busy_timeout=5000;")
    _POOL = conn
    return conn


def _reset_pool() -> None:
    """Close and drop the pooled connection (test/DB-swap support)."""
    global _POOL
    if _POOL is not None:
        try:
            _POOL.close()
        except Exception:
            pass
        _POOL = None
    _SESSION_TOUCH_CACHE.clear()


# Session-read cache: verification runs on every API request; avoid a SQLite
# round trip more than once per SESSION_TOUCH_TTL seconds per session.
_SESSION_TOUCH_CACHE: dict[str, tuple[float, dict[str, Any] | None]] = {}
_SESSION_TOUCH_TTL = 30.0


def _invalidate_session_cache(session_id: str | None = None) -> None:
    if session_id is None:
        _SESSION_TOUCH_CACHE.clear()
    else:
        _SESSION_TOUCH_CACHE.pop(session_id, None)


def init_db() -> None:
    _reset_pool()
    try:
        from .config import invalidate_config_cache

        invalidate_config_cache()
    except Exception:
        pass
    with _LOCK:
        conn = _connect()
        conn.executescript(
            """
            CREATE TABLE IF NOT EXISTS conversations (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                workspace TEXT NOT NULL,
                proxy_mode TEXT NOT NULL DEFAULT 'lms2-proxy',
                backend TEXT NOT NULL DEFAULT 'strata',
                model TEXT NOT NULL DEFAULT 'auto',
                persona_id TEXT NOT NULL DEFAULT 'default',
                lightweight INTEGER NOT NULL DEFAULT 1,
                allow_all_tools INTEGER NOT NULL DEFAULT 1,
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

            CREATE INDEX IF NOT EXISTS idx_messages_conv_created
                ON messages(conversation_id, created_at);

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
            CREATE INDEX IF NOT EXISTS idx_workflows_parent
                ON workflows(parent_conversation_id, created_at);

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
            CREATE INDEX IF NOT EXISTS idx_workflow_steps_wf
                ON workflow_steps(workflow_id, step_no);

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
            CREATE INDEX IF NOT EXISTS idx_schedule_runs_sched
                ON schedule_runs(schedule_id, started_at DESC);
            CREATE INDEX IF NOT EXISTS idx_schedule_runs_started
                ON schedule_runs(started_at DESC);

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

            CREATE INDEX IF NOT EXISTS idx_subagent_runs_parent
                ON subagent_runs(parent_conversation_id, created_at);
            """
        )
        conv_cols = {r["name"] for r in conn.execute("PRAGMA table_info(conversations)").fetchall()}
        sub_cols = {r["name"] for r in conn.execute("PRAGMA table_info(subagent_runs)").fetchall()}
        if "child_conversation_id" not in sub_cols:
            conn.execute("ALTER TABLE subagent_runs ADD COLUMN child_conversation_id TEXT NOT NULL DEFAULT ''")
        if "batch_id" not in sub_cols:
            conn.execute("ALTER TABLE subagent_runs ADD COLUMN batch_id TEXT NOT NULL DEFAULT ''")
        if "stage" not in sub_cols:
            conn.execute("ALTER TABLE subagent_runs ADD COLUMN stage TEXT NOT NULL DEFAULT ''")
        if "messages_json" not in sub_cols:
            conn.execute("ALTER TABLE subagent_runs ADD COLUMN messages_json TEXT NOT NULL DEFAULT '[]'")
        if "tokens" not in sub_cols:
            conn.execute("ALTER TABLE subagent_runs ADD COLUMN tokens INTEGER NOT NULL DEFAULT 0")
        if "role" not in sub_cols:
            conn.execute("ALTER TABLE subagent_runs ADD COLUMN role TEXT NOT NULL DEFAULT ''")
        if "model" not in sub_cols:
            conn.execute("ALTER TABLE subagent_runs ADD COLUMN model TEXT NOT NULL DEFAULT ''")
        if "workspace" not in sub_cols:
            conn.execute("ALTER TABLE subagent_runs ADD COLUMN workspace TEXT NOT NULL DEFAULT ''")
        if "source" not in sub_cols:
            conn.execute("ALTER TABLE subagent_runs ADD COLUMN source TEXT NOT NULL DEFAULT 'orchestrator'")
        if "mcp_servers_json" not in conv_cols:
            conn.execute("ALTER TABLE conversations ADD COLUMN mcp_servers_json TEXT NOT NULL DEFAULT '[]'")
        if "backend" not in conv_cols:
            conn.execute("ALTER TABLE conversations ADD COLUMN backend TEXT NOT NULL DEFAULT 'strata'")
        if "persona_id" not in conv_cols:
            conn.execute("ALTER TABLE conversations ADD COLUMN persona_id TEXT NOT NULL DEFAULT 'default'")
        if "pinned" not in conv_cols:
            conn.execute("ALTER TABLE conversations ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0")
        if "allow_outside_reads" not in conv_cols:
            conn.execute("ALTER TABLE conversations ADD COLUMN allow_outside_reads INTEGER NOT NULL DEFAULT 1")
        if "review_file_edits" not in conv_cols:
            conn.execute("ALTER TABLE conversations ADD COLUMN review_file_edits INTEGER NOT NULL DEFAULT 1")
        if "summary" not in conv_cols:
            conn.execute("ALTER TABLE conversations ADD COLUMN summary TEXT NOT NULL DEFAULT ''")
        if "summary_updated_at" not in conv_cols:
            conn.execute("ALTER TABLE conversations ADD COLUMN summary_updated_at REAL NOT NULL DEFAULT 0")
        if "reasoning_level" not in conv_cols:
            conn.execute("ALTER TABLE conversations ADD COLUMN reasoning_level TEXT NOT NULL DEFAULT 'medium'")

        msg_cols = {r["name"] for r in conn.execute("PRAGMA table_info(messages)").fetchall()}
        if "usage_json" not in msg_cols:
            conn.execute("ALTER TABLE messages ADD COLUMN usage_json TEXT NOT NULL DEFAULT '{}'")
        if "segments_json" not in msg_cols:
            conn.execute("ALTER TABLE messages ADD COLUMN segments_json TEXT NOT NULL DEFAULT '[]'")

        sched_cols = {r["name"] for r in conn.execute("PRAGMA table_info(schedules)").fetchall()}
        if "workflow_id" not in sched_cols:
            conn.execute("ALTER TABLE schedules ADD COLUMN workflow_id TEXT NOT NULL DEFAULT ''")
        if "steps_json" not in sched_cols:
            conn.execute("ALTER TABLE schedules ADD COLUMN steps_json TEXT NOT NULL DEFAULT '[]'")

        now = time.time()
        for pid, pname, pinstr in BUILTIN_PERSONAS:
            conn.execute(
                "INSERT OR IGNORE INTO personas (id, name, instructions, is_builtin, created_at) VALUES (?, ?, ?, 1, ?)",
                (pid, pname, pinstr, now),
            )
        for tid, tname, tprompt in BUILTIN_TEMPLATES:
            conn.execute(
                "INSERT OR IGNORE INTO templates (id, name, prompt, is_builtin, created_at) VALUES (?, ?, ?, 1, ?)",
                (tid, tname, tprompt, now),
            )
        conn.commit()


def recover_orphaned_state() -> dict[str, Any]:
    """Mark leftover running/streaming rows after an unclean process restart and
    capture interrupted conversations so Auto Resume can continue them."""
    now = time.time()
    interrupted: list[dict[str, Any]] = []
    with _LOCK:
        conn = _connect()
        streaming_rows = conn.execute(
            """
            SELECT m.id, m.conversation_id, m.content, m.created_at
            FROM messages m
            WHERE m.status = 'streaming'
            ORDER BY m.created_at ASC
            """
        ).fetchall()
        seen_cids: set[str] = set()
        for r in streaming_rows:
            cid = r["conversation_id"]
            if cid in seen_cids:
                continue
            seen_cids.add(cid)
            last_user = conn.execute(
                """
                SELECT content FROM messages
                WHERE conversation_id = ? AND role = 'user' AND created_at <= ?
                ORDER BY created_at DESC LIMIT 1
                """,
                (cid, r["created_at"]),
            ).fetchone()
            user_prompt = (last_user["content"] if last_user else "") or ""
            partial = (r["content"] or "").strip()
            interrupted.append({
                "conversation_id": cid,
                "message_id": r["id"],
                "user_prompt": user_prompt[:4000],
                "partial_content": partial[:4000],
            })
        c_sub = conn.execute(
            "UPDATE subagent_runs SET status = 'error', error = 'Interrupted by server restart', finished_at = ? WHERE status = 'running'",
            (now,),
        ).rowcount
        c_sched = conn.execute(
            "UPDATE schedules SET last_status = 'interrupted' WHERE last_status = 'running'"
        ).rowcount
        c_sruns = conn.execute(
            "UPDATE schedule_runs SET status = 'interrupted', finished_at = ? WHERE status = 'running'",
            (now,),
        ).rowcount
        c_msg = conn.execute(
            "UPDATE messages SET status = 'error' WHERE status = 'streaming'"
        ).rowcount
        conn.commit()
    for item in interrupted:
        try:
            existing = agent_note_get(item["conversation_id"])
            existing_text = (existing.get("note") if isinstance(existing, dict) else str(existing or "")).strip()
            checkpoint = (
                "[Auto-Resume Checkpoint] Previous turn was interrupted by a server restart.\n"
                f"Interrupted request: {item['user_prompt'][:800]}\n"
                + (f"Partial output before restart:\n{item['partial_content'][:1200]}\n" if item["partial_content"] else "")
            )
            new_note = f"{existing_text}\n\n{checkpoint}".strip() if existing_text else checkpoint
            agent_note_set(item["conversation_id"], new_note)
        except Exception:
            pass
    return {
        "subagent_runs": c_sub,
        "schedules": c_sched,
        "schedule_runs": c_sruns,
        "messages": c_msg,
        "interrupted_conversations": interrupted,
    }


# ------------------------------------------------------------------ Settings / KV
def get_setting(key: str, default: Any = None) -> Any:
    with _LOCK:
        conn = _connect()
        row = conn.execute("SELECT value FROM settings WHERE key = ?", (key,)).fetchone()
        if not row:
            return default
        try:
            return json.loads(row["value"])
        except ValueError:
            return row["value"]


def set_setting(key: str, value: Any) -> None:
    raw = json.dumps(value)
    with _LOCK:
        conn = _connect()
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (key, raw),
        )
        conn.commit()
    if key == "llm_connection":
        try:
            from .config import invalidate_config_cache

            invalidate_config_cache()
        except Exception:
            pass


def delete_setting(key: str) -> None:
    with _LOCK:
        conn = _connect()
        conn.execute("DELETE FROM settings WHERE key = ?", (key,))
        conn.commit()


# ------------------------------------------------------------------ Sessions
def create_session(session_id: str, *, username: str, ip: str, user_agent: str, expires_at: float) -> None:
    now = time.time()
    with _LOCK:
        conn = _connect()
        conn.execute(
            "INSERT INTO sessions (id, username, ip, user_agent, created_at, last_seen, expires_at, revoked) VALUES (?, ?, ?, ?, ?, ?, ?, 0)",
            (session_id, username, ip[:120], user_agent[:240], now, now, expires_at),
        )
        conn.commit()


def touch_session(session_id: str) -> dict[str, Any] | None:
    now = time.time()
    with _LOCK:
        cached = _SESSION_TOUCH_CACHE.get(session_id)
        if cached and now - cached[0] < _SESSION_TOUCH_TTL:
            return cached[1]
        conn = _connect()
        row = conn.execute("SELECT * FROM sessions WHERE id = ?", (session_id,)).fetchone()
        if not row or row["revoked"] or row["expires_at"] < now:
            _SESSION_TOUCH_CACHE[session_id] = (now, None)
            return None
        if now - row["last_seen"] > 30:
            conn.execute("UPDATE sessions SET last_seen = ? WHERE id = ?", (now, session_id))
            conn.commit()
        result = dict(row)
        _SESSION_TOUCH_CACHE[session_id] = (now, result)
        # keep cache bounded
        if len(_SESSION_TOUCH_CACHE) > 512:
            cutoff = now - _SESSION_TOUCH_TTL * 4
            for k in [k for k, (ts, _) in _SESSION_TOUCH_CACHE.items() if ts < cutoff]:
                _SESSION_TOUCH_CACHE.pop(k, None)
    return result


def list_sessions(username: str) -> list[dict[str, Any]]:
    now = time.time()
    with _LOCK:
        conn = _connect()
        rows = conn.execute(
            "SELECT id, username, ip, user_agent, created_at, last_seen, expires_at FROM sessions WHERE username = ? AND revoked = 0 AND expires_at > ? ORDER BY last_seen DESC",
            (username, now),
        ).fetchall()
        return [dict(r) for r in rows]


def revoke_session(session_id: str) -> bool:
    with _LOCK:
        conn = _connect()
        cur = conn.execute("UPDATE sessions SET revoked = 1 WHERE id = ?", (session_id,))
        conn.commit()
    _invalidate_session_cache(session_id)
    return cur.rowcount > 0


def revoke_other_sessions(username: str, keep_session_id: str) -> int:
    with _LOCK:
        conn = _connect()
        cur = conn.execute(
            "UPDATE sessions SET revoked = 1 WHERE username = ? AND id != ? AND revoked = 0",
            (username, keep_session_id),
        )
        conn.commit()
    _invalidate_session_cache()
    return cur.rowcount


# ------------------------------------------------------------------ Personas & Templates
def list_personas() -> list[dict[str, Any]]:
    with _LOCK:
        conn = _connect()
        rows = conn.execute("SELECT * FROM personas ORDER BY is_builtin DESC, name ASC").fetchall()
        return [dict(r, is_builtin=bool(r["is_builtin"])) for r in rows]


def get_persona(pid: str) -> dict[str, Any] | None:
    with _LOCK:
        conn = _connect()
        row = conn.execute("SELECT * FROM personas WHERE id = ?", (pid,)).fetchone()
        return dict(row, is_builtin=bool(row["is_builtin"])) if row else None


def create_persona(name: str, instructions: str) -> dict[str, Any]:
    pid = uuid.uuid4().hex[:10]
    now = time.time()
    with _LOCK:
        conn = _connect()
        conn.execute(
            "INSERT INTO personas (id, name, instructions, is_builtin, created_at) VALUES (?, ?, ?, 0, ?)",
            (pid, name.strip(), instructions, now),
        )
        conn.commit()
    return get_persona(pid)  # type: ignore[return-value]


def delete_persona(pid: str) -> bool:
    with _LOCK:
        conn = _connect()
        cur = conn.execute("DELETE FROM personas WHERE id = ? AND is_builtin = 0", (pid,))
        conn.commit()
        return cur.rowcount > 0


def list_templates() -> list[dict[str, Any]]:
    with _LOCK:
        conn = _connect()
        rows = conn.execute("SELECT * FROM templates ORDER BY is_builtin DESC, name ASC").fetchall()
        return [dict(r, is_builtin=bool(r["is_builtin"])) for r in rows]


def create_template(name: str, prompt: str) -> dict[str, Any]:
    tid = uuid.uuid4().hex[:10]
    now = time.time()
    with _LOCK:
        conn = _connect()
        conn.execute(
            "INSERT INTO templates (id, name, prompt, is_builtin, created_at) VALUES (?, ?, ?, 0, ?)",
            (tid, name.strip(), prompt, now),
        )
        conn.commit()
    return {"id": tid, "name": name.strip(), "prompt": prompt, "is_builtin": False, "created_at": now}


def delete_template(tid: str) -> bool:
    with _LOCK:
        conn = _connect()
        cur = conn.execute("DELETE FROM templates WHERE id = ? AND is_builtin = 0", (tid,))
        conn.commit()
        return cur.rowcount > 0


# ------------------------------------------------------------------ Artifacts
def list_artifacts(conversation_id: str | None = None) -> list[dict[str, Any]]:
    with _LOCK:
        conn = _connect()
        if conversation_id:
            rows = conn.execute(
                "SELECT * FROM artifacts WHERE conversation_id = ? ORDER BY created_at DESC",
                (conversation_id,),
            ).fetchall()
        else:
            rows = conn.execute("SELECT * FROM artifacts ORDER BY created_at DESC LIMIT 100").fetchall()
        return [dict(r) for r in rows]


def create_artifact(conversation_id: str, *, title: str, content: str, kind: str = "markdown") -> dict[str, Any]:
    aid = uuid.uuid4().hex[:10]
    now = time.time()
    with _LOCK:
        conn = _connect()
        conn.execute(
            "INSERT INTO artifacts (id, conversation_id, title, kind, content, created_at) VALUES (?, ?, ?, ?, ?, ?)",
            (aid, conversation_id, title.strip() or "Untitled artifact", kind, content, now),
        )
        conn.commit()
    return {"id": aid, "conversation_id": conversation_id, "title": title.strip() or "Untitled artifact", "kind": kind, "content": content, "created_at": now}


def delete_artifact(aid: str) -> bool:
    with _LOCK:
        conn = _connect()
        cur = conn.execute("DELETE FROM artifacts WHERE id = ?", (aid,))
        conn.commit()
        return cur.rowcount > 0


# ------------------------------------------------------------------ Conversations & Messages
def _sanitize_reasoning_level(val: Any) -> str:
    s = str(val or "").strip().lower()
    if s and len(s) <= 24 and all(c.isalnum() or c in ("-", "_") for c in s):
        return s
    return "medium"


def create_conversation(
    *,
    title: str = "New conversation",
    workspace: str = "",
    proxy_mode: str = "direct",
    backend: str = "primary",
    model: str = "auto",
    persona_id: str = "default",
    lightweight: bool = True,
    allow_all_tools: bool = True,
    allow_outside_reads: bool = True,
    review_file_edits: bool = True,
    mcp_servers: list[str] | None = None,
    reasoning_level: str = "medium",
) -> dict[str, Any]:
    if not workspace:
        from .config import get_default_workspace
        workspace = get_default_workspace()
    cid = uuid.uuid4().hex[:12]
    now = time.time()
    mcp_json = json.dumps(mcp_servers or [])
    r_level = _sanitize_reasoning_level(reasoning_level)
    with _LOCK:
        conn = _connect()
        conn.execute(
            """
            INSERT INTO conversations (
                id, title, workspace, proxy_mode, backend, model, persona_id,
                lightweight, allow_all_tools, allow_outside_reads, review_file_edits,
                mcp_servers_json, reasoning_level, created_at, updated_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            (
                cid, title, workspace, proxy_mode, backend, model, persona_id,
                int(lightweight), int(allow_all_tools), int(allow_outside_reads), int(review_file_edits),
                mcp_json, r_level, now, now,
            ),
        )
        conn.commit()
    return get_conversation(cid)  # type: ignore[return-value]


def list_conversations(query: str = "") -> list[dict[str, Any]]:
    q = query.strip().lower()
    with _LOCK:
        conn = _connect()
        if not q:
            rows = conn.execute(
                """
                SELECT c.*,
                       (SELECT COUNT(*) FROM messages m WHERE m.conversation_id = c.id) AS message_count
                FROM conversations c
                ORDER BY c.pinned DESC, c.updated_at DESC
                """
            ).fetchall()
        else:
            like = f"%{q}%"
            rows = conn.execute(
                """
                SELECT DISTINCT c.*,
                       (SELECT COUNT(*) FROM messages m WHERE m.conversation_id = c.id) AS message_count
                FROM conversations c
                LEFT JOIN messages m ON m.conversation_id = c.id
                WHERE LOWER(c.title) LIKE ? OR LOWER(c.workspace) LIKE ? OR LOWER(m.content) LIKE ?
                ORDER BY c.pinned DESC, c.updated_at DESC
                """,
                (like, like, like),
            ).fetchall()
        return [_row_to_conv(r) for r in rows]


def get_conversation(cid: str) -> dict[str, Any] | None:
    with _LOCK:
        conn = _connect()
        row = conn.execute("SELECT * FROM conversations WHERE id = ?", (cid,)).fetchone()
        return _row_to_conv(row) if row else None


def update_conversation(cid: str, **fields: Any) -> dict[str, Any] | None:
    allowed = {
        "title", "workspace", "proxy_mode", "backend", "model", "persona_id",
        "lightweight", "allow_all_tools", "allow_outside_reads", "review_file_edits",
        "pinned", "mcp_servers", "sdk_conversation_id", "summary", "reasoning_level",
    }
    updates: dict[str, Any] = {}
    for k, v in fields.items():
        if k not in allowed or v is None:
            continue
        if k == "mcp_servers":
            updates["mcp_servers_json"] = json.dumps(list(v))
        elif k == "reasoning_level":
            updates[k] = _sanitize_reasoning_level(v)
        elif k in ("lightweight", "allow_all_tools", "allow_outside_reads", "review_file_edits", "pinned"):
            updates[k] = int(bool(v))
        else:
            updates[k] = v
    if not updates:
        return get_conversation(cid)
    # A pure summary refresh must NOT reorder the sidebar (updated_at drives
    # list order) — stamp summary_updated_at instead and leave updated_at alone.
    if set(updates.keys()) == {"summary"}:
        updates["summary_updated_at"] = time.time()
    else:
        updates["updated_at"] = time.time()
    set_clause = ", ".join(f"{k} = ?" for k in updates)
    vals = list(updates.values()) + [cid]
    with _LOCK:
        conn = _connect()
        conn.execute(f"UPDATE conversations SET {set_clause} WHERE id = ?", vals)
        conn.commit()
    return get_conversation(cid)


def delete_conversation(cid: str) -> bool:
    with _LOCK:
        conn = _connect()
        cur = conn.execute("DELETE FROM conversations WHERE id = ?", (cid,))
        conn.execute("DELETE FROM agent_resume_notes WHERE conversation_id = ?", (cid,))
        conn.execute("DELETE FROM plan_steps WHERE conversation_id = ?", (cid,))
        conn.commit()
        return cur.rowcount > 0


def add_message(
    conversation_id: str,
    *,
    role: str,
    content: str = "",
    thoughts: str = "",
    tools: list[dict[str, Any]] | None = None,
    segments: list[dict[str, Any]] | None = None,
    usage: dict[str, Any] | None = None,
    status: str = "done",
) -> dict[str, Any]:
    mid = uuid.uuid4().hex[:12]
    now = time.time()
    tools_json = json.dumps(tools or [], ensure_ascii=False)
    segments_json = json.dumps(segments or [], ensure_ascii=False)
    usage_json = json.dumps(usage or {}, ensure_ascii=False)
    with _LOCK:
        conn = _connect()
        conn.execute(
            "INSERT INTO messages (id, conversation_id, role, content, thoughts, tools_json, segments_json, usage_json, status, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (mid, conversation_id, role, content, thoughts, tools_json, segments_json, usage_json, status, now),
        )
        conn.execute("UPDATE conversations SET updated_at = ? WHERE id = ?", (now, conversation_id))
        conn.commit()
    return {
        "id": mid, "conversation_id": conversation_id, "role": role,
        "content": content, "thoughts": thoughts, "tools": tools or [],
        "segments": segments or [], "usage": usage or {}, "status": status, "created_at": now,
    }


def update_message(
    mid: str,
    *,
    content: str | None = None,
    thoughts: str | None = None,
    tools: list[dict[str, Any]] | None = None,
    segments: list[dict[str, Any]] | None = None,
    usage: dict[str, Any] | None = None,
    status: str | None = None,
) -> None:
    updates: dict[str, Any] = {}
    if content is not None:
        updates["content"] = content
    if thoughts is not None:
        updates["thoughts"] = thoughts
    if tools is not None:
        updates["tools_json"] = json.dumps(tools, ensure_ascii=False)
    if segments is not None:
        updates["segments_json"] = json.dumps(segments, ensure_ascii=False)
    if usage is not None:
        updates["usage_json"] = json.dumps(usage, ensure_ascii=False)
    if status is not None:
        updates["status"] = status
    if not updates:
        return
    set_clause = ", ".join(f"{k} = ?" for k in updates)
    vals = list(updates.values()) + [mid]
    with _LOCK:
        conn = _connect()
        conn.execute(f"UPDATE messages SET {set_clause} WHERE id = ?", vals)
        conn.commit()


# ---------------------------------------------------------- Agent resume notes
# Conversation-scoped scratchpad for the agent: durable state that must survive
# container restarts mid-task (work in progress, next steps, pending tests).
def agent_note_get(conversation_id: str) -> dict[str, Any] | None:
    with _LOCK:
        conn = _connect()
        row = conn.execute(
            "SELECT note, updated_at FROM agent_resume_notes WHERE conversation_id = ?",
            (conversation_id,),
        ).fetchone()
        return {"note": row["note"], "updated_at": row["updated_at"]} if row else None


def agent_note_set(conversation_id: str, note: str) -> dict[str, Any]:
    now = time.time()
    with _LOCK:
        conn = _connect()
        conn.execute(
            """
            INSERT INTO agent_resume_notes (conversation_id, note, updated_at) VALUES (?, ?, ?)
            ON CONFLICT(conversation_id) DO UPDATE SET note = excluded.note, updated_at = excluded.updated_at
            """,
            (conversation_id, note, now),
        )
        conn.commit()
    return {"note": note, "updated_at": now}


def agent_note_delete(conversation_id: str) -> bool:
    with _LOCK:
        conn = _connect()
        cur = conn.execute("DELETE FROM agent_resume_notes WHERE conversation_id = ?", (conversation_id,))
        conn.commit()
        return cur.rowcount > 0


# ---------------------------------------------------------- Plan steps (v5.2.0)
# The conversation's persisted task-card plan. Rehydrated at turn start so an
# in-flight plan survives restarts/cancels/steers; `get_steps` reads it back
# for the model. One row per conversation; rows are a JSON array of
# {title, status} objects, frozen once declared (status-only updates).
def plan_steps_get(conversation_id: str) -> list[dict[str, str]]:
    with _LOCK:
        conn = _connect()
        row = conn.execute(
            "SELECT steps_json FROM plan_steps WHERE conversation_id = ?",
            (conversation_id,),
        ).fetchone()
    if not row:
        return []
    try:
        data = json.loads(row["steps_json"])
    except (ValueError, TypeError):
        return []
    return data if isinstance(data, list) else []


def plan_steps_has_open(conversation_id: str) -> bool:
    terminal = {"done", "skipped", "failed", "cancelled"}
    return any(
        str(s.get("status", "pending")).lower() not in terminal
        for s in plan_steps_get(conversation_id)
    )


def plan_steps_set(conversation_id: str, steps: list[dict[str, str]]) -> None:
    now = time.time()
    payload = json.dumps(steps, ensure_ascii=False)
    with _LOCK:
        conn = _connect()
        conn.execute(
            """
            INSERT INTO plan_steps (conversation_id, steps_json, updated_at) VALUES (?, ?, ?)
            ON CONFLICT(conversation_id) DO UPDATE SET steps_json = excluded.steps_json, updated_at = excluded.updated_at
            """,
            (conversation_id, payload, now),
        )
        conn.commit()


def plan_steps_delete(conversation_id: str) -> bool:
    with _LOCK:
        conn = _connect()
        cur = conn.execute("DELETE FROM plan_steps WHERE conversation_id = ?", (conversation_id,))
        conn.commit()
        return cur.rowcount > 0


# ---------------------------------------------------------- Parallel subagent runs
# User- or model-launched background agent turns ("subagents") that work a
# scoped prompt in their own conversation while the parent keeps going.
# Orchestrator extras: batch_id groups fan-out runs, stage carries live
# progress text, messages_json carries coordinator->worker follow-ups,
# tokens accumulates per-run usage for the session-insights view.
def subagent_run_create(
    parent_conversation_id: str,
    *,
    title: str,
    prompt: str,
    child_conversation_id: str = "",
    batch_id: str = "",
    role: str = "",
    model: str = "",
    workspace: str = "",
    source: str = "orchestrator",
) -> dict[str, Any]:
    rid = uuid.uuid4().hex[:12]
    now = time.time()
    with _LOCK:
        conn = _connect()
        conn.execute(
            "INSERT INTO subagent_runs (id, parent_conversation_id, child_conversation_id, title, prompt, status, created_at, batch_id, role, model, workspace, source) VALUES (?, ?, ?, ?, ?, 'running', ?, ?, ?, ?, ?, ?)",
            (rid, parent_conversation_id, child_conversation_id, title.strip()[:120], prompt, now, batch_id, role[:60], model[:120], workspace[:300], source[:30]),
        )
        conn.commit()
    return subagent_run_get(rid)  # type: ignore[return-value]


def subagent_run_get(rid: str) -> dict[str, Any] | None:
    with _LOCK:
        conn = _connect()
        row = conn.execute("SELECT * FROM subagent_runs WHERE id = ?", (rid,)).fetchone()
        return dict(row) if row else None


def subagent_run_update(
    rid: str,
    *,
    status: str | None = None,
    result: str | None = None,
    error: str | None = None,
    stage: str | None = None,
    tokens: int | None = None,
) -> dict[str, Any] | None:
    fields, vals = [], []
    if status is not None:
        fields.append("status = ?")
        vals.append(status)
    if result is not None:
        fields.append("result = ?")
        vals.append(result[:20000])
    if error is not None:
        fields.append("error = ?")
        vals.append(error[:4000])
    if stage is not None:
        fields.append("stage = ?")
        vals.append(stage[:200])
    if tokens is not None:
        fields.append("tokens = ?")
        vals.append(max(0, int(tokens)))
    if status in ("done", "error", "cancelled"):
        fields.append("finished_at = ?")
        vals.append(time.time())
    if not fields:
        return subagent_run_get(rid)
    vals.append(rid)
    with _LOCK:
        conn = _connect()
        conn.execute(f"UPDATE subagent_runs SET {', '.join(fields)} WHERE id = ?", vals)
        conn.commit()
    return subagent_run_get(rid)


def subagent_runs_list(parent_conversation_id: str | None = None, limit: int = 50, batch_id: str = "") -> list[dict[str, Any]]:
    with _LOCK:
        conn = _connect()
        clauses: list[str] = []
        params: list[Any] = []
        if parent_conversation_id:
            clauses.append("parent_conversation_id = ?")
            params.append(parent_conversation_id)
        if batch_id:
            clauses.append("batch_id = ?")
            params.append(batch_id)
        where = f"WHERE {' AND '.join(clauses)} " if clauses else ""
        order = "ASC" if (batch_id and not parent_conversation_id) else "DESC"
        params.append(limit)
        rows = conn.execute(
            f"SELECT * FROM subagent_runs {where}ORDER BY created_at {order} LIMIT ?",
            params,
        ).fetchall()
        return [dict(r) for r in rows]


def subagent_active_count(parent_conversation_id: str | None = None) -> int:
    with _LOCK:
        conn = _connect()
        if parent_conversation_id:
            row = conn.execute(
                "SELECT COUNT(*) AS n FROM subagent_runs WHERE status = 'running' AND parent_conversation_id = ?",
                (parent_conversation_id,),
            ).fetchone()
        else:
            row = conn.execute("SELECT COUNT(*) AS n FROM subagent_runs WHERE status = 'running'").fetchone()
        return int(row["n"]) if row else 0


def subagent_batches_list(parent_conversation_id: str | None = None, limit: int = 30) -> list[dict[str, Any]]:
    """Group runs by batch for the orchestrator's fan-out view."""
    with _LOCK:
        conn = _connect()
        if parent_conversation_id:
            rows = conn.execute(
                "SELECT batch_id, COUNT(*) AS n, SUM(tokens) AS tokens, MIN(created_at) AS started, MAX(COALESCE(finished_at, created_at)) AS ended FROM subagent_runs WHERE batch_id != '' AND parent_conversation_id = ? GROUP BY batch_id ORDER BY started DESC LIMIT ?",
                (parent_conversation_id, limit),
            ).fetchall()
        else:
            rows = conn.execute(
                "SELECT batch_id, COUNT(*) AS n, SUM(tokens) AS tokens, MIN(created_at) AS started, MAX(COALESCE(finished_at, created_at)) AS ended FROM subagent_runs WHERE batch_id != '' GROUP BY batch_id ORDER BY started DESC LIMIT ?",
                (limit,),
            ).fetchall()
        return [dict(r) for r in rows]


def subagent_run_add_message(rid: str, *, role: str, text: str) -> dict[str, Any] | None:
    """Append a coordinator/worker message to a run's steering thread atomically."""
    import json as _json

    with _LOCK:
        conn = _connect()
        row = conn.execute("SELECT messages_json FROM subagent_runs WHERE id = ?", (rid,)).fetchone()
        if not row:
            return None
        try:
            msgs = _json.loads(row["messages_json"] or "[]")
        except (TypeError, ValueError):
            msgs = []
        if not isinstance(msgs, list):
            msgs = []
        msgs.append({"role": role[:20], "text": text[:8000], "ts": time.time()})
        conn.execute("UPDATE subagent_runs SET messages_json = ? WHERE id = ?", (_json.dumps(msgs, ensure_ascii=False), rid))
        conn.commit()
    return subagent_run_get(rid)


def subagent_run_messages(rid: str) -> list[dict[str, Any]]:
    import json as _json

    run = subagent_run_get(rid)
    if not run:
        return []
    try:
        msgs = _json.loads(run.get("messages_json") or "[]")
    except (TypeError, ValueError):
        return []
    return msgs if isinstance(msgs, list) else []


def subagent_batch_stats(batch_id: str) -> dict[str, Any]:
    """Aggregate checklist stats for one fan-out batch."""
    runs = subagent_runs_list(batch_id=batch_id, limit=500)
    total = len(runs)
    done = sum(1 for r in runs if r["status"] == "done")
    failed = sum(1 for r in runs if r["status"] in ("error", "cancelled"))
    running = sum(1 for r in runs if r["status"] == "running")
    tokens = sum(int(r.get("tokens") or 0) for r in runs)
    return {
        "batch_id": batch_id,
        "total": total,
        "done": done,
        "failed": failed,
        "running": running,
        "tokens": tokens,
        "finished": done + failed >= total and total > 0,
    }


def get_messages(conversation_id: str) -> list[dict[str, Any]]:
    with _LOCK:
        conn = _connect()
        rows = conn.execute(
            "SELECT * FROM messages WHERE conversation_id = ? ORDER BY created_at ASC",
            (conversation_id,),
        ).fetchall()
        out = []
        for r in rows:
            try:
                tools = json.loads(r["tools_json"] or "[]")
            except ValueError:
                tools = []
            try:
                usage = json.loads(r["usage_json"] or "{}")
            except ValueError:
                usage = {}
            try:
                segments = json.loads(r["segments_json"] or "[]")
            except (ValueError, KeyError, IndexError):
                segments = []
            out.append({
                "id": r["id"], "conversation_id": r["conversation_id"], "role": r["role"],
                "content": r["content"], "thoughts": r["thoughts"], "tools": tools,
                "segments": segments, "usage": usage, "status": r["status"], "created_at": r["created_at"],
            })
        return out


def count_messages(conversation_id: str) -> int:
    with _LOCK:
        conn = _connect()
        row = conn.execute(
            "SELECT COUNT(*) FROM messages WHERE conversation_id = ?", (conversation_id,)
        ).fetchone()
        return int(row[0]) if row else 0


def count_messages_since(conversation_id: str, since_ts: float) -> int:
    """Messages written after a timestamp — drives sidebar-summary refresh throttling."""
    with _LOCK:
        conn = _connect()
        row = conn.execute(
            "SELECT COUNT(*) FROM messages WHERE conversation_id = ? AND created_at > ?",
            (conversation_id, float(since_ts or 0)),
        ).fetchone()
        return int(row[0]) if row else 0


def get_messages_for_summary(conversation_id: str, limit: int = 12) -> list[dict[str, Any]]:
    """Cheap tail fetch for summarization: role+content only, no JSON blob deserialization."""
    with _LOCK:
        conn = _connect()
        rows = conn.execute(
            """
            SELECT role, content FROM messages
            WHERE conversation_id = ? AND status = 'done'
            ORDER BY created_at DESC, rowid DESC LIMIT ?
            """,
            (conversation_id, max(1, int(limit))),
        ).fetchall()
        return [{"role": r["role"], "content": r["content"] or ""} for r in reversed(rows)]


def get_messages_page(
    conversation_id: str,
    *,
    limit: int = 25,
    before_id: str | None = None,
    max_tool_preview: int = 3000,
) -> dict[str, Any]:
    """Return a paginated slice of messages (newest N or N before before_id).

    Pagination happens in SQL (indexed on conversation_id+created_at) so a
    500-message conversation never deserializes 500 JSON blobs to serve 25 —
    this is the chat-load critical path and must stay instant.
    """
    with _LOCK:
        conn = _connect()
        total = conn.execute(
            "SELECT COUNT(*) FROM messages WHERE conversation_id = ?", (conversation_id,)
        ).fetchone()[0]
        end_created: float | None = None
        end_rowid: int | None = None
        if before_id:
            row = conn.execute("SELECT created_at, rowid FROM messages WHERE id = ?", (before_id,)).fetchone()
            if row:
                end_created = row["created_at"]
                end_rowid = row["rowid"]
        page_limit = max(1, limit) if limit > 0 else total or 1
        if end_created is not None and end_rowid is not None:
            rows = conn.execute(
                """
                SELECT * FROM messages
                WHERE conversation_id = ?
                  AND (created_at < ? OR (created_at = ? AND rowid < ?))
                ORDER BY created_at DESC, rowid DESC LIMIT ?
                """,
                (conversation_id, end_created, end_created, end_rowid, page_limit),
            ).fetchall()
            older = conn.execute(
                """
                SELECT COUNT(*) FROM messages
                WHERE conversation_id = ?
                  AND (created_at < ? OR (created_at = ? AND rowid < ?))
                """,
                (conversation_id, end_created, end_created, end_rowid),
            ).fetchone()[0]
        else:
            rows = conn.execute(
                """
                SELECT * FROM messages
                WHERE conversation_id = ?
                ORDER BY created_at DESC, rowid DESC LIMIT ?
                """,
                (conversation_id, page_limit),
            ).fetchall()
        sliced = [_row_to_msg(r) for r in reversed(rows)]
        if end_created is not None:
            older = max(0, older - len(sliced))
        else:
            older = total - len(sliced)

    if max_tool_preview > 0:
        for m in sliced:
            for t in m.get("tools") or []:
                res = t.get("result")
                if isinstance(res, str) and len(res) > max_tool_preview:
                    t["full_size"] = len(res)
                    t["truncated"] = True
                    t["result"] = res[:max_tool_preview]

    return {
        "messages": sliced,
        "total_messages": total,
        "has_more": max(0, older) > 0,
        "oldest_id": sliced[0]["id"] if sliced else None,
    }


def _row_to_msg(r: sqlite3.Row) -> dict[str, Any]:
    try:
        tools = json.loads(r["tools_json"] or "[]")
    except ValueError:
        tools = []
    try:
        usage = json.loads(r["usage_json"] or "{}")
    except ValueError:
        usage = {}
    try:
        segments = json.loads(r["segments_json"] or "[]")
    except (ValueError, KeyError, IndexError):
        segments = []
    return {
        "id": r["id"], "conversation_id": r["conversation_id"], "role": r["role"],
        "content": r["content"], "thoughts": r["thoughts"], "tools": tools,
        "segments": segments, "usage": usage, "status": r["status"], "created_at": r["created_at"],
    }


def get_tool_output(message_id: str, tool_id: str) -> dict[str, Any] | None:
    with _LOCK:
        conn = _connect()
        row = conn.execute("SELECT tools_json FROM messages WHERE id = ?", (message_id,)).fetchone()
        if not row:
            return None
        try:
            tools = json.loads(row["tools_json"] or "[]")
        except ValueError:
            return None
        for t in tools:
            if str(t.get("id") or "") == tool_id:
                return t
        return None


def fork_conversation(cid: str, up_to_message_id: str | None = None) -> dict[str, Any] | None:
    orig = get_conversation(cid)
    if not orig:
        return None
    msgs = get_messages(cid)
    kept = []
    for m in msgs:
        if up_to_message_id and m["id"] == up_to_message_id:
            break
        kept.append(m)
    new_conv = create_conversation(
        title=f"{orig['title']} (fork)",
        workspace=orig["workspace"],
        proxy_mode=orig["proxy_mode"],
        backend=orig.get("backend", "strata"),
        model=orig["model"],
        persona_id=orig.get("persona_id", "default"),
        lightweight=orig["lightweight"],
        allow_all_tools=orig["allow_all_tools"],
        allow_outside_reads=orig.get("allow_outside_reads", True),
        review_file_edits=orig.get("review_file_edits", True),
        mcp_servers=orig.get("mcp_servers", []),
    )
    for m in kept:
        add_message(
            new_conv["id"],
            role=m["role"], content=m["content"], thoughts=m["thoughts"],
            tools=m["tools"], usage=m.get("usage"), segments=m.get("segments"), status=m["status"],
        )
    return new_conv


def delete_last_turn(cid: str) -> str | None:
    msgs = get_messages(cid)
    if not msgs:
        return None
    to_delete: list[str] = []
    prompt: str | None = None
    if msgs[-1]["role"] == "assistant":
        to_delete.append(msgs[-1]["id"])
        msgs = msgs[:-1]
    if msgs and msgs[-1]["role"] == "user":
        prompt = msgs[-1]["content"]
        to_delete.append(msgs[-1]["id"])
    if to_delete:
        with _LOCK:
            conn = _connect()
            for mid in to_delete:
                conn.execute("DELETE FROM messages WHERE id = ?", (mid,))
            conn.commit()
    return prompt


def _row_to_conv(row: sqlite3.Row) -> dict[str, Any]:
    d = dict(row)
    d["lightweight"] = bool(d.get("lightweight", 1))
    d["allow_all_tools"] = bool(d.get("allow_all_tools", 1))
    d["allow_outside_reads"] = bool(d.get("allow_outside_reads", 1))
    d["review_file_edits"] = bool(d.get("review_file_edits", 1))
    d["pinned"] = bool(d.get("pinned", 0))
    d.setdefault("backend", "strata")
    d.setdefault("persona_id", "default")
    d["reasoning_level"] = _sanitize_reasoning_level(d.get("reasoning_level"))
    try:
        d["mcp_servers"] = json.loads(d.pop("mcp_servers_json", "[]") or "[]")
    except ValueError:
        d["mcp_servers"] = []
    return d


# ------------------------------------------------------------------ Passkeys (WebAuthn)
def add_passkey(*, cred_id: str, username: str, name: str, public_key: str, sign_count: int = 0, transports: list[str] | None = None) -> dict[str, Any]:
    now = time.time()
    with _LOCK:
        conn = _connect()
        conn.execute(
            "INSERT OR REPLACE INTO passkeys (id, username, name, public_key, sign_count, transports_json, created_at, last_used_at) VALUES (?, ?, ?, ?, ?, ?, ?, NULL)",
            (cred_id, username, name.strip() or "Passkey", public_key, int(sign_count), json.dumps(transports or []), now),
        )
        conn.commit()
    return get_passkey(cred_id)  # type: ignore[return-value]


def get_passkey(cred_id: str) -> dict[str, Any] | None:
    with _LOCK:
        conn = _connect()
        row = conn.execute("SELECT * FROM passkeys WHERE id = ?", (cred_id,)).fetchone()
        if not row:
            return None
        d = dict(row)
        d["transports"] = json.loads(d.pop("transports_json", "[]") or "[]")
        return d


def list_passkeys(username: str) -> list[dict[str, Any]]:
    with _LOCK:
        conn = _connect()
        rows = conn.execute("SELECT * FROM passkeys WHERE username = ? ORDER BY created_at DESC", (username,)).fetchall()
        out = []
        for r in rows:
            d = dict(r)
            d["transports"] = json.loads(d.pop("transports_json", "[]") or "[]")
            out.append(d)
        return out


def update_passkey_usage(cred_id: str, sign_count: int) -> None:
    with _LOCK:
        conn = _connect()
        conn.execute("UPDATE passkeys SET sign_count = ?, last_used_at = ? WHERE id = ?", (int(sign_count), time.time(), cred_id))
        conn.commit()


def delete_passkey(cred_id: str) -> bool:
    with _LOCK:
        conn = _connect()
        cur = conn.execute("DELETE FROM passkeys WHERE id = ?", (cred_id,))
        conn.commit()
        return cur.rowcount > 0


# ------------------------------------------------------------------ Scheduled Agent Jobs
def list_schedules() -> list[dict[str, Any]]:
    with _LOCK:
        conn = _connect()
        rows = conn.execute("SELECT * FROM schedules ORDER BY created_at DESC").fetchall()
        return [dict(r, enabled=bool(r["enabled"])) for r in rows]


def get_schedule(sid: str) -> dict[str, Any] | None:
    with _LOCK:
        conn = _connect()
        row = conn.execute("SELECT * FROM schedules WHERE id = ?", (sid,)).fetchone()
        return dict(row, enabled=bool(row["enabled"])) if row else None


def create_schedule(
    *,
    name: str,
    cron_expr: str,
    prompt: str = "",
    workspace: str = "",
    backend: str = "primary",
    persona_id: str = "homelab-ops",
    enabled: bool = True,
    next_run_at: float | None = None,
    steps: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    if not workspace:
        from .config import get_default_workspace
        workspace = get_default_workspace()
    sid = uuid.uuid4().hex[:10]
    now = time.time()
    steps_json = json.dumps(steps or [], ensure_ascii=False)
    with _LOCK:
        conn = _connect()
        conn.execute(
            """
            INSERT INTO schedules (
                id, name, cron_expr, prompt, workspace, backend, persona_id, enabled, next_run_at, created_at, steps_json
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            (sid, name.strip(), cron_expr.strip(), prompt, workspace, backend, persona_id, int(enabled), next_run_at, now, steps_json),
        )
        conn.commit()
    return get_schedule(sid)  # type: ignore[return-value]


def update_schedule(sid: str, **fields: Any) -> dict[str, Any] | None:
    allowed = {"name", "cron_expr", "prompt", "workspace", "backend", "persona_id", "enabled", "last_run_at", "last_status", "last_output", "last_conversation_id", "next_run_at", "steps_json"}
    updates: dict[str, Any] = {}
    for k, v in fields.items():
        if k not in allowed or v is None:
            continue
        updates[k] = int(bool(v)) if k == "enabled" else v
    if not updates:
        return get_schedule(sid)
    set_clause = ", ".join(f"{k} = ?" for k in updates)
    vals = list(updates.values()) + [sid]
    with _LOCK:
        conn = _connect()
        conn.execute(f"UPDATE schedules SET {set_clause} WHERE id = ?", vals)
        conn.commit()
    return get_schedule(sid)


def delete_schedule(sid: str) -> bool:
    with _LOCK:
        conn = _connect()
        conn.execute("DELETE FROM schedule_runs WHERE schedule_id = ?", (sid,))
        cur = conn.execute("DELETE FROM schedules WHERE id = ?", (sid,))
        conn.commit()
        return cur.rowcount > 0


# ------------------------------------------------------------------ Automation Run History
def create_schedule_run(
    *,
    schedule_id: str,
    schedule_name: str,
    conversation_id: str = "",
    status: str = "running",
    summary: str = "",
    output: str = "",
) -> dict[str, Any]:
    rid = uuid.uuid4().hex[:12]
    now = time.time()
    with _LOCK:
        conn = _connect()
        conn.execute(
            """
            INSERT INTO schedule_runs (
                id, schedule_id, schedule_name, conversation_id, status, started_at, finished_at, summary, output
            ) VALUES (?, ?, ?, ?, ?, ?, NULL, ?, ?)
            """,
            (rid, schedule_id, schedule_name, conversation_id, status, now, summary[:1000], output[:8000]),
        )
        conn.commit()
        row = conn.execute("SELECT * FROM schedule_runs WHERE id = ?", (rid,)).fetchone()
    return dict(row) if row else {}


def update_schedule_run(run_id: str, **fields: Any) -> dict[str, Any] | None:
    allowed = {"conversation_id", "status", "finished_at", "summary", "output"}
    updates = {k: v for k, v in fields.items() if k in allowed and v is not None}
    if not updates:
        with _LOCK:
            row = _connect().execute("SELECT * FROM schedule_runs WHERE id = ?", (run_id,)).fetchone()
            return dict(row) if row else None
    if "summary" in updates:
        updates["summary"] = str(updates["summary"])[:1000]
    if "output" in updates:
        updates["output"] = str(updates["output"])[:8000]
    set_clause = ", ".join(f"{k} = ?" for k in updates)
    vals = list(updates.values()) + [run_id]
    with _LOCK:
        conn = _connect()
        conn.execute(f"UPDATE schedule_runs SET {set_clause} WHERE id = ?", vals)
        conn.commit()
        row = conn.execute("SELECT * FROM schedule_runs WHERE id = ?", (run_id,)).fetchone()
    return dict(row) if row else None


def list_schedule_runs(schedule_id: str | None = None, limit: int = 100) -> list[dict[str, Any]]:
    lim = max(1, min(int(limit), 500))
    with _LOCK:
        conn = _connect()
        if schedule_id:
            rows = conn.execute(
                "SELECT * FROM schedule_runs WHERE schedule_id = ? ORDER BY started_at DESC LIMIT ?",
                (schedule_id, lim),
            ).fetchall()
        else:
            rows = conn.execute(
                "SELECT * FROM schedule_runs ORDER BY started_at DESC LIMIT ?",
                (lim,),
            ).fetchall()
    return [dict(r) for r in rows]


# ------------------------------------------------------------------ Conversation Context Snippet (Drag & Drop)
def build_conversation_context_snippet(cid: str, max_chars: int = 8000) -> dict[str, Any] | None:
    conv = get_conversation(cid)
    if not conv:
        return None
    msgs = get_messages(cid)
    parts: list[str] = [
        f"Conversation: {conv.get('title') or 'Untitled'} (id={cid})",
        f"Workspace: {conv.get('workspace') or ''}",
    ]
    if conv.get("summary"):
        parts.append(f"Summary: {conv['summary']}")
    parts.append("")
    budget = max(500, max_chars - sum(len(p) + 1 for p in parts))
    exchanges: list[str] = []
    used = 0
    # Include most recent messages first, then reverse back to chronological order
    for m in reversed(msgs):
        role = "User" if m.get("role") == "user" else "Assistant"
        text = (m.get("content") or "").strip()
        if not text:
            continue
        if len(text) > 1600:
            text = text[:1600] + "…"
        entry = f"{role}: {text}"
        if used + len(entry) + 2 > budget and exchanges:
            break
        exchanges.append(entry)
        used += len(entry) + 2
    exchanges.reverse()
    parts.extend(exchanges)
    snippet = "\n".join(parts).strip()
    return {
        "id": cid,
        "title": conv.get("title") or "Untitled",
        "summary": conv.get("summary") or "",
        "workspace": conv.get("workspace") or "",
        "message_count": len(msgs),
        "snippet": snippet,
    }


def backup_sqlite_to_file(dest_path: Path) -> None:
    """Safely back up the SQLite DB using a dedicated read connection (never closing _POOL)."""
    src = sqlite3.connect(str(DB_PATH), check_same_thread=False)
    dst = sqlite3.connect(str(dest_path))
    try:
        src.execute("PRAGMA busy_timeout=5000;")
        src.backup(dst)
    finally:
        dst.close()
        src.close()


# ---------------------------------------------------------------------------
# Deterministic workflows: a workflow is an ordered plan of steps; each step
# runs either directly in a conversation or as a subagent (1..n agents).
# ---------------------------------------------------------------------------

def workflow_create(
    parent_conversation_id: str,
    *,
    title: str = "",
    steps: list[dict[str, Any]],
) -> dict[str, Any]:
    """Persist a workflow + its normalized steps in one transaction."""
    wid = uuid.uuid4().hex[:10]
    now = time.time()
    with _LOCK:
        conn = _connect()
        conn.execute(
            "INSERT INTO workflows (id, parent_conversation_id, title, spec_json, status, created_at) VALUES (?, ?, ?, ?, 'running', ?)",
            (wid, parent_conversation_id, title.strip()[:120], json.dumps(steps, ensure_ascii=False), now),
        )
        for i, s in enumerate(steps):
            conn.execute(
                """
                INSERT INTO workflow_steps (id, workflow_id, step_no, title, prompt, status, level, depends_on_json, use_subagent, exec_mode, on_error, max_retries)
                VALUES (?, ?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?, ?)
                """,
                (
                    uuid.uuid4().hex[:12],
                    wid,
                    i + 1,
                    str(s.get("title") or "")[:120],
                    str(s.get("prompt") or ""),
                    int(s.get("level") or 0),
                    json.dumps(s.get("depends_on") or []),
                    int(bool(s.get("use_subagent"))),
                    str(s.get("exec") or "auto"),
                    str(s.get("on_error") or "stop"),
                    int(s.get("max_retries") or 0),
                ),
            )
        conn.commit()
    return workflow_get(wid)  # type: ignore[return-value]


def workflow_get(wid: str) -> dict[str, Any] | None:
    with _LOCK:
        conn = _connect()
        row = conn.execute("SELECT * FROM workflows WHERE id = ?", (wid,)).fetchone()
    return dict(row) if row else None


def workflow_update(wid: str, **fields: Any) -> dict[str, Any] | None:
    allowed = {"status", "title", "finished_at"}
    updates = {k: v for k, v in fields.items() if k in allowed and v is not None}
    if not updates:
        return workflow_get(wid)
    set_clause = ", ".join(f"{k} = ?" for k in updates)
    vals = list(updates.values()) + [wid]
    with _LOCK:
        conn = _connect()
        conn.execute(f"UPDATE workflows SET {set_clause} WHERE id = ?", vals)
        conn.commit()
    return workflow_get(wid)


def workflows_list(parent_conversation_id: str | None = None, limit: int = 50, status: str = "") -> list[dict[str, Any]]:
    clauses: list[str] = []
    params: list[Any] = []
    if parent_conversation_id:
        clauses.append("parent_conversation_id = ?")
        params.append(parent_conversation_id)
    if status:
        clauses.append("status = ?")
        params.append(status)
    where = f" WHERE {' AND '.join(clauses)}" if clauses else ""
    with _LOCK:
        conn = _connect()
        rows = conn.execute(
            f"SELECT * FROM workflows{where} ORDER BY created_at DESC LIMIT ?",
            params + [limit],
        ).fetchall()
    return [dict(r) for r in rows]


def workflow_steps_list(wid: str) -> list[dict[str, Any]]:
    with _LOCK:
        conn = _connect()
        rows = conn.execute(
            "SELECT * FROM workflow_steps WHERE workflow_id = ? ORDER BY step_no ASC", (wid,)
        ).fetchall()
    return [dict(r) for r in rows]


def workflow_step_get(wid: str, step_no: int) -> dict[str, Any] | None:
    with _LOCK:
        conn = _connect()
        row = conn.execute(
            "SELECT * FROM workflow_steps WHERE workflow_id = ? AND step_no = ?", (wid, step_no)
        ).fetchone()
    return dict(row) if row else None


def workflow_step_update(
    wid: str,
    step_no: int,
    *,
    status: str | None = None,
    result: str | None = None,
    error: str | None = None,
    run_id: str | None = None,
    child_conversation_id: str | None = None,
    attempt: int | None = None,
    tokens: int | None = None,
    steer_text: str | None = None,
    log_append: str | None = None,
) -> dict[str, Any] | None:
    fields: list[str] = []
    vals: list[Any] = []
    if status is not None:
        fields.append("status = ?")
        vals.append(status)
        if status in ("running",) :
            fields.append("started_at = COALESCE(started_at, ?)")
            vals.append(time.time())
        if status in ("done", "error", "cancelled", "skipped"):
            fields.append("finished_at = ?")
            vals.append(time.time())
    if result is not None:
        fields.append("result = ?")
        vals.append(result[:20000])
    if error is not None:
        fields.append("error = ?")
        vals.append(error[:4000])
    if run_id is not None:
        fields.append("run_id = ?")
        vals.append(run_id)
    if child_conversation_id is not None:
        fields.append("child_conversation_id = ?")
        vals.append(child_conversation_id)
    if attempt is not None:
        fields.append("attempt = ?")
        vals.append(attempt)
    if tokens is not None:
        fields.append("tokens = ?")
        vals.append(tokens)
    if steer_text is not None:
        fields.append("steer_text = ?")
        vals.append(steer_text[:2000])
    if log_append is not None:
        # Ring-buffer the step log so long runs cannot grow the row unboundedly.
        with _LOCK:
            conn = _connect()
            row = conn.execute(
                "SELECT log FROM workflow_steps WHERE workflow_id = ? AND step_no = ?", (wid, step_no)
            ).fetchone()
        old = (row["log"] if row else "") or ""
        merged = (old + "\n" + log_append).strip("\n")
        lines = merged.splitlines()[-40:]
        fields.append("log = ?")
        vals.append("\n".join(lines))
    if not fields:
        return workflow_step_get(wid, step_no)
    vals += [wid, step_no]
    with _LOCK:
        conn = _connect()
        conn.execute(f"UPDATE workflow_steps SET {', '.join(fields)} WHERE workflow_id = ? AND step_no = ?", vals)
        conn.commit()
    return workflow_step_get(wid, step_no)


def workflow_delete(wid: str) -> bool:
    with _LOCK:
        conn = _connect()
        conn.execute("DELETE FROM workflow_steps WHERE workflow_id = ?", (wid,))
        cur = conn.execute("DELETE FROM workflows WHERE id = ?", (wid,))
        conn.commit()
        return cur.rowcount > 0


def workflow_stats(wid: str) -> dict[str, Any]:
    steps = workflow_steps_list(wid)
    total = len(steps)
    done = sum(1 for s in steps if s["status"] == "done")
    failed = sum(1 for s in steps if s["status"] in ("error", "cancelled"))
    running = sum(1 for s in steps if s["status"] == "running")
    pending = sum(1 for s in steps if s["status"] == "pending")
    tokens = sum(int(s.get("tokens") or 0) for s in steps)
    return {
        "workflow_id": wid,
        "total": total,
        "done": done,
        "failed": failed,
        "running": running,
        "pending": pending,
        "tokens": tokens,
        "finished": done + failed + sum(1 for s in steps if s["status"] == "skipped") >= total and total > 0,
    }
# ---------------------------------------------------------------------------
# Workflow templates: saved step plans that can be re-launched on demand or
# scheduled on a cron (a scheduled workflow schedule carries the steps and the
# engine launches a fresh workflow per firing).
# ---------------------------------------------------------------------------

def wf_template_create(*, name: str, steps: list[dict[str, Any]]) -> dict[str, Any]:
    tid = uuid.uuid4().hex[:10]
    now = time.time()
    with _LOCK:
        conn = _connect()
        conn.execute(
            "INSERT INTO workflow_templates (id, name, steps_json, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
            (tid, str(name).strip()[:120], json.dumps(steps or [], ensure_ascii=False), now, now),
        )
        conn.commit()
    return wf_template_get(tid)  # type: ignore[return-value]


def wf_template_get(tid: str) -> dict[str, Any] | None:
    with _LOCK:
        conn = _connect()
        row = conn.execute("SELECT * FROM workflow_templates WHERE id = ?", (tid,)).fetchone()
    if not row:
        return None
    out = dict(row)
    try:
        out["steps"] = json.loads(out.pop("steps_json") or "[]")
    except ValueError:
        out["steps"] = []
    return out


def wf_templates_list(limit: int = 100) -> list[dict[str, Any]]:
    with _LOCK:
        conn = _connect()
        rows = conn.execute(
            "SELECT * FROM workflow_templates ORDER BY updated_at DESC LIMIT ?", (limit,)
        ).fetchall()
    out: list[dict[str, Any]] = []
    for row in rows:
        item = dict(row)
        try:
            item["steps"] = json.loads(item.pop("steps_json") or "[]")
        except ValueError:
            item["steps"] = []
        out.append(item)
    return out


def wf_template_update(tid: str, *, name: str | None = None, steps: list[dict[str, Any]] | None = None) -> dict[str, Any] | None:
    fields: list[str] = ["updated_at = ?"]
    vals: list[Any] = [time.time()]
    if name is not None:
        fields.append("name = ?")
        vals.append(str(name).strip()[:120])
    if steps is not None:
        fields.append("steps_json = ?")
        vals.append(json.dumps(steps, ensure_ascii=False))
    vals.append(tid)
    with _LOCK:
        conn = _connect()
        conn.execute(f"UPDATE workflow_templates SET {', '.join(fields)} WHERE id = ?", vals)
        conn.commit()
    return wf_template_get(tid)


def wf_template_delete(tid: str) -> bool:
    with _LOCK:
        conn = _connect()
        cur = conn.execute("DELETE FROM workflow_templates WHERE id = ?", (tid,))
        conn.commit()
        return cur.rowcount > 0
