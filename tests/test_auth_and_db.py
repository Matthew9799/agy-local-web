from __future__ import annotations

import json
import sqlite3
import sys
import time
from pathlib import Path
from types import SimpleNamespace

import pytest
from fastapi import HTTPException
from starlette.requests import Request

from app import auth, db


def _make_request(headers: dict[str, str] | None = None) -> Request:
    raw_headers = [
        (k.lower().encode("latin-1"), v.encode("latin-1"))
        for k, v in (headers or {}).items()
    ]
    scope = {
        "type": "http",
        "method": "POST",
        "path": "/api/test",
        "scheme": "https",
        "headers": raw_headers,
        "client": ("127.0.0.1", 12345),
        "server": ("agy.example.com", 443),
    }
    return Request(scope)


def test_auth_session_dependencies_and_helpers():
    token, _sid = auth.create_session_token("matt")
    req_bearer = _make_request({"Authorization": f"Bearer {token}"})
    sess = auth.require_session(req_bearer, agy_local_session=None)
    assert sess["u"] == "matt"
    assert auth.require_auth(sess=sess, request=req_bearer) == "matt"
    assert auth.get_current_user(_make_request(), agy_local_session=token) == "matt"

    with pytest.raises(HTTPException) as exc:
        auth.require_session(_make_request(), agy_local_session="bad.token")
    assert exc.value.status_code == 401

    assert auth._b64u_decode(auth._b64u_encode(b"hello-passkey")) == b"hello-passkey"

    rp_id, origin = auth.get_rp_info(
        _make_request({"x-forwarded-host": "chat.home.arpa:8443", "x-forwarded-proto": "https"})
    )
    assert rp_id == "chat.home.arpa"
    assert origin == "https://chat.home.arpa:8443"


def test_auth_challenge_store_and_passkey_flows(monkeypatch):
    auth._WEBAUTHN_CHALLENGES.clear()
    auth._store_challenge("expired", b"old")
    # Force expiry
    auth._WEBAUTHN_CHALLENGES["expired"] = (b"old", time.time() - auth._CHALLENGE_TTL - 5)
    auth._store_challenge("fresh", b"new-chal")
    assert "expired" not in auth._WEBAUTHN_CHALLENGES
    assert auth._pop_challenge("fresh") == b"new-chal"
    assert auth._pop_challenge("missing") is None

    auth._WEBAUTHN_CHALLENGES["stale"] = (b"stale", time.time() - auth._CHALLENGE_TTL - 10)
    assert auth._pop_challenge("stale") is None

    # Fake webauthn module so tests don't depend on browser authenticator cryptography
    fake_webauthn = SimpleNamespace(
        generate_registration_options=lambda **kw: SimpleNamespace(challenge=b"reg-chal-123", kw=kw),
        options_to_json=lambda opts: json.dumps({"challenge": auth._b64u_encode(opts.challenge)}),
        verify_registration_response=lambda **kw: SimpleNamespace(
            credential_id=b"cred-id-1",
            credential_public_key=b"pub-key-1",
            sign_count=1,
        ),
        generate_authentication_options=lambda **kw: SimpleNamespace(challenge=b"auth-chal-123", kw=kw),
        verify_authentication_response=lambda **kw: SimpleNamespace(new_sign_count=2),
    )
    fake_structs = SimpleNamespace(
        AuthenticatorSelectionCriteria=lambda **kw: kw,
        PublicKeyCredentialDescriptor=lambda **kw: kw,
        ResidentKeyRequirement=SimpleNamespace(PREFERRED="preferred"),
        UserVerificationRequirement=SimpleNamespace(PREFERRED="preferred"),
    )
    monkeypatch.setitem(sys.modules, "webauthn", fake_webauthn)
    monkeypatch.setitem(sys.modules, "webauthn.helpers", SimpleNamespace(structs=fake_structs))
    monkeypatch.setitem(sys.modules, "webauthn.helpers.structs", fake_structs)

    req = _make_request({"host": "localhost:8090", "x-forwarded-proto": "http"})

    # No passkey yet -> begin_passkey_login raises ValueError
    with pytest.raises(ValueError, match="No passkeys registered"):
        auth.begin_passkey_login("matt", req)

    # Expired registration challenge -> ValueError
    with pytest.raises(ValueError, match="expired"):
        auth.complete_passkey_registration("matt", "My Key", {"response": {}}, req)

    reg_opts = auth.begin_passkey_registration("matt", req)
    assert reg_opts["challenge"] == auth._b64u_encode(b"reg-chal-123")

    stored = auth.complete_passkey_registration(
        "matt",
        "MacBook TouchID",
        {"response": {"transports": ["internal"]}},
        req,
    )
    cred_id = auth._b64u_encode(b"cred-id-1")
    assert stored["id"] == cred_id
    assert stored["transports"] == ["internal"]

    # Second registration exercises exclude_credentials mapping
    reg_opts2 = auth.begin_passkey_registration("matt", req)
    assert "challenge" in reg_opts2

    # Expired login challenge
    with pytest.raises(ValueError, match="expired"):
        auth.complete_passkey_login("matt", "bad-id", {"id": cred_id}, req)

    login_opts = auth.begin_passkey_login("matt", req)
    cid = login_opts["challenge_id"]

    # Unknown credential
    with pytest.raises(ValueError, match="Unknown passkey"):
        auth.complete_passkey_login("matt", cid, {"id": "wrong-id"}, req)

    # Valid login
    login_opts2 = auth.begin_passkey_login("matt", req)
    authed_user = auth.complete_passkey_login("matt", login_opts2["challenge_id"], {"id": cred_id}, req)
    assert authed_user == "matt"
    updated = db.get_passkey(cred_id)
    assert updated and updated["sign_count"] == 2
    assert db.delete_passkey(cred_id) is True
    assert db.delete_passkey(cred_id) is False


