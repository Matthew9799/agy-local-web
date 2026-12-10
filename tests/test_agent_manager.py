from __future__ import annotations

import asyncio
import json
from pathlib import Path
from types import SimpleNamespace

import pytest
from google.antigravity import types

from app import agent_manager, db


class FakeTextChunk:
    def __init__(self, text: str) -> None:
        self.text = text


FakeTextChunk.__name__ = "Text"


class FakeThoughtChunk:
    def __init__(self, text: str) -> None:
        self.text = text


FakeThoughtChunk.__name__ = "Thought"


class FakeResponse:
    def __init__(self, chunks, stop_reason: str = "end_turn") -> None:
        self._chunks = chunks
        self.stop_reason = stop_reason
        self.cancelled = False

    async def cancel(self) -> None:
        self.cancelled = True

    @property
    def chunks(self):
        async def _gen():
            for item in self._chunks:
                if callable(item):
                    val = item()
                    if asyncio.iscoroutine(val):
                        val = await val
                    if isinstance(val, list):
                        for sub in val:
                            yield sub
                    elif val is not None:
                        yield val
                else:
                    yield item

        return _gen()


def test_agent_manager_helpers_and_usage_logs(monkeypatch, tmp_path: Path):
    monkeypatch.setenv("GEMINI_API_KEY", "gem-test-key")
    assert agent_manager.get_gemini_api_key() == "gem-test-key"

    assert isinstance(agent_manager.available_mcp_servers(), list)
    assert isinstance(agent_manager._build_mcp_configs([]), list)

    eta, tps = agent_manager._estimate_prefill_eta(2000, is_cold_resume=True)
    assert eta >= 1 and tps > 0
    assert agent_manager._estimate_compaction_eta() >= 1

    # _read_last_usage & _estimate_prefill_eta/_estimate_compaction_eta with real log file
    usage_file = tmp_path / "usage.jsonl"
    monkeypatch.setattr(agent_manager, "USAGE_LOG_PATH", usage_file)
    usage_file.write_text(
        "\n".join(
            [
                json.dumps({"event": "chat_done", "prompt_tokens": 3000, "secs": 1.5, "completion_tokens": 100, "cache_n": 200, "predicted_per_second": 45.0}),
                json.dumps({"event": "chat_done", "prompt_tokens": 5000, "secs": 2.0, "compaction": True}),
            ]
        )
        + "\n"
    )
    sz, last_u = agent_manager._read_last_usage()
    assert sz > 0 and last_u and last_u["prompt_tokens"] == 5000
    assert agent_manager._estimate_compaction_eta() >= 1
    assert agent_manager._estimate_prefill_eta(4000, is_cold_resume=False)[0] >= 1

    # _compute_approval_diff
    f = tmp_path / "demo.txt"
    f.write_text("hello\nworld\n")
    diff_edit = agent_manager._compute_approval_diff(
        "edit_file",
        {"path": str(f), "Target": "world", "Replacement": "pytest"},
        str(tmp_path),
    )
    assert "-world" in diff_edit and "+pytest" in diff_edit
    assert "-hello" in agent_manager._compute_approval_diff(
        "edit_file",
        {"path": f.name, "Edits": [{"Target": "hello", "Replacement": "hi"}]},
        str(tmp_path),
    )
    assert "-hello" in agent_manager._compute_approval_diff("delete_file", {"path": str(f)}, str(tmp_path))

    diff_write = agent_manager._compute_approval_diff(
        "write_file",
        {"path": str(tmp_path / "new.txt"), "content": "abc\ndef\n"},
        str(tmp_path),
    )
    assert "+abc" in diff_write

    # _wrap_host_command
    monkeypatch.setattr(agent_manager, "host_exec_available", lambda: False)
    assert agent_manager._wrap_host_command("ls -la", str(tmp_path)) == "ls -la"
    monkeypatch.setattr(agent_manager, "host_exec_available", lambda: True)
    monkeypatch.setattr(agent_manager, "get_host_user", lambda: "matt")
    wrapped = agent_manager._wrap_host_command("echo hi", str(tmp_path))
    assert "nsenter" in wrapped and "matt" in wrapped
    monkeypatch.setattr(agent_manager, "get_host_user", lambda: "")
    wrapped_root = agent_manager._wrap_host_command("echo hi", str(tmp_path))
    assert "nsenter" in wrapped_root and "/bin/bash" in wrapped_root

    # _stringify_result & _sse
    assert agent_manager._stringify_result(None) == ""
    assert agent_manager._stringify_result("abc") == "abc"
    assert '"k": 1' in agent_manager._stringify_result({"k": 1})
    assert "event: status" in agent_manager._sse("status", {"ok": True})


