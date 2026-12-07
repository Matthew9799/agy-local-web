"""Deterministic workflows: spec normalization, DB CRUD, engine execution, API."""

from __future__ import annotations

import asyncio
from pathlib import Path
from typing import Any

import pytest

from app import db
from app.workflows import (
    WorkflowSpecError,
    build_engine,
    interpolate,
    normalize_spec,
    resume_workflows,
)


# ---------------------------------------------------------------- spec layer
def test_normalize_spec_defaults_and_clamps():
    steps = normalize_spec([{"prompt": "do it"}])
    assert steps[0]["title"] == "Step 1"
    assert steps[0]["level"] == 0
    assert steps[0]["exec"] == "auto"
    assert steps[0]["on_error"] == "stop"
    assert steps[0]["max_retries"] == 0


def test_normalize_spec_rejects_empty_and_oversize():
    with pytest.raises(WorkflowSpecError):
        normalize_spec([])
    with pytest.raises(WorkflowSpecError):
        normalize_spec([{"prompt": "x"}] * 17)


def test_normalize_spec_rejects_bad_deps_and_cycles():
    with pytest.raises(WorkflowSpecError, match="cycle"):
        normalize_spec(
            [
                {"prompt": "a", "depends_on": [2]},
                {"prompt": "b", "depends_on": [1]},
            ]
        )
    with pytest.raises(WorkflowSpecError, match="depends_on"):
        normalize_spec([{"prompt": "a"}, {"prompt": "b", "depends_on": [5]}])
    with pytest.raises(WorkflowSpecError, match="itself"):
        normalize_spec([{"prompt": "a", "depends_on": [1]}])


def test_levels_dependency_wins_over_hint():
    from app.workflows import _levels

    steps = normalize_spec(
        [
            {"prompt": "a", "level": 0},
            {"prompt": "b", "level": 0, "depends_on": [1]},
            {"prompt": "c", "level": 0},
        ]
    )
    levels = _levels(steps)
    assert levels == [[0, 2], [1]]


def test_interpolate_uses_most_recent_result():
    results = {"s1": ("first", 100.0), "s2": ("second", 200.0)}
    assert interpolate("use {{prev}} here", results) == "use second here"
    assert interpolate("{{prev_result}}!", results) == "second!"
    assert interpolate("plain", results) == "plain"
    assert interpolate("{{prev}}", {}) == "(no result)"


# ------------------------------------------------------------------- DB layer
def test_workflow_crud_and_stats(tmp_path: Path):
    conv = db.create_conversation(title="WF Parent", workspace=str(tmp_path))
    steps = normalize_spec(
        [
            {"prompt": "step one", "title": "One"},
            {"prompt": "step two {{prev}}", "depends_on": [1]},
        ]
    )
    wf = db.workflow_create(conv["id"], title="Pipe", steps=steps)
    assert wf["status"] == "running"
    wl = db.workflows_list(conv["id"])
    assert len(wl) == 1 and wl[0]["id"] == wf["id"]

    sts = db.workflow_steps_list(wf["id"])
    assert [s["step_no"] for s in sts] == [1, 2]
    assert sts[1]["prompt"] == "step two {{prev}}"

    db.workflow_step_update(wf["id"], 1, status="done", result="out one", tokens=42)
    db.workflow_step_update(wf["id"], 2, status="running")
    stats = db.workflow_stats(wf["id"])
    assert stats["done"] == 1 and stats["running"] == 1 and stats["total"] == 2
    assert stats["tokens"] == 42
    assert not stats["finished"]

    db.workflow_step_update(wf["id"], 2, status="done", result="out two")
    assert db.workflow_stats(wf["id"])["finished"]

    # log ring buffer stays bounded
    for i in range(60):
        db.workflow_step_update(wf["id"], 1, log_append=f"line {i}")
    log = db.workflow_step_get(wf["id"], 1)["log"]
    assert len(log.splitlines()) <= 40

    assert db.workflow_delete(wf["id"])
    assert db.workflow_get(wf["id"]) is None
    assert db.workflow_steps_list(wf["id"]) == []


# -------------------------------------------------------------- engine layer
class FakeTurn:
    def __init__(self, task: asyncio.Task):
        self.task = task
        self.done = False


class _DoneTask:
    def __init__(self, task: asyncio.Task):
        self._task = task

    def done(self) -> bool:
        return self._task.done()


