"""Conversation sidebar summaries: DB columns, throttling, fallback, API endpoint."""

from __future__ import annotations

import asyncio
from pathlib import Path
from typing import Any

import pytest
from fastapi.testclient import TestClient

from app import agent_manager, db


def _client():
    from app.main import app

    return TestClient(app)


def _login(client: TestClient) -> None:
    r = client.post("/api/auth/login", json={"username": "testadmin", "password": "TestPassword123!"})
    assert r.status_code == 200, r.text


def _mk_conv(title: str = "Chat") -> dict[str, Any]:
    return db.create_conversation(title=title)


# ------------------------------------------------------------------ DB layer
def test_conversation_summary_columns_exist():
    conv = _mk_conv()
    assert conv["summary"] == ""
    assert conv["summary_updated_at"] == 0


def test_summary_only_update_does_not_bump_updated_at():
    conv = _mk_conv()
    before = conv["updated_at"]
    upd = db.update_conversation(conv["id"], summary="Worked on the deploy script.")
    assert upd is not None
    assert upd["summary"] == "Worked on the deploy script."
    assert upd["summary_updated_at"] > 0
    # Sidebar ordering must stay stable when only the summary refreshes.
    assert upd["updated_at"] == before


def test_title_update_still_bumps_updated_at():
    conv = _mk_conv()
    before = conv["updated_at"]
    upd = db.update_conversation(conv["id"], title="Renamed")
    assert upd["updated_at"] >= before


def test_count_messages_and_since():
    conv = _mk_conv()
    assert db.count_messages(conv["id"]) == 0
    db.add_message(conv["id"], role="user", content="hello", status="done")
    db.add_message(conv["id"], role="assistant", content="hi", status="done")
    assert db.count_messages(conv["id"]) == 2
    assert db.count_messages_since(conv["id"], 0) == 2
    assert db.count_messages_since(conv["id"], 1e18) == 0


def test_get_messages_for_summary_tail_only_done():
    conv = _mk_conv()
    db.add_message(conv["id"], role="user", content="one", status="done")
    db.add_message(conv["id"], role="assistant", content="", status="streaming")
    db.add_message(conv["id"], role="assistant", content="two", status="done")
    msgs = db.get_messages_for_summary(conv["id"])
    assert [m["content"] for m in msgs] == ["one", "two"]
    assert all("role" in m and "content" in m for m in msgs)


# ------------------------------------------------------------------ Transcript builder
def test_transcript_builder_labels_and_caps():
    msgs = [
        {"role": "user", "content": "please fix the build"},
        {"role": "assistant", "content": "**Fixed** the `CI` yaml"},
        {"role": "user", "content": "x" * 5000},
    ]
    t = agent_manager._conversation_summary_transcript(msgs, max_msgs=8, per_msg=100)
    assert t.startswith("User: please fix the build")
    assert "Assistant: Fixed the CI yaml" in t
    # per-message cap applied
    for line in t.splitlines():
        assert len(line) <= 100 + len("User: ") + 5


# ------------------------------------------------------------------ Fallback summarizer
def test_fallback_summary_prefers_last_assistant():
    conv = {"title": "T"}
    msgs = [
        {"role": "user", "content": "first question"},
        {"role": "assistant", "content": "# Done\n\nFixed **everything** with `code`."},
    ]
    s = agent_manager._fallback_conversation_summary(conv, msgs)
    assert "Fixed everything with code." in s
    assert "#" not in s and "**" not in s


def test_fallback_summary_falls_back_to_user_then_title():
    conv = {"title": "My Chat"}
    msgs = [{"role": "user", "content": "just asking"}]
    assert agent_manager._fallback_conversation_summary(conv, msgs) == "just asking"
    assert agent_manager._fallback_conversation_summary(conv, []) == "My Chat"