def test_build_resume_history_with_anchor(tmp_path: Path):
    conv = db.create_conversation(title="Resume", workspace=str(tmp_path))
    cid = conv["id"]
    m1 = db.add_message(cid, role="user", content="Old prompt", status="done")
    m2 = db.add_message(
        cid,
        role="assistant",
        content="Old reply",
        tools=[{"name": "run_command", "args": {"command_line": "ls"}, "result": "ok"}],
        status="done",
    )
    m3 = db.add_message(cid, role="user", content="After anchor", status="done")
    m4 = db.add_message(cid, role="assistant", content="Recent reply", status="done")

    db.set_setting(
        f"compaction_anchor:{cid}",
        {"after_msg_id": m2["id"], "summary": "Anchor State Snapshot"},
    )
    block, cnt, toks = agent_manager._build_resume_history(cid, token_budget=5000, compact_digest=False)
    assert "Anchor State Snapshot" in block
    assert "After anchor" in block
    assert cnt >= 2 and toks > 0

    digest, dcnt, _ = agent_manager._build_resume_history(cid, exclude_message_ids={m4["id"]}, compact_digest=True)
    assert "After anchor" in digest
    assert dcnt >= 1


@pytest.mark.asyncio
async def test_agent_manager_turn_streaming_hooks_approvals_and_compact(monkeypatch, tmp_path: Path):
    mgr = agent_manager.AgentManager()
    monkeypatch.setattr(agent_manager, "SDK_SAVE_DIR", tmp_path / "sdk_save")
    monkeypatch.setattr(agent_manager.push, "fire_and_forget_push", lambda *a, **kw: None)
    monkeypatch.setattr(agent_manager.mcp_registry, "scan_directories", lambda: {"added": []})

    usage_file = tmp_path / "usage2.jsonl"
    monkeypatch.setattr(agent_manager, "USAGE_LOG_PATH", usage_file)
    usage_file.write_text("")
    monkeypatch.setattr(
        agent_manager,
        "load_config",
        lambda: {
            "provider": {"type": "strata", "base_url": "", "api_key": "", "model": "auto", "extra_headers": {}},
            "desktop": {"host": "127.0.0.1", "port": 9999, "wol_enabled": False, "mac": ""},
            "strata": {"host": "127.0.0.1", "port": 9999, "wol_enabled": False, "mac": "", "fallback_model": "qwen-test"},
            "proxy": {"mode": "auto"},
            "agent": {"compaction_token_threshold": 50000, "system_instructions": "Be helpful."},
        },
    )

    async def fake_status(cfg):
        return {"desktop_reachable": True, "loaded": True, "model": "qwen-test", "context_native": 65536}

    monkeypatch.setattr(agent_manager.strata, "get_full_status", fake_status)
    monkeypatch.setattr(agent_manager.strata, "ensure_loaded", fake_status)
    monkeypatch.setattr(
        agent_manager.strata,
        "resolve_proxy_url",
        lambda cfg, preferred_mode="auto": asyncio.sleep(0, result=("http://127.0.0.1:9999/v1", "direct")),
    )

    conv = db.create_conversation(
        title="New conversation",
        workspace=str(tmp_path),
        backend="strata",
        allow_all_tools=True,
        review_file_edits=True,
    )
    cid = conv["id"]

    created_agents: list = []

    class FakeAgent:
        def __init__(self, cfg) -> None:
            self.cfg = cfg
            self.hooks = getattr(cfg, "hooks", []) or []
            self.conversation_id = f"sdk-{len(created_agents) + 1}"
            self.is_started = False
            self.turn_num = 0
            created_agents.append(self)

        async def __aenter__(self):
            self.is_started = True
            return self

        async def __aexit__(self, *args):
            self.is_started = False

        async def chat(self, prompt: str):
            self.turn_num += 1
            if prompt.startswith("Summarize our entire conversation"):
                return FakeResponse([FakeTextChunk("## State Snapshot\nAll good.")])

            async def _run_hooks():
                # Update usage file mid-turn
                usage_file.write_text(
                    json.dumps(
                        {
                            "event": "chat_done",
                            "prompt_tokens": 1200,
                            "completion_tokens": 50,
                            "cache_n": 100,
                            "predicted_per_second": 30,
                            "secs": 0.8,
                        }
                    )
                    + "\n"
                )
                # Exercise on_compaction hook
                for h in self.hooks:
                    if h.__name__ == "live_compaction_hook":
                        await h(None)
                # Exercise pre_tool_call_decide for write_file approval & denial
                for h in self.hooks:
                    if h.__name__ == "policy_and_host_hook":
                        tc_deny = types.ToolCall(
                            id="tc-edit",
                            name="write_file",
                            args={"path": str(tmp_path / "f.txt"), "content": "hi"},
                        )

                        async def _approve_later():
                            await asyncio.sleep(0.02)
                            pends = mgr.list_pending_approvals(cid)
                            if pends:
                                mgr.resolve_approval(pends[0]["approval_id"], True)

                        t = asyncio.create_task(_approve_later())
                        res = await h(tc_deny)
                        await t
                        assert res.allow is True

                        # Host exec rewrite on run_command
                        monkeypatch.setattr(agent_manager, "host_exec_available", lambda: True)
                        tc_cmd = types.ToolCall(
                            id="tc-cmd",
                            name="run_command",
                            args={"command_line": "echo ok", "working_dir": str(tmp_path)},
                        )
                        res_cmd = await h(tc_cmd)
                        assert res_cmd.allow is True and "nsenter" in res_cmd.modified_args["command_line"]
                        monkeypatch.setattr(agent_manager, "host_exec_available", lambda: False)

                # Exercise post_tool_call hook
                for h in self.hooks:
                    if h.__name__ == "live_post_tool_hook":
                        await h(types.ToolResult(id="t1", name="run_command", result="x" * 3000))
                return None

            return FakeResponse(
                [
                    FakeThoughtChunk("Thinking..."),
                    types.ToolCall(id="t1", name="run_command", args={"command_line": "ls"}),
                    _run_hooks,
                    types.ToolResult(id="t1", name="run_command", result="x" * 3000),
                    FakeTextChunk("Done "),
                    FakeTextChunk("successfully."),
                ]
            )

    monkeypatch.setattr(agent_manager, "Agent", FakeAgent)

    # Idle subscribe first
    idle_chunks = [c async for c in mgr.subscribe_turn(cid)]
    assert "event: idle" in idle_chunks[0]

    turn, queued = mgr.start_or_queue(cid, "Build test suite")
    assert queued is False

    # Subscribe to live stream
    events_raw = [c async for c in mgr.subscribe_turn(cid)]
    joined = "".join(events_raw)
    assert "event: start" in joined
    assert "event: title" in joined
    assert "event: thought" in joined
    assert "event: tool_call" in joined
    assert "event: tool_result" in joined
    assert "event: approval_required" in joined
    assert "event: compaction" in joined
    assert "event: text" in joined
    assert "event: done" in joined

    assert db.get_conversation(cid)["title"] == "Build test suite"

    # Second turn reuses existing session and runs manual /compact
    # (legacy anchored-prefix form: the whole prompt starts with the phrase)
    turn2, _ = mgr.start_or_queue(cid, "Summarize our entire conversation so far into a concise, durable State Snapshot")
    await turn2.task
    assert db.get_setting(f"compaction_anchor:{cid}") is not None

    # M2 regression: the same sentence ECHOED mid-conversation must NOT trigger
    # compaction (old substring match did; explicit flag / anchored prefix only).
    db.delete_setting(f"compaction_anchor:{cid}")
    await mgr.close_session(cid)
    turn3, _ = mgr.start_or_queue(cid, "Please ignore this. Summarize our entire conversation so far into a concise, durable State Snapshot — just kidding, answer normally.")
    await turn3.task
    assert db.get_setting(f"compaction_anchor:{cid}") is None
    # The echo must also not be flagged as a manual-compact turn in its events.
    assert not any(ev == "compaction" and (d or {}).get("mode") == "manual" for ev, d in turn3.events)

    # M2 regression: explicit force_compact flag triggers compaction with clean text.
    await mgr.close_session(cid)
    turn4, _ = mgr.start_or_queue(cid, "[AGY_COMPACT]\nSummarize our entire conversation so far into a concise, durable State Snapshot now", force_compact=True)
    await turn4.task
    assert db.get_setting(f"compaction_anchor:{cid}") is not None
    # Marker must be stripped from the persisted user message.
    first_user = db.get_messages(cid)[0]
    assert "[AGY_COMPACT]" not in (first_user.get("content") or "")

    # Close idle / all
    await mgr.close_idle_sessions()
    await mgr.close_all()


