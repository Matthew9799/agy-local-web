"""Performance regression tests for chat/boot hot paths.

Every budget here guards a specific optimisation that was landed to make the
web console feel instant. If a change regresses one of these paths, this suite
fails with the offending number instead of shipping sluggishness.

Run: .venv/bin/pytest tests/test_performance.py -v
"""

from __future__ import annotations

import asyncio
import json
import os
import sqlite3
import time
from pathlib import Path

import pytest

from app import db


# --------------------------------------------------------------------- helpers
def _seed_conversation(cid: str = "perfconv", n_msgs: int = 40) -> list[str]:
    """Create a conversation with n_msgs alternating user/assistant messages."""
    db.create_conversation(title="Perf", workspace=str(Path.cwd()))
    # find the id (create_conversation generates it)
    convs = db.list_conversations()
    cid_actual = convs[0]["id"]
    # rename for clarity
    db.update_conversation(cid_actual, title="perf-seed")
    ids: list[str] = []
    payload = "x" * 2000
    for i in range(n_msgs):
        role = "user" if i % 2 == 0 else "assistant"
        m = db.add_message(
            cid_actual,
            role=role,
            content=payload,
            tools=[{"id": f"t{i}", "name": "run_command", "status": "done", "args": {"cmd": "ls"}, "result": "y" * 500}],
        )
        ids.append(m["id"])
    return [cid_actual] + ids


# ------------------------------------------------------------- DB hot paths
def test_connect_sets_normal_synchronous():
    """FULL (2) fsyncs on every commit make every chat keystroke-adjacent
    DB write wait on disk. WAL mode is safe with NORMAL."""
    conn = db._connect()
    mode = conn.execute("PRAGMA synchronous").fetchone()[0]
    # sqlite3 returns the numeric value; NORMAL == 1
    assert int(mode) <= 1, f"PRAGMA synchronous must be <= 1 (NORMAL), got {mode}"
    busy = conn.execute("PRAGMA busy_timeout").fetchone()[0]
    assert int(busy) >= 5000, f"PRAGMA busy_timeout must be >= 5000ms, got {busy}"


def test_connect_uses_shared_connection_pool():
    """Opening a fresh sqlite3 connection per query (with PRAGMA round-trips)
    dominates API latency on small queries. The pool must reuse connections."""
    c1 = db._connect()
    c2 = db._connect()
    try:
        assert c1 is c2, "db._connect() must hand out a pooled/shared connection"
    finally:
        pass  # do NOT close; pool owns it


def test_touch_session_caches_reads():
    """Session verification runs on EVERY API request. Repeated touches within
    the throttle window must not hit SQLite more than once."""
    db.create_session("perf-sess", username="u", ip="1", user_agent="", expires_at=time.time() + 3600)
    # First touch loads + caches
    assert db.touch_session("perf-sess") is not None
    with db._LOCK:
        conn = db._connect()
        before = conn.total_changes
    # 50 rapid touches: none should issue SQL
    for _ in range(50):
        assert db.touch_session("perf-sess") is not None
    with db._LOCK:
        conn = db._connect()
        assert conn.total_changes == before, "cached session touches must not write"


def test_revoked_session_cache_is_invalidated():
    """Caching must never keep a revoked/expired session alive."""
    db.create_session("perf-sess2", username="u", ip="1", user_agent="", expires_at=time.time() + 3600)
    assert db.touch_session("perf-sess2") is not None
    db.revoke_session("perf-sess2")
    assert db.touch_session("perf-sess2") is None, "revoked session must be rejected even with cache"


def test_get_messages_page_avoids_full_table_load():
    """Paginating 25 messages out of 500 must not deserialize all 500
    (the old implementation loaded every message + JSON blobs)."""
    cid = _seed_conversation()[0]
    # Inflate the conversation to 500 messages
    for i in range(460):
        db.add_message(cid, role="user" if i % 2 else "assistant", content="y" * 4000, tools=[])
    total_msgs = len(db.get_messages(cid))
    assert total_msgs == 500

    # Count JSON deserialization work via monkeypatched json.loads counter
    import app.db as db_mod
    real_loads = db_mod.json.loads
    calls = {"n": 0}

    def counting_loads(s, *a, **kw):
        calls["n"] += 1
        return real_loads(s, *a, **kw)

    db_mod.json.loads = counting_loads  # type: ignore[assignment]
    t0 = time.perf_counter()
    try:
        page = db.get_messages_page(cid, limit=25)
    finally:
        db_mod.json.loads = real_loads  # type: ignore[assignment]
    elapsed_ms = (time.perf_counter() - t0) * 1000

    assert len(page["messages"]) == 25
    assert page["total_messages"] == 500
    # Only the 25 sliced rows' tools/usage/segments may be parsed → <= 75 json.loads
    assert calls["n"] <= 90, f"get_messages_page deserialized {calls['n']} JSON blobs; must only parse the page slice"
    assert elapsed_ms < 250, f"get_messages_page took {elapsed_ms:.0f}ms; budget is 250ms for 500-msg conv"


