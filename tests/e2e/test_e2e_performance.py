"""Performance E2E tests: measure real HTTP latencies on the chat critical path.

These guard the "chats load near-instantly" requirement with hard budgets
against the live e2e server (mocked SDK agent, so we measure OUR stack, not
the model).
"""

from __future__ import annotations

import time


def test_chat_load_latency_budget(client):
    """/api/conversations/{cid}?limit=25 must answer in <150ms p95 locally."""
    cid = client.post("/api/conversations", json={"title": "perf", "workspace": "/tmp"}).json()["conversation"]["id"]
    # Seed 200 messages through the same DB the server reads
    from tests.e2e import db_helpers as db

    for i in range(200):
        db.add_message(cid, role="user" if i % 2 else "assistant", content="m" * 2000, tools=[])

    latencies = []
    for _ in range(30):
        t0 = time.perf_counter()
        r = client.get(f"/api/conversations/{cid}", params={"limit": 25})
        latencies.append((time.perf_counter() - t0) * 1000)
        assert r.status_code == 200
    latencies.sort()
    p95 = latencies[int(len(latencies) * 0.95)]
    assert p95 < 150, f"conversation load p95 = {p95:.0f}ms (budget 150ms); slowest={latencies[-3:]}"


def test_first_sse_byte_latency(client):
    """POST /chat must deliver the first SSE frame quickly: all server-side
    work before the model (DB writes, session create, status probe) is cached
    or pooled, so nothing but the mocked model stands between request and
    first byte."""
    cid = client.post("/api/conversations", json={"title": "sse-perf", "workspace": "/tmp"}).json()["conversation"]["id"]
    t0 = time.perf_counter()
    first_byte_ms = None
    with client.stream("POST", f"/api/conversations/{cid}/chat", json={"prompt": "hi"}) as r:
        assert r.status_code == 200
        # Single iterator: record first-chunk latency, then drain so the turn
        # completes cleanly for subsequent tests.
        for chunk in r.iter_raw():
            if first_byte_ms is None:
                assert chunk, "empty first SSE chunk"
                first_byte_ms = (time.perf_counter() - t0) * 1000
    assert first_byte_ms is not None, "no SSE bytes received"
    assert first_byte_ms < 400, f"first SSE byte took {first_byte_ms:.0f}ms (budget 400ms)"


def test_boot_burst_latency(client):
    """The boot burst (config + conversations + auth/me) must stay fast —
    bootApp fires them in parallel so wall time ≈ max(individual)."""
    t0 = time.perf_counter()
    r1 = client.get("/api/config")
    r2 = client.get("/api/conversations")
    r3 = client.get("/api/auth/me")
    elapsed_ms = (time.perf_counter() - t0) * 1000
    assert r1.status_code == 200 and r2.status_code == 200 and r3.status_code == 200
    assert elapsed_ms < 500, f"boot burst took {elapsed_ms:.0f}ms"