class FakeManager:
    """Minimal AgentManager stand-in: records launches, runs direct turns."""

    fail_direct = False

    def __init__(self, subagents_enabled: bool = False):
        self._enabled = subagents_enabled
        self.launches: list[dict[str, Any]] = []
        self.direct_calls: list[tuple[str, str]] = []
        self.steered: list[tuple[str, str]] = []
        self._live: dict[str, _DoneTask] = {}
        self._workflows_running: set[str] = set()
        self.emitted: list[dict[str, Any]] = []

    def subagents_enabled(self) -> bool:
        return self._enabled

    def is_running(self, cid: str) -> bool:
        t = self._live.get(cid)
        return bool(t and not t.done())

    def _emit_workflow_event(self, parent_cid: str, data: dict[str, Any]) -> None:
        self.emitted.append(data)

    @staticmethod
    def _parent_cid_of(wf: dict[str, Any]) -> str:
        return str(wf.get("parent_conversation_id") or "")

    async def launch_subagent(self, parent_cid, prompt, *, title="", batch_id="", role="", model="", workspace="", read_only=False, notify_parent=False):
        self.launches.append({"prompt": prompt, "title": title, "batch_id": batch_id})
        db.subagent_run_create(
            parent_cid, title=title, prompt=prompt, child_conversation_id="", batch_id=batch_id, source="workflow"
        )
        runs = db.subagent_runs_list(parent_cid, limit=10)
        run = next(r for r in runs if r["prompt"] == prompt and r["status"] == "running")
        db.subagent_run_update(run["id"], status="done", result=f"sub result for {title}")
        return db.subagent_run_get(run["id"])

    async def steer_subagent(self, rid: str, text: str):
        self.steered.append((rid, text))
        return {"id": rid}

    def start_or_queue(self, cid: str, prompt: str, *, force_compact: bool = False):
        self.direct_calls.append((cid, prompt))
        fail = self.fail_direct

        async def _turn():
            if fail:
                db.add_message(cid, role="assistant", content="boom failed", status="error")
            else:
                db.add_message(cid, role="assistant", content=f"direct result for: {prompt[:40]}")

        task = asyncio.create_task(_turn())
        self._live[cid] = _DoneTask(task)
        return FakeTurn(task), False


async def _await_settle(coro, timeout=5.0):
    return await asyncio.wait_for(coro, timeout)


@pytest.mark.asyncio
async def test_engine_single_step_direct(tmp_path: Path):
    conv = db.create_conversation(title="Solo", workspace=str(tmp_path))
    fm = FakeManager(subagents_enabled=False)
    steps = normalize_spec([{"prompt": "hello agent"}])
    wf = db.workflow_create(conv["id"], steps=steps)
    eng = build_engine(fm, wf["id"])
    await _await_settle(eng.run())
    assert fm.direct_calls == [(conv["id"], "hello agent")]
    st = db.workflow_step_get(wf["id"], 1)
    assert st["status"] == "done"
    assert "direct result" in st["result"]
    assert db.workflow_get(wf["id"])["status"] == "done"


@pytest.mark.asyncio
async def test_engine_subagent_step_falls_back_when_disabled(tmp_path: Path):
    conv = db.create_conversation(title="Fallback", workspace=str(tmp_path))
    fm = FakeManager(subagents_enabled=False)
    steps = normalize_spec([{"prompt": "fan me out", "use_subagent": True}])
    wf = db.workflow_create(conv["id"], steps=steps)
    eng = build_engine(fm, wf["id"])
    await _await_settle(eng.run())
    # subagents disabled -> ran directly instead of raising
    assert fm.direct_calls and "fan me out" in fm.direct_calls[0][1]
    assert db.workflow_step_get(wf["id"], 1)["status"] == "done"


@pytest.mark.asyncio
async def test_engine_parallel_level_and_prev_interpolation(tmp_path: Path):
    conv = db.create_conversation(title="Par", workspace=str(tmp_path))
    fm = FakeManager(subagents_enabled=True)
    steps = normalize_spec(
        [
            {"prompt": "task A", "use_subagent": True},
            {"prompt": "task B", "use_subagent": True},
            {"prompt": "merge {{prev}}", "depends_on": [1, 2]},
        ]
    )
    wf = db.workflow_create(conv["id"], steps=steps)
    eng = build_engine(fm, wf["id"])
    await _await_settle(eng.run())
    # A and B went to subagents; merge ran directly with interpolated prompt
    assert len(fm.launches) == 2
    assert fm.direct_calls and "merge" in fm.direct_calls[0][1]
    assert fm.direct_calls[0][1].startswith("merge sub result")
    assert all(s["status"] == "done" for s in db.workflow_steps_list(wf["id"]))


@pytest.mark.asyncio
async def test_engine_failure_stops_later_steps(tmp_path: Path):
    conv = db.create_conversation(title="Fail", workspace=str(tmp_path))
    fm = FakeManager()
    fm.fail_direct = True
    steps = normalize_spec(
        [
            {"prompt": "step one"},
            {"prompt": "step two", "depends_on": [1]},
        ]
    )
    wf = db.workflow_create(conv["id"], steps=steps)
    eng = build_engine(fm, wf["id"])
    await _await_settle(eng.run())
    sts = db.workflow_steps_list(wf["id"])
    assert sts[0]["status"] == "error"
    assert sts[1]["status"] == "skipped"
    assert db.workflow_get(wf["id"])["status"] == "error"


@pytest.mark.asyncio
async def test_engine_retry_step_reruns(tmp_path: Path):
    conv = db.create_conversation(title="Retry", workspace=str(tmp_path))
    fm = FakeManager()
    steps = normalize_spec([{"prompt": "flaky"}])
    wf = db.workflow_create(conv["id"], steps=steps)
    db.workflow_step_update(wf["id"], 1, status="error", error="transient")
    db.workflow_update(wf["id"], status="error")
    eng = build_engine(fm, wf["id"])
    step = await eng.retry_step(1)
    assert step["status"] == "pending"
    await _await_settle(eng.run())
    assert db.workflow_step_get(wf["id"], 1)["status"] == "done"
    assert db.workflow_get(wf["id"])["status"] == "done"


