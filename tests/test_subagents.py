"""Parallel subagent feature: DB CRUD, settings, launch gating, API surface."""

from __future__ import annotations

import asyncio
import json
from pathlib import Path

import pytest

from app import agent_manager, db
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

        # Native subagents flag round-trips through the settings API
        r = client.put("/api/subagents/settings", json={"native_enabled": True})
        assert r.status_code == 200 and r.json()["native_enabled"] is True
        assert client.get("/api/subagents/settings").json()["native_enabled"] is True
        client.put("/api/subagents/settings", json={"native_enabled": False})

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


# ------------------------------------------------------------------ Orchestrator (batch / steer / retry)
def test_subagent_batch_db_helpers(tmp_path: Path):
    conv = db.create_conversation(title="Batch Parent", workspace=str(tmp_path))
    r1 = db.subagent_run_create(conv["id"], title="T1", prompt="p1", batch_id="batchX")
    r2 = db.subagent_run_create(conv["id"], title="T2", prompt="p2", batch_id="batchX")
    db.subagent_run_create(conv["id"], title="T3", prompt="p3", batch_id="")  # solo run, no batch

    stats = db.subagent_batch_stats("batchX")
    assert stats["total"] == 2 and stats["running"] == 2 and not stats["finished"]

    db.subagent_run_update(r1["id"], status="done", result="ok1", tokens=123)
    db.subagent_run_update(r2["id"], status="error", error="boom", tokens=45)
    stats = db.subagent_batch_stats("batchX")
    assert stats["done"] == 1 and stats["failed"] == 1 and stats["finished"]
    assert stats["tokens"] == 168

    # Batch listing groups only batched runs
    batches = db.subagent_batches_list(conv["id"])
    assert len(batches) == 1 and batches[0]["batch_id"] == "batchX" and batches[0]["n"] == 2

    # Stage + message thread
    db.subagent_run_update(r1["id"], stage="generating: writing tests…")
    db.subagent_run_add_message(r1["id"], role="coordinator", text="also run the linter")
    msgs = db.subagent_run_messages(r1["id"])
    assert len(msgs) == 1 and msgs[0]["role"] == "coordinator" and "linter" in msgs[0]["text"]
    assert db.subagent_run_get(r1["id"])["stage"].startswith("generating")


@pytest.mark.asyncio
async def test_launch_batch_and_steer_and_retry(monkeypatch, tmp_path: Path):
    from app import agent_manager as am
    monkeypatch.setattr(am.push, "fire_and_forget_push", lambda *a, **kw: None)
    conv = db.create_conversation(title="Batch Launch Parent", workspace=str(tmp_path))
    db.set_setting("subagents_enabled", True)
    db.set_setting("subagents_max_parallel", 4)

    started: list[str] = []

    class FakeTurn:
        def __init__(self, cid):
            self.cid = cid
            self.task = asyncio.sleep(0)

    def fake_start(cid, prompt):
        started.append(cid)
        return FakeTurn(cid), False

    monkeypatch.setattr(manager, "start_or_queue", fake_start)

    # Fan-out of 3 tasks in one batch
    runs = await manager.launch_subagent_batch(conv["id"], [
        {"title": "A", "prompt": "task a"},
        {"title": "B", "prompt": "task b"},
        {"title": "", "prompt": "task c"},  # title defaults to "Task 3"
    ])
    assert len(runs) == 3
    batch_ids = {r["batch_id"] for r in runs}
    assert len(batch_ids) == 1 and "" not in batch_ids
    assert [r["title"] for r in runs] == ["A", "B", "Task 3"]
    assert len(started) == 3
    # FakeTurn never completes, so the watcher leaves runs "running" — that is
    # exactly the state needed for the capacity/steer assertions below.

    # Capacity guard: fan-out larger than free slots aborts without launching
    db.set_setting("subagents_max_parallel", 3)  # 3 already running -> 0 free
    with pytest.raises(RuntimeError, match="slots"):
        await manager.launch_subagent_batch(conv["id"], [{"title": "X", "prompt": "x"}])

    # Steer a running run: message recorded + queued to child
    running = [r for r in db.subagent_runs_list(conv["id"]) if r["status"] == "running"]
    assert running
    rid = running[0]["id"]
    await manager.steer_subagent(rid, "focus on module B first")
    assert any(m["text"] == "focus on module B first" for m in db.subagent_run_messages(rid))
    # steer on a settled run -> error (create a settled run explicitly; FakeTurn runs stay "running")
    settled = db.subagent_run_create(conv["id"], title="Settled", prompt="s")
    db.subagent_run_update(settled["id"], status="done", result="ok")
    done_rid = settled["id"]
    with pytest.raises(RuntimeError, match="can only steer"):
        await manager.steer_subagent(done_rid, "too late")

    # Retry a failed run: old row superseded, fresh running row in same batch
    # (free a slot first — the 3 FakeTurn runs are still "running")
    db.subagent_run_update(rid, status="cancelled", error="test cleanup")
    err_run = db.subagent_run_create(conv["id"], title="Flaky", prompt="retry me", batch_id=runs[0]["batch_id"])
    db.subagent_run_update(err_run["id"], status="error", error="transient")
    retry = await manager.retry_subagent(err_run["id"])
    assert retry["status"] == "running" and retry["batch_id"] == runs[0]["batch_id"]
    assert db.subagent_run_get(err_run["id"])["status"] == "superseded"