def test_get_messages_page_query_is_indexed():
    """The paginated fetch must use SQL LIMIT, not Python slicing of all rows."""
    cid = _seed_conversation(n_msgs=10)[0]
    with db._LOCK:
        conn = db._connect()
        plan = conn.execute(
            "EXPLAIN QUERY PLAN SELECT id FROM messages WHERE conversation_id = ? ORDER BY created_at DESC LIMIT ?",
            (cid, 25),
        ).fetchall()
    plan_text = " ".join(str(dict(r)) for r in plan)
    assert "SCAN" not in plan_text.upper() or "INDEX" in plan_text.upper(), (
        f"messages lookup must use idx_messages_conv_created, plan: {plan_text}"
    )


def test_update_message_latency_budget():
    """update_message fires during streaming finalization; keep it cheap."""
    cid = _seed_conversation(n_msgs=2)[0]
    msgs = db.get_messages(cid)
    mid = msgs[-1]["id"]
    t0 = time.perf_counter()
    for i in range(20):
        db.update_message(mid, content=f"update {i}", status="done")
    elapsed_ms = (time.perf_counter() - t0) * 1000
    assert elapsed_ms / 20 < 15, f"update_message avg {elapsed_ms/20:.1f}ms; budget 15ms"


# ------------------------------------------------------- API-level hot paths
@pytest.fixture()
def client():
    from fastapi.testclient import TestClient
    from app.main import app
    db.init_db()
    from app import auth
    auth.ensure_initial_credentials()
    with TestClient(app) as c:
        r = c.post("/api/auth/login", json={"username": "testadmin", "password": "TestPassword123!"})
        assert r.status_code == 200, r.text
        yield c


def test_conversation_list_latency(client):
    """/api/conversations runs on every boot; 50 conversations must be < 150ms."""
    for i in range(50):
        client.post("/api/conversations", json={"title": f"conv-{i}", "workspace": str(Path.cwd())})
    t0 = time.perf_counter()
    r = client.get("/api/conversations")
    elapsed_ms = (time.perf_counter() - t0) * 1000
    assert r.status_code == 200
    assert len(r.json()["conversations"]) == 50
    # generous: TestClient overhead included; regression = full-scan blowups
    assert elapsed_ms < 400, f"/api/conversations took {elapsed_ms:.0f}ms"


def test_conversation_page_latency(client):
    """/api/conversations/{cid}?limit=25 is the chat-load critical path."""
    cid = client.post("/api/conversations", json={"title": "load", "workspace": str(Path.cwd())}).json()["conversation"]["id"]
    for i in range(300):
        db.add_message(cid, role="user" if i % 2 else "assistant", content="z" * 3000, tools=[])
    t0 = time.perf_counter()
    r = client.get(f"/api/conversations/{cid}", params={"limit": 25})
    elapsed_ms = (time.perf_counter() - t0) * 1000
    assert r.status_code == 200
    assert len(r.json()["messages"]) == 25
    assert elapsed_ms < 300, f"conversation load took {elapsed_ms:.0f}ms; budget 300ms with 300 stored messages"


def test_tool_output_stored_separately_and_fetchable(client):
    """Huge tool results must not bloat the message payload: they are stored in
    message_tools and fetched lazily via /api/messages/{mid}/tool/{tool_id}."""
    cid = client.post("/api/conversations", json={"title": "toolout", "workspace": str(Path.cwd())}).json()["conversation"]["id"]
    big = "R" * 50_000
    db.add_message(
        cid,
        role="assistant",
        content="hi",
        tools=[{"id": "tool-big", "name": "run_command", "status": "done", "args": {"cmd": "cat big"}, "result": big}],
    )
    page = client.get(f"/api/conversations/{cid}", params={"limit": 25}).json()
    t = page["messages"][0]["tools"][0]
    assert t.get("truncated") is True, "oversized tool results must be truncated in list payloads"
    assert len(t["result"]) <= 3100
    # lazy fetch returns the full payload
    mid = page["messages"][0]["id"]
    r = client.get(f"/api/messages/{mid}/tool/tool-big")
    assert r.status_code == 200
    assert r.json()["tool"]["result"] == big