@pytest.mark.asyncio
async def test_resume_workflows_picks_up_running(tmp_path: Path):
    conv = db.create_conversation(title="Resume", workspace=str(tmp_path))
    fm = FakeManager()
    steps = normalize_spec([{"prompt": "interrupted work"}])
    wf = db.workflow_create(conv["id"], steps=steps)
    db.workflow_step_update(wf["id"], 1, status="running")  # crashed mid-step
    n = await resume_workflows(fm)
    assert n == 1
    for _ in range(50):
        if db.workflow_step_get(wf["id"], 1)["status"] == "done":
            break
        await asyncio.sleep(0.02)
    assert db.workflow_step_get(wf["id"], 1)["status"] == "done"


# ------------------------------------------------------------------ API layer
def _client():
    from fastapi.testclient import TestClient

    from app.main import app

    return TestClient(app)


def test_workflow_api_end_to_end(tmp_path: Path):
    client = _client()
    r = client.post("/api/auth/login", json={"username": "testadmin", "password": "TestPassword123!"})
    assert r.status_code == 200, r.text
    conv = db.create_conversation(title="API WF", workspace=str(tmp_path))
    cid = conv["id"]

    # invalid spec -> 422
    r = client.post(f"/api/conversations/{cid}/workflows", json={"steps": []})
    assert r.status_code == 422

    # launch a single direct step (subagents disabled -> fallback path)
    db.set_setting("subagents_enabled", False)
    r = client.post(
        f"/api/conversations/{cid}/workflows",
        json={"title": "Smoke", "steps": [{"prompt": "say ok", "title": "Say"}]},
    )
    assert r.status_code == 200, r.text
    body = r.json()
    wid = body["workflow"]["id"]
    assert body["steps"][0]["status"] == "pending"

    # list + detail
    r = client.get(f"/api/workflows?parent={cid}")
    assert r.status_code == 200
    assert any(w["id"] == wid for w in r.json()["workflows"])
    r = client.get(f"/api/workflows/{wid}")
    assert r.status_code == 200
    assert r.json()["stats"]["total"] == 1

    # cancel (engine may have finished already; both outcomes valid)
    r = client.post(f"/api/workflows/{wid}/cancel")
    assert r.status_code == 200

    # delete
    r = client.delete(f"/api/workflows/{wid}")
    assert r.status_code == 200
    r = client.get(f"/api/workflows/{wid}")
    assert r.status_code == 404


def test_workflow_api_validation(tmp_path: Path):
    client = _client()
    client.post("/api/auth/login", json={"username": "testadmin", "password": "TestPassword123!"})
    conv = db.create_conversation(title="API WF2", workspace=str(tmp_path))
    r = client.post(
        f"/api/conversations/{conv['id']}/workflows",
        json={"steps": [{"prompt": "x" * 20_000}]},
    )
    assert r.status_code in (409, 422)
    r = client.post("/api/conversations/nonexistent/workflows", json={"steps": [{"prompt": "x"}]})
    assert r.status_code == 404
@pytest.mark.asyncio
async def test_engine_steer_step_queues_for_running_direct_step(tmp_path: Path):
    """Steering a running direct step appends to the conversation's steering
    queue (start_or_queue) and persists steer_text on the step row."""
    conv = db.create_conversation(title="SteerDirect", workspace=str(tmp_path))
    fm = FakeManager()
    steps = normalize_spec([{"prompt": "long running work"}])
    wf = db.workflow_create(conv["id"], steps=steps)
    # simulate: step is mid-flight, child conversation turn is live
    db.workflow_step_update(wf["id"], 1, status="running", child_conversation_id=conv["id"])
    fm._live[conv["id"]] = _DoneTask(asyncio.create_task(asyncio.sleep(0.2)))
    eng = build_engine(fm, wf["id"])
    step = await eng.steer_step(1, "also cover the edge cases")
    assert fm.direct_calls == [(conv["id"], "also cover the edge cases")]
    assert step["steer_text"] == "also cover the edge cases"


@pytest.mark.asyncio
async def test_engine_steer_step_rejects_finished_step(tmp_path: Path):
    """Steering a step whose conversation is not running raises (409 at API)."""
    conv = db.create_conversation(title="SteerDone", workspace=str(tmp_path))
    fm = FakeManager()
    steps = normalize_spec([{"prompt": "quick work"}])
    wf = db.workflow_create(conv["id"], steps=steps)
    db.workflow_step_update(wf["id"], 1, status="done", result="finished")
    eng = build_engine(fm, wf["id"])
    try:
        await eng.steer_step(1, "redirect now")
        raise AssertionError("expected RuntimeError for a settled step")
    except RuntimeError as e:
        assert "not running" in str(e)
    assert fm.direct_calls == []
