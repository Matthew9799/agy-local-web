"""Workflow templates + scheduled workflows: DB CRUD, API, schedule executor."""

from __future__ import annotations

import asyncio
import json
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest
from fastapi.testclient import TestClient

from app import db, main


def _client():
    from fastapi.testclient import TestClient as TC

    from app.main import app

    return TC(app)


def _login(client: TestClient) -> None:
    r = client.post("/api/auth/login", json={"username": "testadmin", "password": "TestPassword123!"})
    assert r.status_code == 200, r.text


STEPS = [
    {"prompt": "scan the repo", "title": "Scan", "level": 0},
    {"prompt": "summarize {{prev}}", "title": "Report", "level": 1},
]


# ------------------------------------------------------------------ DB layer
def test_wf_template_crud(tmp_path: Path):
    tpl = db.wf_template_create(name="Audit pipeline", steps=STEPS)
    assert tpl["name"] == "Audit pipeline"
    assert len(tpl["steps"]) == 2
    assert tpl["steps"][0]["prompt"] == "scan the repo"

    got = db.wf_template_get(tpl["id"])
    assert got and got["id"] == tpl["id"]

    lst = db.wf_templates_list()
    assert any(t["id"] == tpl["id"] for t in lst)

    upd = db.wf_template_update(tpl["id"], name="Renamed", steps=[{"prompt": "single step"}])
    assert upd["name"] == "Renamed"
    assert len(upd["steps"]) == 1

    assert db.wf_template_delete(tpl["id"])
    assert db.wf_template_get(tpl["id"]) is None
    assert not db.wf_template_delete(tpl["id"])


def test_wf_template_list_handles_bad_json(tmp_path: Path, monkeypatch):
    tpl = db.wf_template_create(name="x", steps=STEPS)
    # corrupt the stored JSON: list must degrade gracefully, not raise
    with db._LOCK:
        conn = db._connect()
        conn.execute("UPDATE workflow_templates SET steps_json = ? WHERE id = ?", ("{not json", tpl["id"]))
        conn.commit()
    lst = db.wf_templates_list()
    item = next(t for t in lst if t["id"] == tpl["id"])
    assert item["steps"] == []


# ----------------------------------------------------------------- API layer
def test_template_api_end_to_end(tmp_path: Path):
    client = _client()
    _login(client)
    conv = db.create_conversation(title="Tpl API", workspace=str(tmp_path))

    # create
    r = client.post("/api/workflow-templates", json={"name": "Nightly audit", "steps": STEPS})
    assert r.status_code == 200, r.text
    tid = r.json()["template"]["id"]
    assert len(r.json()["template"]["steps"]) == 2

    # list + detail
    r = client.get("/api/workflow-templates")
    assert r.status_code == 200
    assert any(t["id"] == tid for t in r.json()["templates"])
    r = client.get(f"/api/workflow-templates/{tid}")
    assert r.status_code == 200
    assert r.json()["template"]["name"] == "Nightly audit"

    # update
    r = client.patch(f"/api/workflow-templates/{tid}", json={"name": "Nightly audit v2"})
    assert r.status_code == 200
    assert r.json()["template"]["name"] == "Nightly audit v2"

    # invalid spec on create -> 422
    r = client.post("/api/workflow-templates", json={"name": "Bad", "steps": [{"prompt": "a", "depends_on": [2]}]})
    assert r.status_code == 422

    # launch into a conversation (subagents off -> direct fallback path)
    db.set_setting("subagents_enabled", False)
    r = client.post(f"/api/workflow-templates/{tid}/launch", json={"conversation_id": conv["id"]})
    assert r.status_code == 200, r.text
    wid = r.json()["workflow"]["id"]
    assert r.json()["workflow"]["title"] == "Nightly audit v2"

    # launch errors: unknown template / unknown conversation
    r = client.post("/api/workflow-templates/nope/launch", json={"conversation_id": conv["id"]})
    assert r.status_code == 404
    r = client.post(f"/api/workflow-templates/{tid}/launch", json={"conversation_id": "ghost"})
    assert r.status_code == 404

    # delete
    r = client.delete(f"/api/workflow-templates/{tid}")
    assert r.status_code == 200
    r = client.get(f"/api/workflow-templates/{tid}")
    assert r.status_code == 404
    r = client.delete(f"/api/workflow-templates/{tid}")
    assert r.status_code == 404


def test_template_api_validation(tmp_path: Path):
    client = _client()
    _login(client)
    r = client.post("/api/workflow-templates", json={"name": "", "steps": STEPS})
    assert r.status_code == 422
    r = client.post("/api/workflow-templates", json={"name": "x", "steps": []})
    assert r.status_code == 422


