"""Functional tests for SQLite db layer and FastAPI HTTP endpoints."""

from __future__ import annotations

from fastapi.testclient import TestClient

from app import auth, db
from app.main import app


def test_db_conversations_messages_fork_and_delete_last_turn():
    c = db.create_conversation(title="Test Chat", model="local-model", workspace="/tmp")
    cid = c["id"]

    m1 = db.add_message(cid, role="user", content="Hello")
    m2 = db.add_message(cid, role="assistant", content="Hi there", tools=[{"id": "t1", "name": "read", "result": "ok"}])
    db.add_message(cid, role="user", content="Followup")

    msgs = db.get_messages(cid)
    assert len(msgs) == 3
    assert db.get_tool_output(m2["id"], "t1")["result"] == "ok"

    # Fork up to m2 (exclusive of m2 -> keeps m1)
    forked = db.fork_conversation(cid, up_to_message_id=m2["id"])
    assert forked is not None
    assert len(db.get_messages(forked["id"])) == 1

    # Delete last turn from original
    db.delete_last_turn(cid)
    assert len(db.get_messages(cid)) == 2
    assert db.get_messages(cid)[-1]["id"] == m2["id"]
    assert m1["id"] != m2["id"]

    assert db.delete_conversation(cid) is True
    assert db.get_conversation(cid) is None


def test_db_personas_templates_artifacts_and_sessions():
    p = db.create_persona("Reviewer", "Be strict")
    assert len(db.list_personas()) >= 1
    assert db.delete_persona(p["id"]) is True

    t = db.create_template("Audit", "Audit this repo")
    assert len(db.list_templates()) >= 1
    assert db.delete_template(t["id"]) is True

    c = db.create_conversation(title="Art Chat")
    a = db.create_artifact(c["id"], title="Report", content="# Summary")
    assert len(db.list_artifacts(c["id"])) == 1
    assert db.delete_artifact(a["id"]) is True

    db.create_session("s1", username="testadmin", ip="127.0.0.1", user_agent="pytest", expires_at=9999999999.0)
    assert db.touch_session("s1") is not None
    assert len(db.list_sessions("testadmin")) == 1
    assert db.revoke_session("s1") is True


def test_api_health_auth_and_crud_endpoints():
    with TestClient(app) as client:
        # Health is public
        r_health = client.get("/api/health")
        assert r_health.status_code == 200
        assert r_health.json()["ok"] is True

        # Protected endpoints reject unauthenticated requests
        assert client.get("/api/conversations").status_code == 401
        assert client.get("/api/personas").status_code == 401

        # Login with wrong password -> 401
        r_bad = client.post("/api/auth/login", json={"username": "testadmin", "password": "wrong"})
        assert r_bad.status_code == 401

        # Login with valid password -> 200 + session cookie
        r_login = client.post("/api/auth/login", json={"username": "testadmin", "password": "TestPassword123!"})
        assert r_login.status_code == 200
        assert auth.SESSION_COOKIE_NAME in r_login.cookies

        # Conversations CRUD
        r_conv = client.post("/api/conversations", json={"title": "API Conv"})
        assert r_conv.status_code == 200
        cid = r_conv.json()["conversation"]["id"]

        r_list = client.get("/api/conversations")
        assert r_list.status_code == 200
        assert any(x["id"] == cid for x in r_list.json()["conversations"])

        # Personas & Templates
        assert client.post("/api/personas", json={"name": "P1", "instructions": "Do X"}).status_code == 200
        assert client.post("/api/templates", json={"name": "T1", "prompt": "Run Y"}).status_code == 200

        # Logout invalidates session
        assert client.post("/api/auth/logout").status_code == 200
        assert client.get("/api/conversations").status_code == 401
