"""Edge-case tests pushing auth and db toward 100% line coverage."""

from __future__ import annotations

import base64
import json
import sqlite3
import time
from pathlib import Path

import pytest
from fastapi import HTTPException
from starlette.requests import Request

from app import auth, db


def _req(headers: dict[str, str] | None = None, client=("10.0.0.1", 1)) -> Request:
    scope = {
        "type": "http",
        "method": "GET",
        "path": "/",
        "scheme": "http",
        "headers": [(k.lower().encode(), v.encode()) for k, v in (headers or {}).items()],
        "client": client,
        "server": ("h", 80),
    }
    return Request(scope)


# ------------------------------------------------------------------ auth: IPs & rate limit
def test_client_ip_resolution():
    # Trusted loopback proxy honours X-Forwarded-For; untrusted peer ignores spoofed XFF
    assert auth.get_client_ip(_req({"X-Forwarded-For": "1.1.1.1, 2.2.2.2"}, client=("127.0.0.1", 1234))) == "1.1.1.1"
    assert auth.get_client_ip(_req({"X-Forwarded-For": "1.1.1.1, 2.2.2.2"})) == "10.0.0.1"
    assert auth.get_client_ip(_req()) == "10.0.0.1"
    assert auth.get_client_ip(_req(client=None)) == "unknown"


def test_rate_limit_window_expiry_and_lockout(monkeypatch):
    ip = "9.9.9.9"
    auth.clear_login_failures(ip)
    now = [1000.0]
    monkeypatch.setattr(auth.time, "monotonic", lambda: now[0])
    for _ in range(auth.LOGIN_MAX_FAILURES):
        auth.record_login_failure(ip)
    with pytest.raises(HTTPException) as exc:
        auth.check_login_rate_limit(ip)
    assert exc.value.status_code == 429 and "Retry-After" in exc.value.headers
    # Move past the window -> old failures are pruned
    now[0] += auth.LOGIN_WINDOW_SECONDS + 1
    auth.check_login_rate_limit(ip)
    assert len(auth._LOGIN_FAILURES[ip]) == 0


# ------------------------------------------------------------------ auth: secret & credentials
def test_secret_from_env_and_file(monkeypatch, tmp_path):
    monkeypatch.setattr(auth, "_CACHED_SECRET", None)
    monkeypatch.setenv("AGY_WEB_SECRET", "env-secret")
    assert auth._get_secret() == b"env-secret"
    assert auth._get_secret() == b"env-secret"  # cached

    monkeypatch.setattr(auth, "_CACHED_SECRET", None)
    monkeypatch.delenv("AGY_WEB_SECRET")
    monkeypatch.setenv("AGY_WEB_DB_PATH", str(tmp_path / "sub" / "x.db"))
    monkeypatch.setattr(auth.os, "chmod", lambda *a: (_ for _ in ()).throw(OSError("ro fs")))
    generated = auth._get_secret()
    secret_file = tmp_path / "sub" / ".agy_web_secret"
    assert secret_file.read_text() == generated.decode()

    # Existing file is reused
    monkeypatch.setattr(auth, "_CACHED_SECRET", None)
    secret_file.write_text("from-file")
    assert auth._get_secret() == b"from-file"


def test_initial_credentials_generated_when_none_configured(monkeypatch, capsys):
    db.delete_setting("password_hash")
    monkeypatch.delenv("AGY_WEB_PASSWORD", raising=False)
    monkeypatch.delenv("AGY_WEB_PASSWORD_HASH", raising=False)
    auth.ensure_initial_credentials()
    out = capsys.readouterr().out
    assert "First-run credentials generated" in out
    assert str(db.get_setting("password_hash")).startswith("pbkdf2_sha256:")