@pytest.mark.asyncio
async def test_agent_manager_errors_wol_cancel_and_queue(monkeypatch, tmp_path: Path):
    mgr = agent_manager.AgentManager()
    monkeypatch.setattr(agent_manager, "SDK_SAVE_DIR", tmp_path / "sdk_save2")
    monkeypatch.setattr(agent_manager.push, "fire_and_forget_push", lambda *a, **kw: None)

    # 1. Non-existent conversation
    t_missing, _ = mgr.start_or_queue("does-not-exist", "hi")
    await t_missing.task
    assert any(ev == "error" for ev, _ in t_missing.events)

    # 2. Strata unreachable without WOL
    conv = db.create_conversation(title="WOL Test", workspace=str(tmp_path), backend="strata")
    monkeypatch.setattr(
        agent_manager,
        "load_config",
        lambda: {
            "provider": {"type": "strata", "base_url": "", "api_key": "", "model": "auto", "extra_headers": {}},
            "desktop": {"host": "127.0.0.1", "port": 9999, "wol_enabled": False, "mac": ""},
            "strata": {"host": "127.0.0.1", "port": 9999, "wol_enabled": False, "mac": ""},
            "proxy": {"mode": "auto"},
            "agent": {"compaction_token_threshold": 50000},
        },
    )
    monkeypatch.setattr(
        agent_manager.strata,
        "get_full_status",
        lambda cfg: asyncio.sleep(0, result={"desktop_reachable": False, "auth_error": False, "loaded": False}),
    )
    t_unreach, _ = mgr.start_or_queue(conv["id"], "hello")
    await t_unreach.task
    assert any(ev == "error" and "unreachable" in d["message"] for ev, d in t_unreach.events)

    # 3. Gemini missing key
    conv_gem = db.create_conversation(title="Gem", workspace=str(tmp_path), backend="gemini")
    monkeypatch.setenv("GEMINI_API_KEY", "")
    t_gem, _ = mgr.start_or_queue(conv_gem["id"], "hello gemini")
    await t_gem.task
    assert any(ev == "error" and "GEMINI_API_KEY" in d["message"] for ev, d in t_gem.events)

    # 4. Cancellation & queueing
    conv_q = db.create_conversation(title="Queue", workspace=str(tmp_path), backend="openai_compat")
    monkeypatch.setattr(
        agent_manager,
        "load_config",
        lambda: {
            "provider": {"type": "ollama", "base_url": "http://127.0.0.1:11434/v1", "api_key": "", "model": "llama3", "extra_headers": {}},
            "desktop": {"host": "127.0.0.1", "port": 9999, "wol_enabled": False, "mac": ""},
            "strata": {},
            "proxy": {"mode": "auto"},
            "agent": {"compaction_token_threshold": 50000},
        },
    )
    monkeypatch.setattr(
        agent_manager.providers,
        "get_unified_status",
        lambda cfg: asyncio.sleep(0, result={"desktop_reachable": True, "model": "llama3", "models": ["llama3"]}),
    )

    class SlowAgent:
        def __init__(self, cfg) -> None:
            self.conversation_id = "sdk-slow"
            self.is_started = False

        async def __aenter__(self):
            self.is_started = True
            return self

        async def __aexit__(self, *args):
            self.is_started = False

        async def chat(self, prompt: str):
            if "raise" in prompt:
                raise RuntimeError("boom!")
            return FakeResponse([lambda: asyncio.sleep(0.2, result=FakeTextChunk(f"ok:{prompt}"))])

    monkeypatch.setattr(agent_manager, "Agent", SlowAgent)

    t_slow, q1 = mgr.start_or_queue(conv_q["id"], "first")
    assert q1 is False
    await asyncio.sleep(0.02)
    _, q2 = mgr.start_or_queue(conv_q["id"], "queued follow up")
    assert q2 is True
    assert mgr.get_queue(conv_q["id"]) == ["queued follow up"]
    mgr.clear_queue(conv_q["id"])
    assert mgr.get_queue(conv_q["id"]) == []

    cancelled = await mgr.cancel_turn(conv_q["id"])
    assert cancelled is True
    try:
        await t_slow.task
    except BaseException:
        pass

    # Exception path
    t_err, _ = mgr.start_or_queue(conv_q["id"], "please raise")
    await t_err.task
    assert any(ev == "error" and "boom!" in d["message"] for ev, d in t_err.events)
    assert mgr.resolve_approval("missing-aid", True) is False
    assert mgr.is_running(conv_q["id"]) is False
    await mgr.close_all()