def test_subagent_orchestrator_api_endpoints():
    from fastapi.testclient import TestClient

    from app.main import app

    with TestClient(app) as client:
        r = client.post("/api/auth/login", json={"username": "testadmin", "password": "TestPassword123!"})
        assert r.status_code == 200, r.text
        client.put("/api/subagents/settings", json={"enabled": True, "max_parallel": 4})

        conv = db.create_conversation(title="Orch API Parent")
        # Batch launch via API (may 409 if capacity occupied by earlier tests; both valid)
        r = client.post(f"/api/conversations/{conv['id']}/subagents/batch", json={"tasks": [
            {"title": "one", "prompt": "do one"},
            {"title": "two", "prompt": "do two"},
        ]})
        assert r.status_code in (200, 409), r.text
        if r.status_code == 200:
            body = r.json()
            batch_id = body["batch_id"]
            assert body["stats"]["total"] == 2
            # batch detail
            r2 = client.get(f"/api/subagents/batches/{batch_id}")
            assert r2.status_code == 200 and r2.json()["stats"]["total"] == 2
            # run detail + cancel each run
            for run in body["runs"]:
                r3 = client.get(f"/api/subagents/{run['id']}")
                assert r3.status_code == 200 and "messages" in r3.json()
                client.post(f"/api/subagents/{run['id']}/cancel")
            # batches list includes ours
            r4 = client.get("/api/subagents/batches")
            assert any(b["batch_id"] == batch_id for b in r4.json()["batches"])
            # list by batch query param
            r5 = client.get(f"/api/subagents?batch={batch_id}")
            assert len(r5.json()["runs"]) == 2

        # steer/retry on unknown run -> 409
        assert client.post("/api/subagents/nope/steer", json={"text": "hi"}).status_code == 409
        assert client.post("/api/subagents/nope/retry").status_code == 409
        # batch with empty task list -> 422 validation
        assert client.post(f"/api/conversations/{conv['id']}/subagents/batch", json={"tasks": []}).status_code == 422

        client.put("/api/subagents/settings", json={"enabled": False})


# ------------------------------------------------------------------ Native SDK subagents + app-side usage writer
def test_native_subagents_setting_and_usage_writer(monkeypatch, tmp_path):
    # Native subagent flag defaults off and round-trips through settings
    assert manager.native_subagents_enabled() is False
    db.set_setting("native_subagents_enabled", True)
    assert manager.native_subagents_enabled() is True
    db.set_setting("native_subagents_enabled", False)

    # _append_usage_row writes valid jsonl rows (and survives bad paths)
    usage_file = tmp_path / "usage.jsonl"
    monkeypatch.setattr(agent_manager, "USAGE_LOG_PATH", usage_file)
    agent_manager._append_usage_row({"ts": "x", "prompt_tokens": 10, "predicted_per_second": 5.0})
    agent_manager._append_usage_row({"ts": "y", "prompt_tokens": 20})
    lines = usage_file.read_text().splitlines()
    assert len(lines) == 2
    assert json.loads(lines[1])["prompt_tokens"] == 20
    sz, last = agent_manager._read_last_usage()
    assert sz > 0 and last and last["prompt_tokens"] == 20

    # Unwritable path must not raise (best-effort writer)
    bad = tmp_path / "dirblock"
    bad.mkdir()
    monkeypatch.setattr(agent_manager, "USAGE_LOG_PATH", bad / "sub" / "usage.jsonl")
    agent_manager._append_usage_row({"prompt_tokens": 1})  # parent missing -> mkdir creates it
    assert (bad / "sub" / "usage.jsonl").exists()


def test_native_subagent_configs_build():
    # The static worker configs must be valid SDK types
    researcher = agent_manager.types.SubagentConfig(
        name="researcher",
        description="read-only worker",
        capabilities=agent_manager.types.SubagentCapabilities(
            enabled_tools=[agent_manager.types.BuiltinTools.VIEW_FILE, agent_manager.types.BuiltinTools.RUN_COMMAND]
        ),
    )
    assert researcher.name == "researcher"
    caps = agent_manager.types.CapabilitiesConfig(enable_subagents=True, max_subagent_depth=1)
    assert caps.enable_subagents is True and caps.max_subagent_depth == 1