def test_verify_password_variants(monkeypatch):
    db.delete_setting("password_hash")
    user = auth.get_default_username()
    monkeypatch.setenv("AGY_WEB_PASSWORD", "")
    monkeypatch.setenv("AGY_WEB_PASSWORD_HASH", "")
    assert auth.verify_password(user, "anything") is False  # nothing stored
    assert auth.verify_password("someone-else", "x") is False

    # Legacy "$"-separated hash
    salt = b"0123456789abcdef"
    dk = auth.hashlib.pbkdf2_hmac("sha256", b"legacy-pass", salt, 1000)
    legacy = f"pbkdf2_sha256$1000${base64.b64encode(salt).decode()}${base64.b64encode(dk).decode()}"
    monkeypatch.setenv("AGY_WEB_PASSWORD_HASH", legacy)
    assert auth.verify_password(user, "legacy-pass") is True
    assert auth.verify_password(user, "nope") is False

    # Malformed hash
    monkeypatch.setenv("AGY_WEB_PASSWORD_HASH", "pbkdf2_sha256:notanumber:@@:@@")
    assert auth.verify_password(user, "x") is False

    # Plain-text env password
    monkeypatch.setenv("AGY_WEB_PASSWORD_HASH", "")
    monkeypatch.setenv("AGY_WEB_PASSWORD", "plain")
    assert auth.verify_password(user, "plain") is True

    monkeypatch.setenv("AGY_WEB_USERNAME", "   ")
    assert auth.get_default_username() == "admin"


def test_set_new_password_too_short():
    with pytest.raises(ValueError):
        auth.set_new_password("short")


