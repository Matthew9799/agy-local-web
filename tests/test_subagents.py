"""Parallel subagent feature: DB CRUD, settings, launch gating, API surface."""

from __future__ import annotations

import asyncio
from pathlib import Path

import pytest

from app import db
from app.agent_manager import AgentManager, manager


# ------------------------------------------------------------------ DB layer
def test_subagent_run_crud(tmp_path: Path):
    conv = db.create_conversation(title="Parent", workspace=str(tmp_path))
    run = db.subagent_run_create(conv["id"], title="Task A", prompt="do thing", child_conversation_id="child123")
    assert run["status"] == "running"
    assert run["child_conversation_id"] == "child123"
    assert db.subagent_active_count() == 1
    assert db.subagent_active_count(conv["id"]) == 1

    upd = db.subagent_run_update(run["id"], status="done", result="finished ok")
    assert upd["status"] == "done" and upd["finished_at"] is not None
    assert db.subagent_active_count() == 0

    runs = db.subagent_runs_list(conv["id"])
    assert len(runs) == 1 and runs[0]["id"] == run["id"]
    # Result truncation guard
    big = db.subagent_run_create(conv["id"], title="Big", prompt="p")
    db.subagent_run_update(big["id"], status="done", result="x" * 30000)
    assert len(db.subagent_run_get(big["id"])["result"]) == 20000


def test_subagent_settings_defaults_disabled():
    db.set_setting("subagents_enabled", False)
    assert AgentManager.subagents_enabled() is False
    db.set_setting("subagents_max_parallel", "5")
    assert AgentManager.subagent_max_parallel() == 5
    db.set_setting("subagents_max_parallel", 99)
    assert AgentManager.subagent_max_parallel() == 8  # clamped
    db.set_setting("subagents_max_parallel", None)
    assert AgentManager.subagent_max_parallel() == 2  # fallback


# ------------------------------------------------------------------ launch gating
@pytest.mark.asyncio
async def test_launch_subagent_disabled_and_capacity(monkeypatch, tmp_path: Path):
    from app import agent_manager as am
    monkeypatch.setattr(am.push, "fire_and_forget_push", lambda *a, **kw: None)
    conv = db.create_conversation(title="Launch Parent", workspace=str(tmp_path))

    # Disabled -> RuntimeError
    db.set_setting("subagents_enabled", False)
    with pytest.raises(RuntimeError, match="disabled"):
        await manager.launch_subagent(conv["id"], "work")

    # Enabled but capacity full -> RuntimeError
    db.set_setting("subagents_enabled", True)
    db.set_setting("subagents_max_parallel", 1)
    db.subagent_run_create(conv["id"], title="Occupied", prompt="busy")  # status=running counts toward cap
    with pytest.raises(RuntimeError, match="capacity"):
        await manager.launch_subagent(conv["id"], "work")

    # Free the slot, stub the turn machinery, launch for real
    db.subagent_run_update(db.subagent_runs_list(conv["id"])[0]["id"], status="done")
    started: list[str] = []

    class FakeTurn:
        def __init__(self, cid):
            self.cid = cid
            self.task = asyncio.sleep(0)

    def fake_start(cid, prompt):
        started.append(cid)
        return FakeTurn(cid), False

    monkeypatch.setattr(manager, "start_or_queue", fake_start)
    run = await manager.launch_subagent(conv["id"], "parallel task", title="Worker 1")
    assert run["title"] == "Worker 1"
    assert run["status"] == "running"
    assert started and started[0] == run["child_conversation_id"]
    child = db.get_conversation(run["child_conversation_id"])
    assert child is not None and child["title"] == "Worker 1"

    # Watcher should settle the run as done (no assistant messages -> empty result)
    await asyncio.sleep(0.01)
    assert db.subagent_run_get(run["id"])["status"] == "done"


# ------------------------------------------------------------------ HTTP surface
def test_subagent_api_endpoints():
    from fastapi.testclient import TestClient

    from app.main import app

    with TestClient(app) as client:
        # login
        r = client.post("/api/auth/login", json={"username": "testadmin", "password": "TestPassword123!"})
        assert r.status_code == 200, r.text

        r = client.get("/api/subagents/settings")
        assert r.status_code == 200
        body = r.json()
        assert body["enabled"] is False and 1 <= body["max_parallel"] <= 8

        r = client.put("/api/subagents/settings", json={"enabled": True, "max_parallel": 3})
        assert r.status_code == 200 and r.json()["enabled"] is True and r.json()["max_parallel"] == 3

        r = client.get("/api/subagents")
        assert r.status_code == 200 and "runs" in r.json()

        conv = db.create_conversation(title="API Parent")
        r = client.post(f"/api/conversations/{conv['id']}/subagents", json={"prompt": "api work"})
        # capacity may be free; either launched or 409 with capacity message — both valid
        assert r.status_code in (200, 409), r.text
        if r.status_code == 200:
            rid = r.json()["run"]["id"]
            r2 = client.post(f"/api/subagents/{rid}/cancel")
            assert r2.status_code == 200

        # unknown run -> 404
        assert client.post("/api/subagents/nope123/cancel").status_code == 404
        # missing conversation -> 404
        assert client.post("/api/conversations/zzz/subagents", json={"prompt": "x"}).status_code == 404

        # restore disabled default so other suites are unaffected
        client.put("/api/subagents/settings", json={"enabled": False})