def test_db_messages_pagination_fork_schedules_and_backup(tmp_path: Path):
    conv = db.create_conversation(title="Paginated", workspace=str(tmp_path))
    cid = conv["id"]

    m1 = db.add_message(
        cid,
        role="user",
        content="First",
        tools=[{"name": "bash", "result": "x" * 5000}],
        segments=[{"type": "text", "text": "First"}],
        usage={"input_tokens": 10},
    )
    m2 = db.add_message(cid, role="assistant", content="Second")
    m3 = db.add_message(cid, role="user", content="Third")

    db.update_message(m2["id"])  # no-op path
    db.update_message(
        m2["id"],
        content="Second updated",
        thoughts="Thinking...",
        tools=[{"name": "read", "result": "ok"}],
        segments=[{"type": "text", "text": "Second updated"}],
        usage={"output_tokens": 42},
        status="done",
    )

    page1 = db.get_messages_page(cid, limit=2)
    assert page1["total_messages"] == 3
    assert page1["has_more"] is True
    assert [m["id"] for m in page1["messages"]] == [m2["id"], m3["id"]]

    page0 = db.get_messages_page(cid, limit=2, before_id=m2["id"], max_tool_preview=100)
    assert page0["has_more"] is False
    assert len(page0["messages"]) == 1
    tool = page0["messages"][0]["tools"][0]
    assert tool["truncated"] is True
    assert tool["full_size"] == 5000
    assert len(tool["result"]) == 100

    # Fork conversation
    forked = db.fork_conversation(cid, up_to_message_id=m2["id"])
    assert forked["id"] != cid
    forked_msgs = db.get_messages(forked["id"])
    assert len(forked_msgs) == 1

    # Passkey helpers
    pk = db.add_passkey(cred_id="pk-1", username="matt", name="Yubi", public_key="abc", sign_count=0, transports=["usb"])
    assert pk["id"] == "pk-1"
    assert len(db.list_passkeys("matt")) == 1
    db.update_passkey_usage("pk-1", 5)
    assert db.get_passkey("pk-1")["sign_count"] == 5
    assert db.delete_passkey("pk-1") is True

    # Schedules CRUD
    sched = db.create_schedule(
        name="Nightly Audit",
        cron_expr="0 2 * * *",
        prompt="Check disk usage",
        workspace=str(tmp_path),
        enabled=True,
    )
    assert sched["enabled"] is True
    assert db.get_schedule(sched["id"])["name"] == "Nightly Audit"
    assert any(s["id"] == sched["id"] for s in db.list_schedules())

    assert db.update_schedule(sched["id"])["name"] == "Nightly Audit"  # no-op
    upd = db.update_schedule(sched["id"], enabled=False, last_status="ok", last_output="all clear")
    assert upd and upd["enabled"] is False and upd["last_status"] == "ok"
    assert db.delete_schedule(sched["id"]) is True
    assert db.delete_schedule(sched["id"]) is False

    # SQLite backup
    backup_file = tmp_path / "backup.sqlite"
    db.backup_sqlite_to_file(backup_file)
    assert backup_file.exists()
    conn = sqlite3.connect(str(backup_file))
    try:
        cnt = conn.execute("SELECT COUNT(*) FROM conversations").fetchone()[0]
        assert cnt >= 2
    finally:
        conn.close()