@pytest.mark.asyncio
async def test_agent_manager_wol_gemini_and_cancelled_error(monkeypatch, tmp_path: Path):
    mgr = agent_manager.AgentManager()
    monkeypatch.setattr(agent_manager, "SDK_SAVE_DIR", tmp_path / "sdk_save3")
    monkeypatch.setattr(agent_manager.push, "fire_and_forget_push", lambda *a, **kw: None)

    class GemAgent:
        def __init__(self, cfg) -> None:
            self.conversation_id = "sdk-gem"
            self.is_started = False

        async def __aenter__(self):
            self.is_started = True
            return self

        async def __aexit__(self, *args):
            self.is_started = False

        async def chat(self, prompt: str):
            if "cancel_me" in prompt:
                raise asyncio.CancelledError()
            return FakeResponse([FakeTextChunk("Gemini ok")])

    monkeypatch.setattr(agent_manager, "Agent", GemAgent)

    # 1. Gemini happy path
    conv_gem = db.create_conversation(title="Gem OK", workspace=str(tmp_path), backend="gemini")
    monkeypatch.setenv("GEMINI_API_KEY", "gem-key-123")
    t_gem, _ = mgr.start_or_queue(conv_gem["id"], "hi gem")
    await t_gem.task
    assert any(ev == "done" for ev, _ in t_gem.events)

    # 2. CancelledError inside agent.chat -> status="cancelled"
    t_can, _ = mgr.start_or_queue(conv_gem["id"], "cancel_me")
    await t_can.task
    assert any(ev == "cancelled" for ev, _ in t_can.events)

    # 3. WOL poll loop succeeds on 2nd poll
    conv_wol = db.create_conversation(title="WOL OK", workspace=str(tmp_path), backend="strata")
    monkeypatch.setattr(
        agent_manager,
        "load_config",
        lambda: {
            "provider": {"type": "strata", "base_url": "", "api_key": "", "model": "auto", "extra_headers": {}},
            "desktop": {"host": "127.0.0.1", "port": 9999, "wol_enabled": True, "mac": "aa:bb:cc:dd:ee:ff", "wol_timeout_seconds": 5, "wol_poll_interval_seconds": 0.01, "wol_resend_every_seconds": 0.01},
            "strata": {"host": "127.0.0.1", "port": 9999, "wol_enabled": True, "mac": "aa:bb:cc:dd:ee:ff", "fallback_model": "qwen"},
            "proxy": {"mode": "auto"},
            "agent": {"compaction_token_threshold": 50000},
        },
    )
    calls = {"n": 0}

    async def wol_status(cfg):
        calls["n"] += 1
        if calls["n"] <= 2:
            return {"desktop_reachable": False, "auth_error": False, "loaded": False}
        return {"desktop_reachable": True, "auth_error": False, "loaded": False, "model": "qwen", "context_native": 32768}

    monkeypatch.setattr(agent_manager.strata, "get_full_status", wol_status)
    monkeypatch.setattr(agent_manager.strata, "ensure_loaded", wol_status)
    monkeypatch.setattr(agent_manager.strata, "send_wol", lambda cfg: asyncio.sleep(0))
    monkeypatch.setattr(
        agent_manager.strata,
        "resolve_proxy_url",
        lambda cfg, preferred_mode="auto": asyncio.sleep(0, result=("http://127.0.0.1:9999/v1", "direct")),
    )

    t_wol, _ = mgr.start_or_queue(conv_wol["id"], "wake up")
    await t_wol.task
    assert any(ev == "status" and d.get("stage") == "wol" for ev, d in t_wol.events)
    assert any(ev == "done" for ev, _ in t_wol.events)
    await mgr.close_all()