# ------------------------------------------------- scheduled workflow executor
@pytest.mark.asyncio
async def test_execute_schedule_launches_workflow(monkeypatch, tmp_path: Path):
    """A schedule carrying steps launches a workflow instead of a turn."""
    launched: dict[str, Any] = {}

    async def fake_start_workflow(cid, steps, *, title=""):
        launched["cid"] = cid
        launched["steps"] = steps
        launched["title"] = title
        wf = db.workflow_create(cid, title=title, steps=steps)
        return {"workflow": wf, "steps": db.workflow_steps_list(wf["id"])}

    monkeypatch.setattr(main.manager, "start_workflow", fake_start_workflow)

    sched = db.create_schedule(
        name="Nightly audit", cron_expr="0 8 * * *", prompt="", workspace=str(tmp_path), steps=STEPS
    )
    out = await main._execute_schedule(sched)
    assert out["last_status"] == "running"
    assert launched["title"] == "Nightly audit"
    assert len(launched["steps"]) == 2
    assert "Workflow launched" in out["last_output"]
    # a fresh conversation was created for the run
    conv = db.get_conversation(out["last_conversation_id"])
    assert conv and conv["title"].startswith("[Scheduled]")


@pytest.mark.asyncio
async def test_execute_schedule_workflow_error_path(monkeypatch, tmp_path: Path):
    async def boom(cid, steps, *, title=""):
        raise RuntimeError("spec exploded")

    monkeypatch.setattr(main.manager, "start_workflow", boom)
    sched = db.create_schedule(name="Bad", cron_expr="* * * * *", prompt="", workspace=str(tmp_path), steps=STEPS)
    out = await main._execute_schedule(sched)
    assert out["last_status"] == "error"
    assert "spec exploded" in out["last_output"]


@pytest.mark.asyncio
async def test_execute_schedule_plain_prompt_unchanged(monkeypatch, tmp_path: Path):
    """Schedules without steps keep the single-turn behavior."""
    called: dict[str, Any] = {}

    def fake_start_or_queue(cid, prompt, *, force_compact: bool = False):
        called["cid"] = cid
        called["prompt"] = prompt

        async def _turn():
            db.add_message(cid, role="assistant", content="turn done")

        return SimpleNamespace(task=asyncio.create_task(_turn())), False

    monkeypatch.setattr(main.manager, "start_or_queue", fake_start_or_queue)
    sched = db.create_schedule(name="Ping", cron_expr="* * * * *", prompt="say hi", workspace=str(tmp_path))
    out = await main._execute_schedule(sched)
    assert called["prompt"] == "say hi"
    assert out["last_status"] == "done"
    assert "turn done" in out["last_output"]


# ------------------------------------------------------------- schedule API
def test_schedule_api_accepts_workflow_steps(tmp_path: Path):
    client = _client()
    _login(client)
    # steps-only schedule is valid
    r = client.post("/api/schedules", json={"name": "WF sched", "cron_expr": "0 9 * * *", "steps": STEPS})
    assert r.status_code == 200, r.text
    sid = r.json()["schedule"]["id"]
    assert json.loads(r.json()["schedule"]["steps_json"])[0]["prompt"] == "scan the repo"

    # neither prompt nor steps -> 422
    r = client.post("/api/schedules", json={"name": "Empty", "cron_expr": "0 9 * * *"})
    assert r.status_code == 422

    # patch steps through
    r = client.patch(f"/api/schedules/{sid}", json={"steps": [{"prompt": "one step"}]})
    assert r.status_code == 200
    assert json.loads(r.json()["schedule"]["steps_json"])[0]["prompt"] == "one step"

    # invalid cron still rejected
    r = client.post("/api/schedules", json={"name": "Bad", "cron_expr": "not a cron", "prompt": "x"})
    assert r.status_code == 400

    client.delete(f"/api/schedules/{sid}")


def test_manager_launch_workflow_template(tmp_path: Path):
    """Manager-level launch validates template + conversation and starts a workflow."""
    from app.workflows import normalize_spec

    conv = db.create_conversation(title="Mgr launch", workspace=str(tmp_path))
    tpl = db.wf_template_create(name="From manager", steps=normalize_spec(STEPS))

    async def run():
        out = await main.manager.launch_workflow_template(tpl["id"], conv["id"])
        assert out["workflow"]["title"] == "From manager"
        assert len(out["steps"]) == 2
        with pytest.raises(RuntimeError):
            await main.manager.launch_workflow_template("missing", conv["id"])
        with pytest.raises(RuntimeError):
            await main.manager.launch_workflow_template(tpl["id"], "ghost-cid")
        empty = db.wf_template_create(name="Empty", steps=normalize_spec([{"prompt": "x"}]))
        db.wf_template_update  # noqa: B018 — attribute exists
        # empty-steps guard: create a row with [] steps directly
        with db._LOCK:
            conn = db._connect()
            conn.execute("UPDATE workflow_templates SET steps_json = '[]' WHERE id = ?", (empty["id"],))
            conn.commit()
        with pytest.raises(RuntimeError, match="no steps"):
            await main.manager.launch_workflow_template(empty["id"], conv["id"])

    asyncio.run(run())
