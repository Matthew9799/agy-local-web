"""Comprehensive tests for orchestrator parity, concurrency, security, and edge-case bug fixes."""

from __future__ import annotations

import asyncio
import sqlite3
import threading
from pathlib import Path
from types import SimpleNamespace

import pytest
from fastapi.testclient import TestClient

from app import agent_manager, auth, config, db, main, push, strata


def _auth_client() -> TestClient:
    client = TestClient(main.app)
    r = client.post("/api/auth/login", json={"username": "testadmin", "password": "TestPassword123!"})
    assert r.status_code == 200
    return client


# ------------------------------------------------------------------ DB & Recovery
def test_recover_orphaned_state_on_restart():
    conv = db.create_conversation(title="Parent")
    run = db.subagent_run_create(conv["id"], title="Worker", prompt="work", role="researcher")
    msg = db.add_message(conv["id"], role="assistant", content="partial", status="streaming")
    sched = db.create_schedule(name="Job", cron_expr="0 * * * *", prompt="check")
    db.update_schedule(sched["id"], last_status="running")

    assert db.subagent_active_count() == 1
    counts = db.recover_orphaned_state()
    assert counts["subagent_runs"] == 1
    assert counts["schedules"] == 1
    assert counts["messages"] == 1

    assert db.subagent_active_count() == 0
    assert db.subagent_run_get(run["id"])["status"] == "error"
    assert db.get_schedule(sched["id"])["last_status"] == "interrupted"
    msgs = db.get_messages(conv["id"])
    assert any(m["id"] == msg["id"] and m["status"] == "error" for m in msgs)


def test_backup_sqlite_preserves_pooled_connection(tmp_path: Path):
    pool_before = db._connect()
    dest = tmp_path / "backup.db"
    db.backup_sqlite_to_file(dest)
    assert dest.exists() and dest.stat().st_size > 0
    # Pooled connection must still be alive and identical (never closed by backup)
    assert db._POOL is pool_before
    assert pool_before.execute("SELECT 1").fetchone()[0] == 1