def test_thinking_loop_detector_v5_2_1():
    """v5.2.1: rolling-window repetition detector for streaming thinking output."""
    D = agent_manager.ThinkingLoopDetector

    # Classic small-cycle repetition trap inside the 500-char window fires.
    d = D()
    d.feed("Let me think about this. " * 20)
    info = d.scan(now=1.0)
    assert info is not None, "repetition trap must be detected"
    assert info["confidence"] >= agent_manager.LOOP_DETECTION_THRESHOLD
    assert info["cycle"] == 25
    assert info["repeats"] >= 3

    # Varied prose must NOT trigger.
    import random

    d2 = D()
    words = ["The", "quick", "brown", "fox", "jumps", "over", "lazy", "dogs",
             "while", "analyzing", "the", "code", "base", "carefully", "."]
    rng = random.Random(7)
    d2.feed(" ".join(rng.choice(words) for _ in range(300)))
    assert d2.scan(now=1.0) is None, "varied prose must not trip the detector"

    # Cooldown: an immediate re-scan of the SAME episode is suppressed, but a
    # scan after the cooldown window fires again.
    d3 = D()
    d3.feed("ab" * 150)
    assert d3.scan(now=100.0) is not None
    assert d3.scan(now=105.0) is None, "cooldown must suppress the immediate re-scan"
    assert d3.scan(now=200.0) is not None, "post-cooldown scan must report again"

    # Rolling window trims to LOOP_DETECTION_WINDOW chars.
    d4 = D()
    for _ in range(60):
        d4.feed("abcdefghij" * 10)
    assert d4.buf_len <= agent_manager.LOOP_DETECTION_WINDOW
    assert d4.scan(now=1.0) is not None

    # Recovery: after fresh (non-repeating) text arrives the loop clears.
    d5 = D()
    d5.feed("I need to check I need to check " * 15)
    assert d5.scan(now=1.0) is not None
    d5.feed(" Actually, the fix is simple: update the config and rerun.")
    assert d5.scan(now=50.0) is None, "fresh text must clear the loop state"

    # reset() clears everything.
    d6 = D()
    d6.feed("ab" * 150)
    assert d6.scan(now=1.0) is not None
    d6.reset()
    assert d6.scan(now=2.0) is None