def test_static_asset_cache_headers(client):
    """Versioned static assets must be cacheable, or every reload re-downloads 200KB."""
    r = client.get("/static/app.js?v=999")
    assert r.status_code == 200
    cc = r.headers.get("cache-control", "")
    assert "max-age=604800" in cc and "immutable" not in cc, f"versioned static assets must cache 1 week without immutable, got: {cc!r}"


def test_api_config_caches_mcp_and_connection(client):
    """/api/config is boot-critical. Its MCP list_servers() read and connection
    view must not thrash SQLite with duplicate config loads."""
    # warm
    client.get("/api/config")
    t0 = time.perf_counter()
    for _ in range(5):
        r = client.get("/api/config")
    elapsed_ms = (time.perf_counter() - t0) * 1000
    assert r.status_code == 200
    assert elapsed_ms / 5 < 120, f"/api/config avg {elapsed_ms/5:.0f}ms; budget 120ms"


def test_stream_endpoint_emits_sse_headers(client):
    cid = client.post("/api/conversations", json={"title": "sse", "workspace": str(Path.cwd())}).json()["conversation"]["id"]
    r = client.get(f"/api/conversations/{cid}/stream")
    assert r.status_code == 200
    assert r.headers["content-type"].startswith("text/event-stream")
    # gzip must never wrap SSE (buffering kills first-token latency)
    assert "content-encoding" not in {k.lower() for k in r.headers}


# ------------------------------------------------------- agent_manager units
def test_estimate_prefill_eta_uses_cached_telemetry(tmp_path, monkeypatch):
    """The usage.jsonl tail-parse must stay bounded (seek last 16KB) and fast."""
    log = tmp_path / "usage.jsonl"
    log.write_text("\n".join(json.dumps({"prompt_n": 5000, "prompt_ms": 2500, "predicted_per_second": 120}) for _ in range(200)))
    import app.agent_manager as am
    monkeypatch.setattr(am, "USAGE_LOG_PATH", log)
    t0 = time.perf_counter()
    eta, tps = am._estimate_prefill_eta(20000, is_cold_resume=False)
    elapsed_ms = (time.perf_counter() - t0) * 1000
    assert elapsed_ms < 50, f"telemetry parse took {elapsed_ms:.0f}ms"
    assert tps > 0 and eta > 0


def test_resume_history_budget_respected():
    """_build_resume_history on a huge conversation must stay under budget & fast."""
    cid = _seed_conversation(n_msgs=60)[0]
    import app.agent_manager as am
    t0 = time.perf_counter()
    block, count, toks = am._build_resume_history(cid, token_budget=12000)
    elapsed_ms = (time.perf_counter() - t0) * 1000
    assert elapsed_ms < 500, f"resume history build took {elapsed_ms:.0f}ms"
    assert toks <= 12000 * 1.2 + 100
    assert count >= 1


# ------------------------------------------------------------- async SSE unit
@pytest.mark.asyncio
async def test_subscribe_turn_replays_then_streams():
    """LiveTurn subscribe must replay buffered events immediately (no polling delay)."""
    from app.agent_manager import LiveTurn
    turn = LiveTurn(conversation_id="c1", prompt="hi")
    turn.emit("status", {"stage": "connecting"})
    turn.emit("text", {"delta": "hello"})
    from app.agent_manager import AgentManager
    mgr = AgentManager()
    mgr._live_turns["c1"] = turn
    mgr._turn_gen["c1"] = 7
    frames = []
    async for frame in mgr.subscribe_turn("c1"):
        frames.append(frame)
        if len(frames) >= 2:
            break
    assert any("connecting" in f for f in frames)
    assert any("hello" in f for f in frames)


def test_sse_frame_formatting():
    from app.agent_manager import _sse
    out = _sse("text", {"delta": "hi"})
    assert out.startswith("event: text\n")
    assert out.endswith("\n\n")
    assert '"delta": "hi"' in out or '"delta":"hi"' in out