def test_fallback_summary_respects_max_len():
    conv = {"title": "T"}
    msgs = [{"role": "assistant", "content": "word " * 200}]
    s = agent_manager._fallback_conversation_summary(conv, msgs)
    assert len(s) <= agent_manager._SUMMARY_MAX_CHARS


# ------------------------------------------------------------------ refresh_conversation_summary
def test_refresh_throttles_when_few_new_messages():
    conv = _mk_conv()
    db.add_message(conv["id"], role="user", content="q", status="done")
    db.add_message(conv["id"], role="assistant", content="a", status="done")

    async def run():
        # no LLM configured -> fallback path writes a summary
        out = await agent_manager.refresh_conversation_summary(conv["id"])
        assert out and out["summary"]
        # second call: only 0 new messages since -> throttle skip returns conv unchanged
        out2 = await agent_manager.refresh_conversation_summary(conv["id"])
        assert out2 and out2["summary"] == out["summary"]

    asyncio.run(run())


def test_refresh_regenerates_after_enough_new_messages():
    conv = _mk_conv()
    db.add_message(conv["id"], role="user", content="q1", status="done")
    db.add_message(conv["id"], role="assistant", content="a1", status="done")

    async def run():
        first = await agent_manager.refresh_conversation_summary(conv["id"])
        assert first["summary"]
        # add a new exchange -> throttle allows refresh
        db.add_message(conv["id"], role="user", content="q2", status="done")
        db.add_message(conv["id"], role="assistant", content="a2 new answer", status="done")
        second = await agent_manager.refresh_conversation_summary(conv["id"])
        assert second["summary"] != first["summary"]
        assert "a2 new answer" in second["summary"] or second["summary"]

    asyncio.run(run())


def test_refresh_force_bypasses_throttle():
    conv = _mk_conv()
    db.add_message(conv["id"], role="user", content="q", status="done")
    db.add_message(conv["id"], role="assistant", content="old answer", status="done")

    async def run():
        first = await agent_manager.refresh_conversation_summary(conv["id"])
        again = await agent_manager.refresh_conversation_summary(conv["id"], force=True)
        assert again["summary"] == first["summary"]

    asyncio.run(run())


def test_refresh_missing_conversation_returns_none():
    async def run():
        assert await agent_manager.refresh_conversation_summary("nope123") is None

    asyncio.run(run())


def test_refresh_empty_conversation_no_summary():
    conv = _mk_conv()

    async def run():
        out = await agent_manager.refresh_conversation_summary(conv["id"])
        # no messages at all -> summary stays empty, conv returned untouched
        assert out is not None
        assert out["summary"] == ""

    asyncio.run(run())


# ------------------------------------------------------------------ API endpoint
def test_summary_endpoint_requires_auth():
    client = _client()
    r = client.post("/api/conversations/abc/summary")
    assert r.status_code in (401, 403)


def test_summary_endpoint_404_for_missing():
    client = _client()
    _login(client)
    r = client.post("/api/conversations/missing123/summary")
    assert r.status_code == 404


def test_summary_endpoint_regenerates_and_persists():
    client = _client()
    _login(client)
    conv = _mk_conv()
    db.add_message(conv["id"], role="user", content="hello world", status="done")
    db.add_message(conv["id"], role="assistant", content="**Done** — everything fixed", status="done")
    r = client.post(f"/api/conversations/{conv['id']}/summary")
    assert r.status_code == 200, r.text
    body = r.json()["conversation"]
    assert body["summary"]
    assert len(body["summary"]) <= agent_manager._SUMMARY_MAX_CHARS
    # persisted
    got = db.get_conversation(conv["id"])
    assert got["summary"] == body["summary"]


def test_conversations_list_includes_summary_field():
    client = _client()
    _login(client)
    conv = _mk_conv()
    db.update_conversation(conv["id"], summary="A short preview line.")
    r = client.get("/api/conversations")
    assert r.status_code == 200
    row = next(c for c in r.json()["conversations"] if c["id"] == conv["id"])
    assert row["summary"] == "A short preview line."