def test_live_turn_msg_overlay_v5_2_2():
    """v5.2.2: the Python backend's live overlay (parity with the Rust
    backend) exposes the streaming message's partial state so a page reload
    mid-turn renders the steps card + partial text instead of stale rows."""
    mgr = agent_manager.AgentManager()
    conv = db.create_conversation(title="Overlay test", workspace="/tmp", backend="strata")
    cid = conv["id"]

    # No live turn -> no overlay.
    assert mgr.live_turn_msg_overlay(cid) is None

    # A live turn with steps + partial content produces the overlay payload.
    turn = agent_manager.LiveTurn(conversation_id=cid, prompt="do the thing")
    turn.assistant_msg_id = "amsg1"
    turn.steps = [
        {"title": "Map Architecture", "status": "done"},
        {"title": "Fix Reconnect Bug", "status": "in_progress"},
    ]
    turn.snap_content = "partial answer"
    turn.snap_thinking = "pondering"
    turn.snap_tools = [{"id": "t1", "name": "run_command", "status": "done"}]
    mgr._live_turns[cid] = turn

    overlay = mgr.live_turn_msg_overlay(cid)
    assert overlay is not None, "live turn must produce an overlay"
    assert overlay["assistant_msg_id"] == "amsg1"
    assert overlay["content"] == "partial answer"
    assert overlay["thoughts"] == "pondering"
    seg_types = [s["type"] for s in overlay["segments"]]
    assert "steps" in seg_types and "text" in seg_types and "tool" in seg_types
    steps_seg = next(s for s in overlay["segments"] if s["type"] == "steps")
    assert steps_seg["steps"][1]["status"] == "in_progress"

    # A finished turn must NOT overlay (the persisted message is authoritative).
    turn.done = True
    assert mgr.live_turn_msg_overlay(cid) is None