def test_totp_helpers():
    secret = "JBSWY3DPEHPK3PXP"
    assert auth.verify_totp_code(secret, "12345") is False
    assert auth.verify_totp_code(secret, "") is False
    code = auth._totp_at(secret, int(time.time() // 30))
    assert auth.verify_totp_code(secret, f"{code[:3]} {code[3:]}") is True
    assert auth.verify_totp_code(secret, "000000" if code != "000000" else "111111", window=0) is False
    db.set_setting("totp_secret", secret)
    assert auth.get_totp_secret() == secret
    assert "issuer=Antigravity%20Local" in auth.build_totp_uri("me", secret)
    assert auth.render_qr_svg("otpauth://x").lstrip().startswith("<svg")


def test_session_token_rejections(monkeypatch):
    token, sid = auth.create_session_token("u1")
    assert auth.verify_session_token(None) is None
    assert auth.verify_session_token("nodot") is None
    raw, sig = token.rsplit(".", 1)
    assert auth.verify_session_token(f"{raw}.{'0' * len(sig)}") is None

    # Revoked server-side session
    db.revoke_session(sid)
    assert auth.verify_session_token(token) is None

    # Expired payload (validly signed)
    payload = {"sid": "", "u": "u1", "iat": 1, "exp": 2}
    raw_exp = base64.urlsafe_b64encode(json.dumps(payload).encode()).decode()
    sig_exp = auth.hmac.new(auth._get_secret(), raw_exp.encode(), auth.hashlib.sha256).hexdigest()
    assert auth.verify_session_token(f"{raw_exp}.{sig_exp}") is None

    # Stateless payload without sid is accepted
    payload_ok = {"u": "u1", "iat": 1, "exp": int(time.time()) + 60}
    raw_ok = base64.urlsafe_b64encode(json.dumps(payload_ok).encode()).decode()
    sig_ok = auth.hmac.new(auth._get_secret(), raw_ok.encode(), auth.hashlib.sha256).hexdigest()
    assert auth.verify_session_token(f"{raw_ok}.{sig_ok}")["u"] == "u1"

    # Signed garbage payload -> decode error swallowed
    raw_bad = base64.urlsafe_b64encode(b"not json").decode()
    sig_bad = auth.hmac.new(auth._get_secret(), raw_bad.encode(), auth.hashlib.sha256).hexdigest()
    assert auth.verify_session_token(f"{raw_bad}.{sig_bad}") is None


# ------------------------------------------------------------------ db
def test_init_db_migrates_legacy_schema(monkeypatch, tmp_path):
    legacy = tmp_path / "legacy.db"
    conn = sqlite3.connect(legacy)
    conn.executescript(
        """
        CREATE TABLE conversations (
            id TEXT PRIMARY KEY, title TEXT NOT NULL, workspace TEXT NOT NULL,
            proxy_mode TEXT NOT NULL DEFAULT 'direct', model TEXT NOT NULL DEFAULT 'auto',
            lightweight INTEGER NOT NULL DEFAULT 1, allow_all_tools INTEGER NOT NULL DEFAULT 1,
            sdk_conversation_id TEXT, created_at REAL NOT NULL, updated_at REAL NOT NULL
        );
        CREATE TABLE messages (
            id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, role TEXT NOT NULL,
            content TEXT NOT NULL DEFAULT '', thoughts TEXT NOT NULL DEFAULT '',
            tools_json TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL DEFAULT 'done',
            created_at REAL NOT NULL
        );
        """
    )
    conn.commit()
    conn.close()
    monkeypatch.setattr(db, "DB_PATH", legacy)
    db.init_db()
    conn = sqlite3.connect(legacy)
    conv_cols = {r[1] for r in conn.execute("PRAGMA table_info(conversations)")}
    msg_cols = {r[1] for r in conn.execute("PRAGMA table_info(messages)")}
    conn.close()
    assert {"mcp_servers_json", "backend", "persona_id", "pinned", "allow_outside_reads", "review_file_edits"} <= conv_cols
    assert {"usage_json", "segments_json"} <= msg_cols


def _raw_exec(sql: str, params: tuple = ()) -> None:
    conn = sqlite3.connect(db.DB_PATH)
    conn.execute(sql, params)
    conn.commit()
    conn.close()


def test_settings_non_json_value_and_delete():
    _raw_exec("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)", ("rawkey", "not-json{"))
    assert db.get_setting("rawkey") == "not-json{"
    db.delete_setting("rawkey")
    assert db.get_setting("rawkey", "dflt") == "dflt"


def test_touch_session_states():
    now = time.time()
    db.create_session("s-exp", username="u", ip="", user_agent="", expires_at=now - 10)
    assert db.touch_session("s-exp") is None
    db.create_session("s-old", username="u", ip="", user_agent="", expires_at=now + 1000)
    _raw_exec("UPDATE sessions SET last_seen = ? WHERE id = ?", (now - 120, "s-old"))
    sess = db.touch_session("s-old")
    assert sess is not None
    conn = sqlite3.connect(db.DB_PATH)
    last_seen = conn.execute("SELECT last_seen FROM sessions WHERE id='s-old'").fetchone()[0]
    conn.close()
    assert last_seen > now - 5


def test_conversation_search_update_and_corrupt_rows(tmp_path):
    c = db.create_conversation(title="Alpha Project", workspace=str(tmp_path))
    db.add_message(c["id"], role="user", content="needle in haystack")
    assert [x["id"] for x in db.list_conversations(query="NEEDLE")] == [c["id"]]
    assert db.list_conversations(query="zzz-none") == []

    upd = db.update_conversation(c["id"], mcp_servers=("a", "b"), pinned=1, allow_all_tools=0, bogus="x", title=None)
    assert upd["mcp_servers"] == ["a", "b"] and upd["pinned"] is True and upd["allow_all_tools"] is False
    assert db.update_conversation(c["id"], bogus=1)["id"] == c["id"]

    _raw_exec("UPDATE conversations SET mcp_servers_json = ? WHERE id = ?", ("{bad", c["id"]))
    assert db.get_conversation(c["id"])["mcp_servers"] == []

    m = db.add_message(c["id"], role="assistant", content="x", tools=[{"id": "t1", "result": "r"}])
    _raw_exec("UPDATE messages SET tools_json='{bad', usage_json='{bad', segments_json='{bad' WHERE id = ?", (m["id"],))
    got = next(x for x in db.get_messages(c["id"]) if x["id"] == m["id"])
    assert got["tools"] == [] and got["usage"] == {} and got["segments"] == []

    assert db.get_tool_output("missing-msg", "t1") is None
    assert db.get_tool_output(m["id"], "t1") is None  # corrupt json
    m2 = db.add_message(c["id"], role="assistant", content="y", tools=[{"id": "t9"}])
    assert db.get_tool_output(m2["id"], "nope") is None
    assert db.get_tool_output(m2["id"], "t9") == {"id": "t9"}


def test_fork_missing_delete_last_turn_and_artifacts(tmp_path):
    assert db.fork_conversation("nope") is None
    c = db.create_conversation(title="T", workspace=str(tmp_path))
    assert db.delete_last_turn(c["id"]) is None
    db.add_message(c["id"], role="user", content="q1")
    assert db.delete_last_turn(c["id"]) == "q1"
    assert db.get_messages(c["id"]) == []

    db.create_artifact(conversation_id=c["id"], title="A", content="body", kind="markdown")
    assert len(db.list_artifacts()) >= 1
    assert len(db.list_artifacts(c["id"])) == 1


def test_create_schedule_defaults_workspace(monkeypatch, tmp_path):
    monkeypatch.setenv("AGY_DEFAULT_WORKSPACE", str(tmp_path))
    s = db.create_schedule(name="N", cron_expr="* * * * *", prompt="p")
    assert s["workspace"] == str(tmp_path)