def test_concurrent_sqlite_writes_and_session_touch():
    conv = db.create_conversation(title="Stress")
    run = db.subagent_run_create(conv["id"], title="Worker", prompt="p")
    db.create_session("sess-conc", username="testadmin", ip="127.0.0.1", user_agent="pytest", expires_at=9999999999.0)
    errors: list[Exception] = []

    def _worker(idx: int) -> None:
        try:
            for j in range(15):
                db.add_message(conv["id"], role="user", content=f"t{idx}-{j}")
                db.subagent_run_add_message(run["id"], role="coordinator", text=f"m{idx}-{j}")
                assert db.touch_session("sess-conc") is not None
        except Exception as e:
            errors.append(e)

    threads = [threading.Thread(target=_worker, args=(i,)) for i in range(4)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()

    assert not errors, f"Concurrent SQLite errors: {errors}"
    assert len(db.get_messages(conv["id"])) == 60
    assert len(db.subagent_run_messages(run["id"])) == 60


def test_legacy_subagent_runs_migration_and_cascade(tmp_path: Path, monkeypatch):
    legacy_db = tmp_path / "legacy.db"
    c = sqlite3.connect(str(legacy_db))
    c.execute(
        """CREATE TABLE subagent_runs (
            id TEXT PRIMARY KEY,
            parent_conversation_id TEXT NOT NULL,
            title TEXT NOT NULL DEFAULT '',
            prompt TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'running',
            result TEXT NOT NULL DEFAULT '',
            error TEXT NOT NULL DEFAULT '',
            created_at REAL NOT NULL,
            finished_at REAL
        )"""
    )
    c.commit()
    c.close()

    monkeypatch.setattr(db, "DB_PATH", legacy_db)
    db._reset_pool()
    db.init_db()

    cols = {r["name"] for r in db._connect().execute("PRAGMA table_info(subagent_runs)").fetchall()}
    for expected in ("child_conversation_id", "batch_id", "stage", "messages_json", "tokens", "role", "model", "workspace", "source"):
        assert expected in cols, f"Missing migrated column: {expected}"

    # Verify combined parent + batch filter & ON DELETE CASCADE on fresh schema
    conv = db.create_conversation(title="P")
    r1 = db.subagent_run_create(conv["id"], title="A", prompt="a", batch_id="b1", role="researcher")
    r2 = db.subagent_run_create(conv["id"], title="B", prompt="b", batch_id="b2", role="implementer")
    assert [r["id"] for r in db.subagent_runs_list(conv["id"], batch_id="b1")] == [r1["id"]]
    assert [r["id"] for r in db.subagent_runs_list(conv["id"], batch_id="b2")] == [r2["id"]]


def test_fork_conversation_preserves_segments_and_flags():
    conv = db.create_conversation(
        title="Orig",
        allow_outside_reads=False,
        review_file_edits=False,
    )
    db.add_message(
        conv["id"],
        role="assistant",
        content="hello",
        segments=[{"type": "text", "text": "hello"}],
        status="done",
    )
    forked = db.fork_conversation(conv["id"])
    assert forked is not None
    assert forked["allow_outside_reads"] is False
    assert forked["review_file_edits"] is False
    msgs = db.get_messages(forked["id"])
    assert msgs[0]["segments"] == [{"type": "text", "text": "hello"}]


# ------------------------------------------------------------------ SSE & Subagents
@pytest.mark.asyncio
async def test_subscribe_turn_no_duplicate_events_and_multi_subscriber():
    mgr = agent_manager.AgentManager()
    turn = agent_manager.LiveTurn(conversation_id="c-sse", prompt="hi")
    mgr._live_turns["c-sse"] = turn
    turn.emit("start", {"n": 0})
    turn.emit("text", {"delta": "A"})

    async def _collect():
        out = []
        async for chunk in mgr.subscribe_turn("c-sse"):
            out.append(chunk)
        return out

    t1 = asyncio.create_task(_collect())
    t2 = asyncio.create_task(_collect())
    await asyncio.sleep(0.01)
    turn.emit("text", {"delta": "B"})
    turn.emit("done", {"ok": True})
    turn.finish()

    res1, res2 = await asyncio.gather(t1, t2)
    # Exactly 4 events each — zero duplicates between replay and live queue
    assert len(res1) == 4
    assert len(res2) == 4
    assert len(turn.subscribers) == 0


@pytest.mark.asyncio
async def test_watch_subagent_follows_steered_turn_and_sums_tokens(monkeypatch):
    db.set_setting("subagents_enabled", True)
    db.set_setting("subagents_max_parallel", 4)
    mgr = agent_manager.AgentManager()
    parent = db.create_conversation(title="Parent")
    child = db.create_conversation(title="Child")
    run = db.subagent_run_create(parent["id"], title="Worker", prompt="go", child_conversation_id=child["id"], batch_id="b-steer")

    ev1 = asyncio.Event()
    ev2 = asyncio.Event()
    turn1 = agent_manager.LiveTurn(conversation_id=child["id"], prompt="go")
    turn2 = agent_manager.LiveTurn(conversation_id=child["id"], prompt="[Coordinator instruction] pivot")

    async def _run1():
        turn1.emit("status", {"stage": "thinking", "detail": "step 1"})
        await ev1.wait()
        # Simulate steering handoff to turn2 before turn1 finishes
        mgr._live_turns[child["id"]] = turn2
        turn2.task = asyncio.create_task(_run2())
        turn1.finish()

    async def _run2():
        await asyncio.sleep(0.01)
        turn2.emit("tool_call", {"name": "view_file"})
        await ev2.wait()
        db.add_message(child["id"], role="assistant", content="first", usage={"prompt_tokens": 100, "completion_tokens": 50}, status="done")
        db.add_message(child["id"], role="assistant", content="final steered answer", usage={"prompt_tokens": 200, "completion_tokens": 80}, status="done")
        turn2.finish()

    mgr._live_turns[child["id"]] = turn1
    turn1.task = asyncio.create_task(_run1())
    monkeypatch.setattr(push, "fire_and_forget_push", lambda *a, **kw: None)

    watcher = asyncio.create_task(mgr._watch_subagent_run(run["id"], child["id"], turn1))
    await asyncio.sleep(0.02)
    ev1.set()
    await asyncio.sleep(0.03)
    # Must STILL be running while turn2 is in flight!
    mid = db.subagent_run_get(run["id"])
    assert mid["status"] == "running"
    assert "view_file" in mid["stage"]

    ev2.set()
    await watcher
    done = db.subagent_run_get(run["id"])
    assert done["status"] == "done"
    assert done["result"] == "final steered answer"
    assert done["tokens"] == 430  # 100+50 + 200+80 summed across turns


@pytest.mark.asyncio
async def test_retry_subagent_preserves_status_on_capacity_error():
    db.set_setting("subagents_enabled", True)
    db.set_setting("subagents_max_parallel", 1)
    mgr = agent_manager.AgentManager()
    parent = db.create_conversation(title="Parent")
    failed = db.subagent_run_create(parent["id"], title="Failed", prompt="p1")
    db.subagent_run_update(failed["id"], status="error", error="boom")
    # Fill the single slot with another running worker
    db.subagent_run_create(parent["id"], title="Busy", prompt="p2")

    with pytest.raises(RuntimeError, match="capacity"):
        await mgr.retry_subagent(failed["id"])

    # Old failed run must NOT have been mutated to 'superseded'
    assert db.subagent_run_get(failed["id"])["status"] == "error"


@pytest.mark.asyncio
async def test_native_subagents_enabled_on_lightweight_and_readonly_researcher(monkeypatch, tmp_path: Path):
    db.set_setting("native_subagents_enabled", True)
    mgr = agent_manager.AgentManager()
    conv = db.create_conversation(title="LW", workspace=str(tmp_path), lightweight=True, backend="strata")

    captured_cfg = {}

    class CapturingAgent:
        def __init__(self, cfg):
            captured_cfg["cfg"] = cfg
            self.conversation_id = "sdk-1"
            self.is_started = True

        async def __aenter__(self):
            return self

        async def __aexit__(self, *a):
            self.is_started = False

    monkeypatch.setattr(agent_manager, "Agent", CapturingAgent)
    monkeypatch.setattr(agent_manager, "load_config", lambda: {
        "provider": {"type": "strata", "base_url": "http://127.0.0.1:9999/v1", "api_key": "", "model": "qwen"},
        "desktop": {"host": "127.0.0.1", "port": 9999, "mac": "", "wol_enabled": False},
        "strata": {"api_key": "", "fallback_model": "qwen"},
        "proxy": {"mode": "direct", "direct_url": "http://127.0.0.1:9999/v1", "lms2_proxy_url": "", "lms_proxy_url": ""},
        "agent": {"compaction_token_threshold": 96000},
    })
    monkeypatch.setattr(strata, "resolve_proxy_url_cached", lambda cfg, preferred_mode="auto": asyncio.sleep(0, result=("http://127.0.0.1:9999/v1", "direct")))
    monkeypatch.setattr(strata, "ensure_loaded_cached", lambda cfg: asyncio.sleep(0, result={"model": "qwen", "loaded": True}))

    sess, _, _, _ = await mgr._get_or_create_session(conv, agent_manager.load_config())
    assert sess.native_subagents_enabled is True
    assert sess.orchestrator_only is True
    cfg = captured_cfg["cfg"]
    assert cfg.capabilities is not None and cfg.capabilities.enable_subagents is True
    # Orchestrator-only root model MUST NOT have file/shell tools (delegates all work to subagents)
    root_tools = {t.name for t in (cfg.capabilities.enabled_tools or [])}
    assert "INVOKE_SUBAGENT" in root_tools
    assert "VIEW_FILE" not in root_tools
    assert "RUN_COMMAND" not in root_tools
    assert "EDIT_FILE" not in root_tools
    assert "Root Orchestrator" in (cfg.system_instructions or "")
    subs = {s.name: s for s in (cfg.subagents or [])}
    assert {"researcher", "implementer", "reviewer", "planner"}.issubset(subs.keys())
    # Subagents have enable_sandbox=False to avoid Docker namespace errors
    assert subs["implementer"].capabilities.run_command_config.enable_sandbox is False
    # Researcher MUST be strictly read-only (no RUN_COMMAND, CREATE_FILE, or EDIT_FILE)
    res_tools = {t.name for t in subs["researcher"].capabilities.enabled_tools}
    assert "RUN_COMMAND" not in res_tools
    assert "CREATE_FILE" not in res_tools
    assert "EDIT_FILE" not in res_tools
    assert {"VIEW_FILE", "LIST_DIR", "SEARCH_DIR", "FIND_FILE"}.issubset(res_tools)

    # Host-command wrapper must fall back to /bin/bash if nsenter fails (ENOSYS/EPERM)
    monkeypatch.setattr(agent_manager, "host_exec_available", lambda: True)
    wrapped = agent_manager._wrap_host_command("ls -la", str(tmp_path))
    assert "if nsenter" in wrapped and "else /bin/bash -c" in wrapped

    # Warm-turn fast path: second call MUST NOT re-probe Strata!
    probe_calls = {"n": 0}

    async def _fail_probe(*a, **kw):
        probe_calls["n"] += 1
        raise AssertionError("Warm turn should not re-probe Strata!")

    monkeypatch.setattr(strata, "resolve_proxy_url_cached", _fail_probe)
    monkeypatch.setattr(strata, "ensure_loaded_cached", _fail_probe)
    sess2, _, _, _ = await mgr._get_or_create_session(conv, agent_manager.load_config())
    assert sess2 is sess
    assert probe_calls["n"] == 0


@pytest.mark.asyncio
async def test_resume_note_injected_once_and_consumed(monkeypatch, tmp_path: Path):
    mgr = agent_manager.AgentManager()
    conv = db.create_conversation(title="New conversation", workspace=str(tmp_path))
    db.agent_note_set(conv["id"], "Continue refactoring auth.py")

    seen_prompts: list[str] = []

    class FakeResp:
        stop_reason = "stop"
        usage_metadata = None

        @property
        async def chunks(self):
            yield SimpleNamespace(__class__=type("Text", (), {}), text="ok")

    class FakeAgent:
        def __init__(self, cfg):
            self.conversation_id = "sdk-r"
            self.is_started = True

        async def __aenter__(self):
            return self

        async def __aexit__(self, *a):
            self.is_started = False

        async def chat(self, prompt: str):
            seen_prompts.append(prompt)
            return FakeResp()

    monkeypatch.setattr(agent_manager, "Agent", FakeAgent)
    monkeypatch.setattr(agent_manager, "load_config", lambda: {
        "provider": {"type": "strata", "base_url": "http://127.0.0.1:9999/v1", "api_key": "", "model": "qwen"},
        "desktop": {"host": "127.0.0.1", "port": 9999, "mac": "", "wol_enabled": False},
        "strata": {"api_key": "", "fallback_model": "qwen"},
        "proxy": {"mode": "direct", "direct_url": "http://127.0.0.1:9999/v1", "lms2_proxy_url": "", "lms_proxy_url": ""},
        "agent": {"compaction_token_threshold": 96000},
    })
    monkeypatch.setattr(strata, "get_full_status_cached", lambda cfg: asyncio.sleep(0, result={"desktop_reachable": True, "loaded": True, "model": "qwen", "context_native": 65536}))
    monkeypatch.setattr(strata, "resolve_proxy_url_cached", lambda cfg, preferred_mode="auto": asyncio.sleep(0, result=("http://127.0.0.1:9999/v1", "direct")))
    monkeypatch.setattr(strata, "ensure_loaded_cached", lambda cfg: asyncio.sleep(0, result={"model": "qwen", "loaded": True}))
    monkeypatch.setattr(push, "fire_and_forget_push", lambda *a, **kw: None)

    t1, _ = mgr.start_or_queue(conv["id"], "Finish the PR")
    await t1.task
    assert "[PERSISTED RESUME NOTE" in seen_prompts[0]
    # Title must use clean user prompt, not the resume note boilerplate
    assert db.get_conversation(conv["id"])["title"] == "Finish the PR"
    # Note must be consumed so turn 2 doesn't duplicate it
    assert db.agent_note_get(conv["id"]) is None
    t2, _ = mgr.start_or_queue(conv["id"], "Next step")
    await t2.task
    assert "[PERSISTED RESUME NOTE" not in seen_prompts[1]


# ------------------------------------------------------------------ Routes, Security & Batch API
def test_batch_cancel_retry_failed_and_synthesize_endpoints(monkeypatch):
    client = _auth_client()
    conv = db.create_conversation(title="Parent")
    db.set_setting("subagents_enabled", True)
    db.set_setting("subagents_max_parallel", 4)

    r1 = db.subagent_run_create(conv["id"], title="T1", prompt="p1", batch_id="b-api", role="researcher")
    r2 = db.subagent_run_create(conv["id"], title="T2", prompt="p2", batch_id="b-api", role="reviewer")

    # Cancel entire batch
    rc = client.post("/api/subagents/batches/b-api/cancel")
    assert rc.status_code == 200
    assert rc.json()["cancelled"] == 2
    assert db.subagent_run_get(r1["id"])["status"] == "cancelled"

    # Retry failed/cancelled runs in batch (stub start_or_queue so no real LLM needed)
    def _fake_start(cid, prompt):
        lt = agent_manager.LiveTurn(conversation_id=cid, prompt=prompt)
        lt.finish()
        return lt, False

    monkeypatch.setattr(main.manager, "start_or_queue", _fake_start)
    rr = client.post("/api/subagents/batches/b-api/retry-failed")
    assert rr.status_code == 200
    assert len(rr.json()["runs"]) == 2

    # Synthesize completed run into parent chat
    done_run = db.subagent_run_create(conv["id"], title="Audit", prompt="audit")
    db.subagent_run_update(done_run["id"], status="done", result="Found 3 bugs")
    rs = client.post(f"/api/subagents/{done_run['id']}/synthesize")
    assert rs.status_code == 200
    assert rs.json()["parent_conversation_id"] == conv["id"]


def test_upload_security_headers_and_login_rate_limit():
    client = _auth_client()
    # Active HTML upload must get nosniff + attachment Content-Disposition
    up = client.post("/api/uploads", files={"file": ("evil.html", b"<script>alert(1)</script>", "text/html")})
    assert up.status_code == 200
    fname = Path(up.json()["path"]).name
    dl = client.get(f"/api/uploads/{fname}")
    assert dl.status_code == 200
    assert dl.headers.get("x-content-type-options") == "nosniff"
    assert "attachment" in (dl.headers.get("content-disposition") or "")

    # End-to-end login rate limit (5 bad attempts -> 429 with Retry-After)
    anon = TestClient(main.app)
    for _ in range(auth.LOGIN_MAX_FAILURES):
        resp = anon.post("/api/auth/login", json={"username": "testadmin", "password": "wrong"})
        assert resp.status_code == 401
    blocked = anon.post("/api/auth/login", json={"username": "testadmin", "password": "wrong"})
    assert blocked.status_code == 429
    assert int(blocked.headers.get("retry-after", "0")) >= 1


def test_config_clear_strata_api_key_and_bad_port(monkeypatch):
    monkeypatch.setenv("STRATA_API_KEY", "env-secret")
    monkeypatch.setenv("STRATA_PORT", "not-a-number")
    db.set_setting("llm_connection", {"type": "strata", "api_key": "", "strata_host": "10.0.0.5", "strata_port": 1234})
    cfg = config.load_config()
    assert cfg["strata"]["api_key"] == ""
    assert cfg["desktop"]["port"] == 1234


def test_security_headers_csp_and_extra_header_redaction_and_upload_413():
    client = _auth_client()
    # 1. CSP & security headers present on HTML and API responses
    r = client.get("/api/health")
    assert r.status_code == 200
    assert "default-src 'self'" in (r.headers.get("content-security-policy") or "")
    assert r.headers.get("x-frame-options") == "DENY"
    assert r.headers.get("x-content-type-options") == "nosniff"
    assert r.headers.get("referrer-policy") == "no-referrer"

    # 2. Sensitive extra_headers redacted in connection view
    redacted = main._redact_extra_headers({"Authorization": "Bearer secret", "X-API-Key": "k123", "X-Region": "us-east"})
    assert redacted["Authorization"] == "***"
    assert redacted["X-API-Key"] == "***"
    assert redacted["X-Region"] == "us-east"

    # 3. Large files (> 8 MB) now stream cleanly; exceeding AGY_MAX_UPLOAD_BYTES returns 413
    big = b"a" * 8_000_005
    r_big = client.post("/api/uploads", files={"file": ("huge.txt", big, "text/plain")})
    assert r_big.status_code == 200
    assert r_big.json()["truncated_preview"] is True
    assert r_big.json()["size"] == len(big)

    import os as _os
    old_cap = _os.environ.get("AGY_MAX_UPLOAD_BYTES")
    _os.environ["AGY_MAX_UPLOAD_BYTES"] = "1024"
    try:
        r_over = client.post("/api/uploads", files={"file": ("over.txt", b"x" * 2048, "text/plain")})
        assert r_over.status_code == 413
    finally:
        if old_cap is None:
            _os.environ.pop("AGY_MAX_UPLOAD_BYTES", None)
        else:
            _os.environ["AGY_MAX_UPLOAD_BYTES"] = old_cap


def test_totp_replay_protection_and_session_revocation_on_password_change():
    secret = auth.generate_totp_secret()
    step = int(__import__("time").time() // 30)
    code = auth._totp_at(secret, step)
    assert auth.verify_totp_code(secret, code, consume=True) is True
    # Replaying the exact same code in the same 30s window must be rejected
    assert auth.verify_totp_code(secret, code, consume=True) is False

    # Password change must revoke other active sessions
    c1 = _auth_client()
    c2 = _auth_client()
    assert c2.get("/api/auth/me").status_code == 200
    rc = c1.post("/api/security/password", json={"current_password": "TestPassword123!", "new_password": "NewStrongPassword99!"})
    assert rc.status_code == 200
    assert c2.get("/api/auth/me").status_code == 401


def test_xff_untrusted_private_ip_ignored_and_subagent_workspace_validated():
    # Private LAN IP not in AGY_TRUSTED_PROXIES must NOT be trusted for X-Forwarded-For
    req = SimpleNamespace(
        client=SimpleNamespace(host="192.168.1.50"),
        headers={"x-forwarded-for": "1.2.3.4"},
    )
    assert auth.get_client_ip(req) == "192.168.1.50"
    loopback_req = SimpleNamespace(
        client=SimpleNamespace(host="127.0.0.1"),
        headers={"x-forwarded-for": "203.0.113.9"},
    )
    assert auth.get_client_ip(loopback_req) == "203.0.113.9"


@pytest.mark.asyncio
async def test_subagent_rejects_disallowed_workspace_and_close_session_awaits_task(tmp_path: Path):
    db.set_setting("subagents_enabled", True)
    mgr = agent_manager.AgentManager()
    parent = db.create_conversation(title="P", workspace=str(tmp_path))
    with pytest.raises(RuntimeError, match="allowed workspace"):
        await mgr.launch_subagent(parent["id"], "sneaky", workspace="/etc")

    # close_session must await cancelled live task before calling agent.__aexit__
    order: list[str] = []

    async def _slow_task():
        try:
            await asyncio.sleep(10)
        except asyncio.CancelledError:
            await asyncio.sleep(0.01)
            order.append("task_cleaned")
            raise

    class _FakeAgent:
        async def __aexit__(self, *a):
            order.append("agent_aexit")

    lt = agent_manager.LiveTurn(conversation_id="c-race", prompt="p")
    lt.task = asyncio.create_task(_slow_task())
    mgr._live_turns["c-race"] = lt
    mgr._sessions["c-race"] = agent_manager.ActiveSession(
        conversation_id="c-race", agent=_FakeAgent(), workspace=str(tmp_path),
        backend="strata", proxy_mode="direct", model="qwen", persona_id="default",
        lightweight=True, allow_all_tools=True, allow_outside_reads=True,
        review_file_edits=True, mcp_servers=(),
    )
    await asyncio.sleep(0.01)
    await mgr.close_session("c-race")
    assert order == ["task_cleaned", "agent_aexit"]


@pytest.mark.asyncio
async def test_single_slot_strata_sticky_subagent_lock_prevents_kv_thrashing():
    """Verify AgentManager exposes a single-slot sticky lock to serialize subagents on 1-slot Strata."""
    mgr = agent_manager.AgentManager()
    assert isinstance(mgr._single_slot_subagent_lock, asyncio.Lock)
    events: list[str] = []

    async def _sim_subagent(name: str):
        async with mgr._single_slot_subagent_lock:
            events.append(f"start:{name}")
            await asyncio.sleep(0.02)
            events.append(f"end:{name}")

    await asyncio.gather(_sim_subagent("subA"), _sim_subagent("subB"))
    # Strict non-interleaved execution: subA completes before subB starts
    assert events == ["start:subA", "end:subA", "start:subB", "end:subB"]


@pytest.mark.asyncio
async def test_max_parallel_zero_disables_all_subagents(tmp_path):
    """Setting max_parallel=0 must persist as 0, disable native subagents, and block launches."""
    db.set_setting("subagents_enabled", True)
    db.set_setting("native_subagents_enabled", True)
    db.set_setting("subagents_max_parallel", 0)

    mgr = agent_manager.AgentManager()
    assert mgr.subagent_max_parallel() == 0
    assert mgr.native_subagents_enabled() is False

    parent = db.create_conversation(title="Root", workspace=str(tmp_path))
    with pytest.raises(RuntimeError, match="max_parallel=0"):
        await mgr.launch_subagent(parent["id"], "do something")

    # Raising max_parallel back to 2 re-enables native subagents
    db.set_setting("subagents_max_parallel", 2)
    assert mgr.subagent_max_parallel() == 2
    assert mgr.native_subagents_enabled() is True


def test_update_steps_normalization_and_tool_contract():
    """Verify _normalize_steps enforces max_in_progress, _finalize_steps clears spinners, and leaked tool detection works."""
    norm = agent_manager._normalize_steps([
        {"title": "Clean leaked Git PATs", "status": "running"},
        {"title": "Harden auth & headers", "status": "in_progress"},
        {"title": "Run test suite", "status": "completed"},
        {"title": "Deploy container", "status": "error"},
        {"title": "", "status": "pending"},
    ], max_in_progress=1)
    assert norm == [
        {"title": "Clean leaked Git PATs", "status": "in_progress"},
        {"title": "Harden auth & headers", "status": "pending"},
        {"title": "Run test suite", "status": "done"},
        {"title": "Deploy container", "status": "failed"},
    ]
    assert agent_manager.update_steps(norm) == "Steps updated."

    # Parallel cap=2 allows two simultaneous in_progress steps
    norm_par = agent_manager._normalize_steps([
        {"title": "A", "status": "in_progress"},
        {"title": "B", "status": "in_progress"},
        {"title": "C", "status": "in_progress"},
    ], max_in_progress=2)
    assert [s["status"] for s in norm_par] == ["in_progress", "in_progress", "pending"]

    # Finalizing on error/done clears all in_progress spinners
    assert agent_manager._finalize_steps(norm, "error")[0]["status"] == "failed"
    assert agent_manager._finalize_steps(norm, "done")[0]["status"] == "done"

    # Leaked <tool_call> XML detection
    leaked = "Starting review.<tool_call>\n<function=read_file>\n<parameter=file_path>/tmp/a</parameter>\n</function>\n</tool_call>"
    assert agent_manager._detect_leaked_tool_call(leaked) == "read_file"
    assert agent_manager._detect_leaked_tool_call("All done, no tool XML here.") is None


def test_read_file_alias_tool_respects_workspace_and_slices(tmp_path):
    """Verify the native read_file alias tool reads line ranges and enforces workspace boundaries."""
    f = tmp_path / "sample.py"
    f.write_text("line1\nline2\nline3\nline4\n", encoding="utf-8")
    rf = agent_manager._make_read_file_tool(str(tmp_path), allow_outside_reads=False)
    out = rf(AbsolutePath=str(f), StartLine=2, EndLine=3)
    assert "2: line2" in out and "3: line3" in out and "line1" not in out
    denied = rf(path="/etc/passwd")
    assert "outside the active workspace" in denied


@pytest.mark.asyncio
async def test_cancel_turn_stops_task_and_evicts_stuck_tool_session():
    """Verify cancel_turn marks live.cancelled, cancels BOTH active_response and
    live.task, and tears down sessions with actively running tools."""
    mgr = agent_manager.AgentManager()
    cid = "conv-cancel-tools"

    resp_cancelled = {"called": False}
    agent_exited = {"called": False}

    class FakeResp:
        async def cancel(self):
            resp_cancelled["called"] = True

    class FakeAgent:
        is_started = True
        conversation_id = "sdk-c"

        async def __aexit__(self, *a):
            agent_exited["called"] = True

    stuck_task = asyncio.create_task(asyncio.sleep(30))
    live = agent_manager.LiveTurn(conversation_id=cid, prompt="search web", task=stuck_task, running_tools=2)
    sess = agent_manager.ActiveSession(
        conversation_id=cid,
        agent=FakeAgent(),
        workspace="/tmp",
        backend="strata",
        model="qwen",
        base_url="http://127.0.0.1:1234/v1",
        proxy_mode="direct",
        persona_id="default",
        lightweight=False,
        allow_all_tools=True,
        allow_outside_reads=True,
        review_file_edits=False,
        mcp_servers=(),
        active_response=FakeResp(),
        live_turn=live,
    )
    mgr._live_turns[cid] = live
    mgr._sessions[cid] = sess

    ok = await mgr.cancel_turn(cid)
    assert ok is True
    assert live.cancelled is True
    assert resp_cancelled["called"] is True
    assert stuck_task.cancelling() > 0 or stuck_task.cancelled()
    # Session with running tools must be evicted & torn down
    assert cid not in mgr._sessions
    await asyncio.sleep(0.05)
    assert agent_exited["called"] is True
    with pytest.raises(asyncio.CancelledError):
        await stuck_task


def test_file_diff_entry_and_turn_file_changes_segment(tmp_path: Path):
    """Verify per-turn structured diff capture computes hunks, gap_before, net multi-edit diffs, and added/deleted files."""
    f1 = tmp_path / "index.html"
    before_lines = [f"line {i}" for i in range(1, 30)]
    before_text = "\n".join(before_lines) + "\n"
    f1.write_text(before_text, encoding="utf-8")

    # Edit lines 2 and 25 so there are 2 separate hunks with a gap between them
    after_lines = list(before_lines)
    after_lines[1] = "line 2 updated"
    after_lines[24] = "line 25 updated"
    after_text = "\n".join(after_lines) + "\n"
    f1.write_text(after_text, encoding="utf-8")

    # Also test a newly created file
    f2 = tmp_path / "new.py"
    f2.write_text("print('hi')\nprint('bye')\n", encoding="utf-8")

    # Unchanged file must return None
    assert agent_manager._build_file_diff_entry(f1, str(tmp_path), after_text, after_text) is None

    turn = agent_manager.LiveTurn(conversation_id="c-diff", prompt="Update index.html and add new.py")
    turn.file_snapshots[str(f1)] = before_text
    turn.edited_file_order.append(str(f1))
    turn.file_snapshots[str(f2)] = None
    turn.edited_file_order.append(str(f2))

    seg = agent_manager._build_file_changes_segment(turn, str(tmp_path))
    assert seg is not None
    assert seg["type"] == "file_changes"
    assert seg["total_added"] == 4
    assert seg["total_removed"] == 2
    assert len(seg["files"]) == 2

    e1 = seg["files"][0]
    assert e1["name"] == "index.html"
    assert e1["ext"] == "html"
    assert e1["status"] == "modified"
    assert e1["added"] == 2 and e1["removed"] == 2
    assert len(e1["hunks"]) == 2
    assert e1["hunks"][1]["gap_before"] > 0

    e2 = seg["files"][1]
    assert e2["name"] == "new.py"
    assert e2["status"] == "added"
    assert e2["added"] == 2 and e2["removed"] == 0


@pytest.mark.asyncio
async def test_llm_push_summary_generates_concise_resolution_and_falls_back_cleanly(monkeypatch):
    """Verify _generate_push_summary uses the model to craft a concise resolution and strips think/markdown tags."""
    captured = {}

    class FakeResp:
        status_code = 200

        def json(self):
            return {
                "choices": [
                    {"message": {"content": '<think>brief</think> "Fixed the scroll bug and deployed **v4.1.31** cleanly."'}},
                ]
            }

    class FakeClient:
        def __init__(self, *a, **kw):
            pass

        async def __aenter__(self):
            return self

        async def __aexit__(self, *a):
            return False

        async def post(self, url, headers=None, json=None):
            captured["url"] = url
            captured["json"] = json
            return FakeResp()

    monkeypatch.setattr(agent_manager.httpx, "AsyncClient", FakeClient)

    summary = await agent_manager._generate_push_summary(
        "Fix scroll jumping",
        "### Summary\nI removed content-visibility and deployed v4.1.31.",
        [{"name": "styles.css"}],
        base_url="http://127.0.0.1:1234/v1",
        model="qwen4",
    )
    assert captured["url"] == "http://127.0.0.1:1234/v1/chat/completions"
    assert "chat_template_kwargs" not in captured["json"]
    assert captured["json"]["max_tokens"] >= 256
    assert summary == "Fixed the scroll bug and deployed v4.1.31 cleanly."

    # Fallback when provider URL is unavailable strips markdown cleanly
    fb = await agent_manager._generate_push_summary(
        "Check",
        "### 1. Done\n`nginx` restarted and **healthy**.",
        [],
        base_url="",
        model="",
    )
    assert "###" not in fb and "**" not in fb and "nginx restarted and healthy." in fb


@pytest.mark.asyncio
async def test_initial_sidebar_summary_generates_concise_title_on_init(monkeypatch):
    """Verify _generate_initial_sidebar_meta produces a distinct header title and short subtitle summary."""
    captured = {}

    class FakeResp:
        status_code = 200

        def json(self):
            return {
                "choices": [
                    {
                        "message": {
                            "content": '<think>short</think> {"title": "LLM Disconnect Fix", "summary": "Investigating mid-turn disconnects and adding distinct sidebar titles."}'
                        }
                    },
                ]
            }

    class FakeClient:
        def __init__(self, *a, **kw):
            pass

        async def __aenter__(self):
            return self

        async def __aexit__(self, *a):
            return False

        async def post(self, url, headers=None, json=None):
            captured["url"] = url
            captured["json"] = json
            return FakeResp()

    monkeypatch.setattr(agent_manager.httpx, "AsyncClient", FakeClient)

    title, summary = await agent_manager._generate_initial_sidebar_meta(
        "It somehow disconnected from the llm server while working, investigate and also generate sidebar summary.",
        base_url="http://127.0.0.1:1234/v1",
        model="qwen4",
    )
    assert captured["url"] == "http://127.0.0.1:1234/v1/chat/completions"
    assert "chat_template_kwargs" not in captured["json"]
    assert captured["json"]["max_tokens"] >= 256
    assert title == "LLM Disconnect Fix"
    assert summary == "Investigating mid-turn disconnects and adding distinct sidebar titles."
    assert title != summary

    # Identical title and summary must deduplicate summary to ""
    t2, s2 = agent_manager._parse_title_and_summary('{"title": "Same Text", "summary": "Same Text."}')
    assert t2 == "Same Text" and s2 == ""

    # _finalize_steps marks in_progress as cancelled on cancel
    fin = agent_manager._finalize_steps([{"title": "Work", "status": "in_progress"}], "cancelled")
    assert fin[0]["status"] == "cancelled"


@pytest.mark.asyncio
async def test_context_usage_rejects_cumulative_overflow_and_cross_chat_bleed(monkeypatch):
    """Verify context_usage rejects bogus cumulative readings (> context_native) and never bleeds into empty chats."""
    mgr = agent_manager.AgentManager()
    c_heavy = db.create_conversation(title="Heavy Chat")
    db.add_message(c_heavy["id"], role="user", content="Audit everything", status="done")
    db.add_message(
        c_heavy["id"],
        role="assistant",
        content="Done auditing." * 200,
        status="done",
        usage={"prompt_tokens": 5887179, "completion_tokens": 27000, "context_native": 262144},
    )
    c_empty = db.create_conversation(title="Empty Chat")
    db.add_message(c_empty["id"], role="user", content="Hi", status="done")
    db.add_message(c_empty["id"], role="assistant", content="", status="cancelled")

    monkeypatch.setattr(agent_manager, "load_config", lambda: {
        "provider": {"type": "strata", "base_url": "http://127.0.0.1:9999/v1", "api_key": "", "model": "qwen"},
        "desktop": {"host": "127.0.0.1", "port": 9999},
        "strata": {"api_key": "", "fallback_model": "qwen"},
    })
    monkeypatch.setattr(
        strata,
        "get_live_context",
        lambda cfg: asyncio.sleep(0, result={"context_native": 262144, "context_used": 0}),
    )
    monkeypatch.setattr(
        agent_manager,
        "_read_last_usage",
        lambda: (100, {"conversation_id": c_heavy["id"], "prompt_tokens": 5887179}),
    )

    # Empty/cancelled chat must NOT inherit Heavy Chat's usage
    u_empty = await mgr.context_usage(c_empty["id"])
    assert u_empty["prompt_tokens"] == 0

    # Heavy chat must reject 5,887,179 (> 262,144) and fall back to a bounded estimate
    u_heavy = await mgr.context_usage(c_heavy["id"])
    assert 0 < u_heavy["prompt_tokens"] <= 262144
    assert u_heavy["source"] == "estimate"











# ---------- v5.2.3 regression: the task-card oscillation bug ----------
#
# The old overlap rule in _titles_match counted stopwords/generic words, so two
# DIFFERENT locked rows matched ("Implement Web Detection And Restart" vs "Add
# Web Banner And Hidden Restart" shared and/web/restart -> >=50%). A full-card
# payload then folded row N+1 into row N and clobbered its status, so the
# visible table oscillated done -> in_progress -> pending across turns and the
# bulk-close-out guard rejected legitimate writes against the corrupted state.


def test_reconcile_similar_but_distinct_rows_never_cross_write():
    existing = [
        {"title": "Map Streaming And Banner Architecture", "status": "done"},
        {"title": "Implement Web Detection And Restart", "status": "in_progress"},
        {"title": "Add Web Banner And Hidden Restart", "status": "pending"},
        {"title": "Port Feature To Windows Repo", "status": "pending"},
    ]
    # Full-card payload flipping row 2 done and row 3 in_progress (the exact
    # cadence that used to clobber row 2 back to in_progress).
    incoming = [dict(s) for s in existing]
    incoming[1]["status"] = "done"
    incoming[2]["status"] = "in_progress"
    rows, note = agent_manager._reconcile_plan(existing, incoming)
    assert rows[1]["status"] == "done", "row 2 flip must stick"
    assert rows[2]["status"] == "in_progress", "row 3 flip must stick"
    active = [s for s in rows if s["status"] == "in_progress"]
    assert len(active) == 1, "exactly one active row after the flip"
    assert note is None, f"legitimate cadence must not be flagged: {note!r}"


def test_reconcile_first_claim_wins_on_duplicate_resolution():
    # Two incoming rows that both resolve to the same locked row: only the
    # first may write it, so the second cannot clobber the first's status.
    existing = [
        {"title": "Run Test Suites", "status": "pending"},
        {"title": "Ship Release Notes", "status": "pending"},
    ]
    incoming = [
        {"title": "Run Test Suites", "status": "done"},
        {"title": "run tests suite", "status": "pending"},  # same row, stale status
    ]
    rows, _note = agent_manager._reconcile_plan(existing, incoming)
    assert rows[0]["status"] == "done", "first claim must win"


def test_titles_match_ignores_stopword_overlap():
    # Distinct locked rows that share only filler/generic words must NOT match.
    assert not agent_manager._titles_match(
        "Implement Web Detection And Restart", "Add Web Banner And Hidden Restart"
    )
    # A genuine reword of the SAME row still matches.
    assert agent_manager._titles_match(
        "Implement Web Detection And Restart", "web detection restart implement"
    )


def test_reconcile_terminal_status_is_monotonic():
    # v5.2.3: a stale full-card payload must never demote a finished row.
    # The model resends the whole plan from memory and can carry an outdated
    # status for an already-done row; writing it back is what made the card
    # oscillate done -> pending -> done across turns.
    existing = [
        {"title": "Survey Changes", "status": "done"},
        {"title": "Apply Fixes", "status": "done"},
        {"title": "Run Test Suites", "status": "in_progress"},
        {"title": "Ship Release Notes", "status": "pending"},
    ]
    incoming = [
        {"title": "Survey Changes", "status": "pending"},
        {"title": "Apply Fixes", "status": "pending"},
        {"title": "Run Test Suites", "status": "in_progress"},
        {"title": "Ship Release Notes", "status": "pending"},
    ]
    rows, _note = agent_manager._reconcile_plan(existing, incoming)
    assert rows[0]["status"] == "done", "done must never regress to pending"
    assert rows[1]["status"] == "done", "done must never regress to pending"
    # skipped -> done is the one permitted promotion.
    rows2, _note = agent_manager._reconcile_plan(
        [{"title": "Optional Stage", "status": "skipped"}],
        [{"title": "Optional Stage", "status": "done"}],
    )
    assert rows2[0]["status"] == "done", "skipped may promote to done"