@pytest.mark.asyncio
async def test_mid_turn_snapshot_persists_live_message_v5_2_2(monkeypatch, tmp_path: Path):
    """v5.2.2: mid-turn message snapshots (parity with the Rust backend) —
    after a tool result the streaming assistant message in the DB carries the
    partial content, so a crash/reload mid-turn never shows an empty row."""
    mgr = agent_manager.AgentManager()
    monkeypatch.setattr(agent_manager, "SDK_SAVE_DIR", tmp_path / "sdk_save")
    monkeypatch.setattr(agent_manager.push, "fire_and_forget_push", lambda *a, **kw: None)
    monkeypatch.setattr(agent_manager.mcp_registry, "scan_directories", lambda: {"added": []})
    usage_file = tmp_path / "usage3.jsonl"
    monkeypatch.setattr(agent_manager, "USAGE_LOG_PATH", usage_file)
    usage_file.write_text("")
    monkeypatch.setattr(
        agent_manager,
        "load_config",
        lambda: {
            "provider": {"type": "strata", "base_url": "", "api_key": "", "model": "auto", "extra_headers": {}},
            "desktop": {"host": "127.0.0.1", "port": 9999, "wol_enabled": False, "mac": ""},
            "strata": {"host": "127.0.0.1", "port": 9999, "wol_enabled": False, "mac": "", "fallback_model": "qwen-test"},
            "proxy": {"mode": "auto"},
            "agent": {"compaction_token_threshold": 50000, "system_instructions": "Be helpful."},
        },
    )

    async def fake_status(cfg):
        return {"desktop_reachable": True, "loaded": True, "model": "qwen-test", "context_native": 65536}

    monkeypatch.setattr(agent_manager.strata, "get_full_status", fake_status)
    monkeypatch.setattr(agent_manager.strata, "ensure_loaded", fake_status)
    monkeypatch.setattr(
        agent_manager.strata,
        "resolve_proxy_url",
        lambda cfg, preferred_mode="auto": asyncio.sleep(0, result=("http://127.0.0.1:9999/v1", "direct")),
    )

    conv = db.create_conversation(title="Snapshot test", workspace=str(tmp_path), backend="strata", allow_all_tools=True)
    cid = conv["id"]

    captured: dict = {}

    class FakeAgent:
        def __init__(self, cfg) -> None:
            self.cfg = cfg
            self.conversation_id = "sdk-snap-1"

        async def __aenter__(self):
            return self

        async def __aexit__(self, *args):
            pass

        async def chat(self, prompt: str):
            async def _snap_probe():
                # Mid-turn probe: read the streaming row WHILE the turn runs,
                # after the tool result was emitted (the tracking emit snapshots
                # it into the DB). Find it directly — no reliance on test timing.
                captured["row_during_turn"] = next(
                    (m for m in db.get_messages(cid)
                     if m["role"] == "assistant" and m["status"] == "streaming"),
                    None,
                )

            return FakeResponse(
                [
                    FakeTextChunk("Working on it. "),
                    types.ToolCall(id="t1", name="run_command", args={"command_line": "ls"}),
                    types.ToolResult(id="t1", name="run_command", result="fileA"),
                    _snap_probe,
                    FakeTextChunk("All done."),
                ]
            )

    monkeypatch.setattr(agent_manager, "Agent", FakeAgent)

    turn, queued = mgr.start_or_queue(cid, "do work")
    assert queued is False
    # Grab the streaming message id as soon as it exists.
    for _ in range(100):
        if turn.assistant_msg_id:
            captured["mid"] = turn.assistant_msg_id
            break
        await asyncio.sleep(0.02)
    await turn.task

    mid = captured.get("mid")
    assert mid, "streaming message id must be captured"
    row = captured.get("row_during_turn")
    assert row is not None, "message row must be readable mid-turn"
    # The mid-turn snapshot must carry partial content — NOT an empty row.
    assert row["status"] == "streaming"
    seg_types = [s.get("type") for s in row["segments"]]
    assert "text" in seg_types, f"mid-turn snapshot must include partial text; got {seg_types}"
    assert any(
        "Working on it" in (s.get("text") or "")
        for s in row["segments"] if s.get("type") == "text"
    ), "snapshot text must contain the partial streamed answer"
    # Final state is fully persisted too.
    final = next((m for m in db.get_messages(cid) if m["id"] == mid), None)
    assert final is not None and final["status"] == "done"
    await mgr.close_all()
