"""Postgres-backed session and fixture helpers for Playwright E2E tests (v5.15.0)."""

from __future__ import annotations

import base64
import hashlib
import hmac
import json
import os
import secrets
import threading
import time
import uuid
from pathlib import Path
from typing import Any

import psycopg
from psycopg.rows import dict_row

SESSION_COOKIE_NAME = "agy_local_session"
SESSION_TTL_SECONDS = 7 * 24 * 3600

PG_URL = os.environ.get("AGY_PG_TEST_URL") or os.environ.get("AGY_PG_URL") or "postgres://agy:agytest@127.0.0.1:54329/agy"
PG_SCHEMA = os.environ.get("AGY_PG_SCHEMA") or "public"
DB_PATH = Path(os.environ.get("AGY_DATA_DIR") or "/data")
_LOCK = threading.RLock()


def _connect() -> psycopg.Connection:
    conn = psycopg.connect(PG_URL, row_factory=dict_row, autocommit=False)
    if PG_SCHEMA and PG_SCHEMA != "public":
        with conn.cursor() as cur:
            cur.execute(f'CREATE SCHEMA IF NOT EXISTS "{PG_SCHEMA}"')
            cur.execute(f'SET search_path TO "{PG_SCHEMA}"')
        conn.commit()
    return conn


def drop_schema(schema: str | None = None) -> None:
    target = schema or PG_SCHEMA
    if not target or target == "public":
        return
    with psycopg.connect(PG_URL, autocommit=True) as conn:
        with conn.cursor() as cur:
            cur.execute(f'DROP SCHEMA IF EXISTS "{target}" CASCADE')


def init_settings_table() -> None:
    """Create the settings table ahead of spawning the Rust server."""
    with _LOCK:
        with _connect() as conn:
            with conn.cursor() as cur:
                cur.execute(
                    """
                    CREATE TABLE IF NOT EXISTS settings (
                        key TEXT PRIMARY KEY,
                        value TEXT NOT NULL DEFAULT ''
                    )
                    """
                )
            conn.commit()


def get_setting(key: str, default: Any = None) -> Any:
    with _LOCK:
        with _connect() as conn:
            with conn.cursor() as cur:
                cur.execute("SELECT value FROM settings WHERE key = %s", (key,))
                row = cur.fetchone()
                if not row:
                    return default
                try:
                    return json.loads(row["value"])
                except ValueError:
                    return row["value"]


def set_setting(key: str, value: Any) -> None:
    raw = json.dumps(value)
    with _LOCK:
        with _connect() as conn:
            with conn.cursor() as cur:
                cur.execute(
                    "INSERT INTO settings (key, value) VALUES (%s, %s) "
                    "ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                    (key, raw),
                )
            conn.commit()


def delete_setting(key: str) -> None:
    with _LOCK:
        with _connect() as conn:
            with conn.cursor() as cur:
                cur.execute("DELETE FROM settings WHERE key = %s", (key,))
            conn.commit()


def hash_password(password: str, salt: bytes | None = None) -> str:
    salt = salt or os.urandom(16)
    dk = hashlib.pbkdf2_hmac("sha256", password.encode("utf-8"), salt, 200_000)
    return f"pbkdf2_sha256:200000:{base64.b64encode(salt).decode()}:{base64.b64encode(dk).decode()}"


def _get_secret() -> bytes:
    env_sec = os.environ.get("AGY_WEB_SECRET", "").strip()
    if env_sec:
        return env_sec.encode("utf-8")
    secret_file = (DB_PATH if DB_PATH.is_dir() else DB_PATH.parent) / ".agy_web_secret"
    secret_file.parent.mkdir(parents=True, exist_ok=True)
    secret = ""
    if secret_file.exists():
        secret = secret_file.read_text(encoding="utf-8").strip()
    if not secret:
        secret = secrets.token_hex(32)
        secret_file.write_text(secret, encoding="utf-8")
        try:
            os.chmod(secret_file, 0o600)
        except OSError:
            pass
    return secret.encode("utf-8")


def create_session_token(username: str, *, ip: str = "", user_agent: str = "") -> tuple[str, str]:
    """Mint an HMAC-signed session cookie matching `src/auth/session.rs`."""
    sid = secrets.token_hex(16)
    now = time.time()
    exp = int(now) + SESSION_TTL_SECONDS
    with _LOCK:
        with _connect() as conn:
            with conn.cursor() as cur:
                cur.execute(
                    "INSERT INTO sessions (id, username, ip, user_agent, created_at, last_seen, expires_at, revoked) "
                    "VALUES (%s, %s, %s, %s, %s, %s, %s, 0)",
                    (sid, username, ip[:120], user_agent[:240], now, now, float(exp)),
                )
            conn.commit()
    payload = {"sid": sid, "u": username, "iat": int(now), "exp": exp}
    raw = base64.urlsafe_b64encode(json.dumps(payload, separators=(",", ":")).encode("utf-8")).decode("ascii")
    sig = hmac.new(_get_secret(), raw.encode("ascii"), hashlib.sha256).hexdigest()
    return f"{raw}.{sig}", sid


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
        with _connect() as conn:
            with conn.cursor() as cur:
                cur.execute(
                    "INSERT INTO messages (id, conversation_id, role, content, thoughts, tools_json, segments_json, usage_json, status, created_at) "
                    "VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s, %s)",
                    (mid, conversation_id, role, content, thoughts, tools_json, segments_json, usage_json, status, now),
                )
                cur.execute("UPDATE conversations SET updated_at = %s WHERE id = %s", (now, conversation_id))
            conn.commit()
    return {
        "id": mid,
        "conversation_id": conversation_id,
        "role": role,
        "content": content,
        "thoughts": thoughts,
        "tools": tools or [],
        "segments": segments or [],
        "usage": usage or {},
        "status": status,
        "created_at": now,
    }


def workflow_step_get(wid: str, step_no: int) -> dict[str, Any] | None:
    with _LOCK:
        with _connect() as conn:
            with conn.cursor() as cur:
                cur.execute(
                    "SELECT * FROM workflow_steps WHERE workflow_id = %s AND step_no = %s",
                    (wid, step_no),
                )
                row = cur.fetchone()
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
        fields.append("status = %s")
        vals.append(status)
        if status == "running":
            fields.append("started_at = COALESCE(started_at, %s)")
            vals.append(time.time())
        if status in ("done", "error", "cancelled", "skipped"):
            fields.append("finished_at = %s")
            vals.append(time.time())
    if result is not None:
        fields.append("result = %s")
        vals.append(result[:20000])
    if error is not None:
        fields.append("error = %s")
        vals.append(error[:4000])
    if run_id is not None:
        fields.append("run_id = %s")
        vals.append(run_id)
    if child_conversation_id is not None:
        fields.append("child_conversation_id = %s")
        vals.append(child_conversation_id)
    if attempt is not None:
        fields.append("attempt = %s")
        vals.append(attempt)
    if tokens is not None:
        fields.append("tokens = %s")
        vals.append(tokens)
    if steer_text is not None:
        fields.append("steer_text = %s")
        vals.append(steer_text[:4000])
    if log_append:
        fields.append("log = right(log || %s, 20000)")
        vals.append(log_append)
    if not fields:
        return workflow_step_get(wid, step_no)
    vals.extend([wid, step_no])
    with _LOCK:
        with _connect() as conn:
            with conn.cursor() as cur:
                cur.execute(
                    f"UPDATE workflow_steps SET {', '.join(fields)} WHERE workflow_id = %s AND step_no = %s",
                    vals,
                )
            conn.commit()
    return workflow_step_get(wid, step_no)
