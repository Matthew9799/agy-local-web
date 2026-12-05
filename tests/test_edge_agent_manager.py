"""Edge-case tests pushing app/agent_manager.py toward 100% line coverage."""

from __future__ import annotations

import asyncio
import json
from pathlib import Path
from types import SimpleNamespace

import pytest
from google.antigravity import types

from app import agent_manager, db


class _Text:
    def __init__(self, text: str) -> None:
        self.text = text


_Text.__name__ = "Text"


class _Resp:
    def __init__(self, chunks, stop_reason: str = "end_turn") -> None:
        self._chunks = chunks
        self.stop_reason = stop_reason
        self.cancelled = False

    async def cancel(self) -> None:
        self.cancelled = True

    @property
    def chunks(self):
        async def _gen():
            for c in self._chunks:
                if callable(c):
                    v = c()
                    if asyncio.iscoroutine(v):
                        v = await v
                    if v is not None:
                        yield v
                else:
                    yield c

        return _gen()


def test_agent_manager_telemetry_diff_resume_and_stringify_edges(monkeypatch, tmp_path: Path):
    # get_gemini_api_key from llm_connection DB setting
    db.set_setting("llm_connection", {"type": "gemini", "api_key": "db-gem-key"})
    assert agent_manager.get_gemini_api_key() == "db-gem-key"
    db.delete_setting("llm_connection")

    # _estimate_prefill_eta / _estimate_compaction_eta / _read_last_usage edge cases
    missing = tmp_path / "missing.jsonl"
    monkeypatch.setattr(agent_manager, "USAGE_LOG_PATH", missing)
    assert agent_manager._read_last_usage() == (0, None)
    assert agent_manager._estimate_prefill_eta(500, False)[0] >= 1
    assert agent_manager._estimate_compaction_eta() >= 5

    ws_only = tmp_path / "ws.jsonl"
    ws_only.write_text("   \n  \n")
    monkeypatch.setattr(agent_manager, "USAGE_LOG_PATH", ws_only)
    assert agent_manager._read_last_usage()[1] is None

    mixed = tmp_path / "mixed.jsonl"
    mixed.write_text(
        "\n".join(
            [
                "{bad-json",
                json.dumps({"prompt_n": 1500, "prompt_ms": 1000, "predicted_per_second": 40}),
                json.dumps({"prompt_n": 100, "prompt_ms": 500, "predicted_per_second": 60}),
                json.dumps({"prompt_n": 0, "prompt_ms": 0}),
            ]
        )
        + "\n"
    )
    monkeypatch.setattr(agent_manager, "USAGE_LOG_PATH", mixed)
    eta, tps = agent_manager._estimate_prefill_eta(2000, is_cold_resume=False)
    assert eta >= 1 and tps >= 100
    assert agent_manager._estimate_compaction_eta() >= 5

    # Read exception paths
    dir_path = tmp_path / "dir.jsonl"
    dir_path.mkdir()
    monkeypatch.setattr(agent_manager, "USAGE_LOG_PATH", dir_path)
    assert agent_manager._read_last_usage() == (0, None)
    assert agent_manager._estimate_prefill_eta(500, True)[0] >= 1
    assert agent_manager._estimate_compaction_eta() >= 5

    # _compute_approval_diff edge cases
    assert agent_manager._compute_approval_diff("edit_file", {}, str(tmp_path)) == ""
    assert agent_manager._compute_approval_diff("edit_file", {"path": str(tmp_path)}, str(tmp_path)) == ""  # directory -> read_text fails
    assert agent_manager._compute_approval_diff("edit_file", {"path": "x.txt"}, str(tmp_path)) == ""  # new_text is None

    tf = tmp_path / "target.txt"
    tf.write_text("alpha beta gamma\n")
    assert "+delta" in agent_manager._compute_approval_diff(
        "write_file", {"path": str(tf), "content": "delta\n", "append": True}, str(tmp_path)
    )
    assert "-alpha beta gamma" in agent_manager._compute_approval_diff(
        "edit_file",
        {"path": str(tf), "TargetContent": "beta", "ReplacementContent": "BETA"},
        str(tmp_path),
    )
    assert "-alpha" in agent_manager._compute_approval_diff(
        "edit_file",
        {"path": str(tf), "Edits": ["skip-non-dict", {"Target": "alpha", "Replacement": "ALPHA"}]},
        str(tmp_path),
    )

    # _build_resume_history non-compact with tool result + error + clipping
    conv = db.create_conversation(title="Clip", workspace=str(tmp_path))
    db.add_message(
        conv["id"],
        role="assistant",
        content="A" * 6000,
        tools=[{"name": "bash", "args": {"cmd": "ls"}, "result": "ok", "error": "warn"}],
        status="done",
    )
    block, cnt, _ = agent_manager._build_resume_history(conv["id"], token_budget=100, compact_digest=False)
    assert cnt == 1 and "ERROR=warn" in block and "-> ok" in block

    # _stringify_result fallback when json.dumps raises
    class Unserializable:
        def __str__(self):
            return "unserializable-obj"

    monkeypatch.setattr(agent_manager.json, "dumps", lambda *a, **kw: (_ for _ in ()).throw(TypeError("no")))
    assert agent_manager._stringify_result(Unserializable()) == "unserializable-obj"


@pytest.mark.asyncio
async def test_agent_manager_steering_approvals_close_and_subscribe_keepalive(monkeypatch, tmp_path: Path):
    mgr = agent_manager.AgentManager()
    monkeypatch.setattr(agent_manager, "SDK_SAVE_DIR", tmp_path / "sdk_edge1")
    monkeypatch.setattr(agent_manager.push, "fire_and_forget_push", lambda *a, **kw: None)

    # subscribe_turn: keep-alive on TimeoutError + replay when done=True
    lt = agent_manager.LiveTurn(conversation_id="c-sub", prompt="p")
    lt.emit("status", {"stage": "connecting"})
    mgr._live_turns["c-sub"] = lt

    orig_wait_for = asyncio.wait_for
    timed_out_once = False

    async def fake_wait_for(aw, timeout):
        nonlocal timed_out_once
        if not timed_out_once:
            timed_out_once = True
            if hasattr(aw, "close"):
                aw.close()
            lt.finish()
            raise asyncio.TimeoutError()
        return await orig_wait_for(aw, timeout)

    monkeypatch.setattr(agent_manager.asyncio, "wait_for", fake_wait_for)
    chunks = [c async for c in mgr.subscribe_turn("c-sub")]
    monkeypatch.setattr(agent_manager.asyncio, "wait_for", orig_wait_for)
    assert any("keep-alive" in c for c in chunks)

    # Done turn replays without entering wait loop
    chunks_done = [c async for c in mgr.subscribe_turn("c-sub")]
    assert any("event: status" in c for c in chunks_done)

    # _interrupt_for_steering paths
    await mgr._interrupt_for_steering("missing")
    lt2 = agent_manager.LiveTurn(conversation_id="c-steer", prompt="p")
    lt2.interrupt_for_queue = True
    lt2.running_tools = 1
    mgr._live_turns["c-steer"] = lt2
    await mgr._interrupt_for_steering("c-steer")  # blocked by running_tools > 0

    lt2.running_tools = 0
    bad_resp = SimpleNamespace(cancel=lambda: (_ for _ in ()).throw(RuntimeError("cancel boom")))

    class FakeSess:
        def __init__(self):
            self.agent = SimpleNamespace(
                is_started=True,
                __aexit__=lambda *a: (_ for _ in ()).throw(RuntimeError("exit boom")),
            )
            self.active_response = bad_resp

    mgr._sessions["c-steer"] = FakeSess()  # type: ignore[assignment]
    await mgr._interrupt_for_steering("c-steer")
    assert lt2.interrupted_for_queue is True

    # close_session cleans up live task, approvals, active_response, agent.__aexit__
    loop = asyncio.get_running_loop()
    fut = loop.create_future()
    mgr._approvals["a1"] = agent_manager.PendingApproval(
        approval_id="a1", conversation_id="c-steer", name="bash", args={}, future=fut
    )
    lt2.task = asyncio.create_task(asyncio.sleep(10))
    await mgr.close_session("c-steer")
    assert fut.done() and fut.result() is False

    # cancel_turn with pending approval + task cancel fallback (no active_response)
    lt3 = agent_manager.LiveTurn(conversation_id="c-can", prompt="p")
    lt3.task = asyncio.create_task(asyncio.sleep(10))
    mgr._live_turns["c-can"] = lt3
    fut2 = loop.create_future()
    mgr._approvals["a2"] = agent_manager.PendingApproval(
        approval_id="a2", conversation_id="c-can", name="bash", args={}, future=fut2
    )
    assert await mgr.cancel_turn("c-can") is True
    assert fut2.done() and fut2.result() is False
    try:
        await lt3.task
    except asyncio.CancelledError:
        pass

    # close_idle_sessions closes idle session
    closed = []

    class IdleAgent:
        is_started = True

        async def __aexit__(self, *a):
            closed.append(True)

    mgr._sessions["c-idle"] = agent_manager.ActiveSession(
        conversation_id="c-idle",
        agent=IdleAgent(),
        workspace=str(tmp_path),
        backend="strata",
        proxy_mode="direct",
        model="m",
        persona_id="default",
        lightweight=True,
        allow_all_tools=True,
        allow_outside_reads=True,
        review_file_edits=True,
        mcp_servers=(),
        provider_sig="sig",
    )
    await mgr.close_idle_sessions()
    assert closed == [True]


@pytest.mark.asyncio
async def test_agent_manager_session_variants_hooks_and_wol_failures(monkeypatch, tmp_path: Path):
    mgr = agent_manager.AgentManager()
    monkeypatch.setattr(agent_manager, "SDK_SAVE_DIR", tmp_path / "sdk_edge2")
    monkeypatch.setattr(agent_manager.push, "fire_and_forget_push", lambda *a, **kw: None)
    monkeypatch.setattr(agent_manager.mcp_registry, "scan_directories", lambda: {"added": []})

    # 1. WOL auth_error & WOL timeout
    conv_wol = db.create_conversation(title="WOL Fail", workspace=str(tmp_path), backend="strata")
    monkeypatch.setattr(
        agent_manager,
        "load_config",
        lambda: {
            "provider": {"type": "strata", "base_url": "", "api_key": "", "model": "auto", "extra_headers": {}},
            "desktop": {
                "host": "127.0.0.1",
                "port": 9999,
                "wol_enabled": True,
                "mac": "aa:bb:cc:dd:ee:ff",
                "wol_timeout_seconds": 0.02,
                "wol_poll_interval_seconds": 0.005,
                "wol_resend_every_seconds": 0.005,
            },
            "strata": {"host": "127.0.0.1", "port": 9999, "fallback_model": "qwen"},
            "proxy": {"mode": "auto"},
            "agent": {"compaction_token_threshold": 50000},
        },
    )
    monkeypatch.setattr(agent_manager.strata, "send_wol", lambda cfg: asyncio.sleep(0))
    monkeypatch.setattr(
        agent_manager.strata,
        "get_full_status",
        lambda cfg: asyncio.sleep(0, result={"desktop_reachable": False, "auth_error": True, "loaded": False}),
    )
    t_auth, _ = mgr.start_or_queue(conv_wol["id"], "auth fail")
    await t_auth.task
    assert any(ev == "error" and "401/403" in d["message"] for ev, d in t_auth.events)

    monkeypatch.setattr(
        agent_manager.strata,
        "get_full_status",
        lambda cfg: asyncio.sleep(0, result={"desktop_reachable": False, "auth_error": False, "loaded": False}),
    )
    t_to, _ = mgr.start_or_queue(conv_wol["id"], "timeout")
    await t_to.task
    assert any(ev == "error" and "Timed out" in d["message"] for ev, d in t_to.events)

    # 2. Non-strata unreachable error
    conv_oll = db.create_conversation(title="Oll Fail", workspace=str(tmp_path), backend="ollama")
    monkeypatch.setattr(
        agent_manager,
        "load_config",
        lambda: {
            "provider": {"type": "ollama", "base_url": "https://remote.example/v1", "api_key": "k", "model": "llama3", "extra_headers": {}},
            "desktop": {"host": "127.0.0.1", "port": 9999, "wol_enabled": False, "mac": ""},
            "strata": {},
            "proxy": {"mode": "auto"},
            "agent": {"compaction_token_threshold": 50000},
        },
    )
    monkeypatch.setattr(
        agent_manager.providers,
        "get_unified_status",
        lambda cfg: asyncio.sleep(0, result={"desktop_reachable": False, "error": "conn refused"}),
    )
    t_oll, _ = mgr.start_or_queue(conv_oll["id"], "hi")
    await t_oll.task
    assert any(ev == "error" and "unreachable" in d["message"] for ev, d in t_oll.events)

    # 3. _get_or_create_session: direct-auth, non-strata https proxy, mcp_configs, session eviction, hook denials & steered cancel
    mcp_cfg = types.McpStdioServer(name="dummy-mcp", command="echo", args=[])
    monkeypatch.setattr(agent_manager, "_build_mcp_configs", lambda ids: [mcp_cfg])

    class HookTestAgent:
        def __init__(self, cfg) -> None:
            self.cfg = cfg
            self.hooks = getattr(cfg, "hooks", []) or []
            self.conversation_id = "sdk-hook-test"
            self.is_started = False

        async def __aenter__(self):
            self.is_started = True
            return self

        async def __aexit__(self, *a):
            raise RuntimeError("exit error ignored")

        async def chat(self, prompt: str):
            if "steer_cancel" in prompt:
                # Queue a follow-up so interrupt_for_queue + CancelledError steered path runs
                mgr.start_or_queue(conv_strata["id"], "after steer")
                mgr._live_turns[conv_strata["id"]].interrupted_for_queue = True
                raise asyncio.CancelledError()
            if "after steer" in prompt:
                return _Resp([_Text("After steer ok")])

            # Exercise hook branches directly
            for h in self.hooks:
                if h.__name__ == "policy_and_host_hook":
                    # Deny tool via approval
                    tc = types.ToolCall(id="tc-d", name="write_file", args={"path": str(tmp_path / "x.txt"), "content": "1"})

                    async def _deny():
                        await asyncio.sleep(0.01)
                        pends = mgr.list_pending_approvals(conv_strata["id"])
                        if pends:
                            mgr.resolve_approval(pends[0]["approval_id"], False)

                    dt = asyncio.create_task(_deny())
                    r_deny = await h(tc)
                    await dt
                    assert r_deny.allow is False

                    # Simulate interrupt_for_queue inside pre_tool_call_decide
                    sess = mgr._sessions[conv_strata["id"]]
                    sess.live_turn.interrupt_for_queue = True
                    r_int = await h(tc)
                    assert r_int.allow is False
                    sess.live_turn.interrupt_for_queue = False

                    # Timeout inside wait_for
                    orig_wf = asyncio.wait_for

                    async def _to(aw, timeout):
                        if hasattr(aw, "close"):
                            aw.close()
                        raise asyncio.TimeoutError()

                    monkeypatch.setattr(agent_manager.asyncio, "wait_for", _to)
                    r_to = await h(tc)
                    monkeypatch.setattr(agent_manager.asyncio, "wait_for", orig_wf)
                    assert r_to.allow is False and "timed out" in r_to.message

            return _Resp(
                [
                    types.ToolCall(id="t-namematch", name="bash", args={}),
                    # ToolResult with empty id matches running tool by name
                    types.ToolResult(id="", name="bash", result="done"),
                    types.ToolCall(id="t-leftover", name="bash", args={}),
                    _Text("Finished"),
                ]
            )

    monkeypatch.setattr(agent_manager, "Agent", HookTestAgent)

    conv_strata = db.create_conversation(title="DirectAuth", workspace=str(tmp_path), backend="strata")
    monkeypatch.setattr(
        agent_manager,
        "load_config",
        lambda: {
            "provider": {"type": "strata", "base_url": "", "api_key": "sk-direct", "model": "auto", "extra_headers": {}},
            "desktop": {"host": "127.0.0.1", "port": 9999, "wol_enabled": False, "mac": ""},
            "strata": {"host": "127.0.0.1", "port": 9999, "fallback_model": "qwen"},
            "proxy": {"mode": "direct"},
            "agent": {"compaction_token_threshold": 50000},
        },
    )
    monkeypatch.setattr(
        agent_manager.strata,
        "get_full_status",
        lambda cfg: asyncio.sleep(0, result={"desktop_reachable": True, "loaded": True, "model": "qwen", "context_native": 32768}),
    )
    monkeypatch.setattr(agent_manager.strata, "ensure_loaded", lambda cfg: asyncio.sleep(0, result={"loaded": True, "model": "qwen"}))
    monkeypatch.setattr(
        agent_manager.strata,
        "resolve_proxy_url",
        lambda cfg, preferred_mode="auto": asyncio.sleep(0, result=("http://127.0.0.1:9999/v1", "direct")),
    )

    t1, _ = mgr.start_or_queue(conv_strata["id"], "run hooks")
    await t1.task
    assert any(ev == "done" for ev, _ in t1.events), t1.events

    # Test hooks with live_turn=None (post_tool_call, on_compaction, pre_tool_call_decide no active channel)
    sess = mgr._sessions[conv_strata["id"]]
    sess.live_turn = None
    for h in sess.agent.hooks:
        if h.__name__ == "live_post_tool_hook":
            await h(types.ToolResult(id="x", name="bash", result="r"))
        elif h.__name__ == "live_compaction_hook":
            await h(None)
        elif h.__name__ == "policy_and_host_hook":
            res_no_chan = await h(types.ToolCall(id="x", name="write_file", args={"path": "a", "content": "b"}))
            assert res_no_chan.allow is False

    # Change model -> evicts existing session cleanly despite __aexit__ raising, and exercises steered cancel + queue drain
    db.update_conversation(conv_strata["id"], model="qwen-new")
    t2, _ = mgr.start_or_queue(conv_strata["id"], "steer_cancel")
    await t2.task
    assert any(ev == "done" and d.get("stop_reason") == "steered" for ev, d in t2.events)
    # Wait for queued follow-up turn spawned by drain
    drained = mgr._live_turns.get(conv_strata["id"])
    if drained and drained.task:
        await drained.task

    # Non-strata HTTPS provider uses internal_proxy_base_url
    conv_https = db.create_conversation(title="Https", workspace=str(tmp_path), backend="openai_compat")
    monkeypatch.setattr(
        agent_manager,
        "load_config",
        lambda: {
            "provider": {"type": "openai_compat", "base_url": "https://api.example.com/v1", "api_key": "", "model": "auto", "extra_headers": {}},
            "desktop": {"host": "127.0.0.1", "port": 9999, "wol_enabled": False, "mac": ""},
            "strata": {},
            "proxy": {"mode": "auto"},
            "agent": {"compaction_token_threshold": 50000},
        },
    )
    monkeypatch.setattr(
        agent_manager.providers,
        "get_unified_status",
        lambda cfg: asyncio.sleep(0, result={"desktop_reachable": True, "model": "gpt-test", "models": ["gpt-test"]}),
    )
    _, _, proxy_name, _ = await mgr._get_or_create_session(conv_https, agent_manager.load_config())
    assert proxy_name == "openai_compat-proxy"
    await mgr.close_all()

@pytest.mark.asyncio
async def test_turn_generation_stale_streams_and_context_usage(monkeypatch, tmp_path: Path):
    mgr = agent_manager.AgentManager()
    monkeypatch.setattr(agent_manager, "USAGE_LOG_PATH", tmp_path / "usage.jsonl")

    conv = db.create_conversation(title="Gen Test", workspace=str(tmp_path), backend="strata")
    cid = conv["id"]

    # Defaults: no turns yet -> gen 0, idle subscribe frame
    assert mgr.get_turn_gen(cid) == 0
    frames = [f async for f in mgr.subscribe_turn(cid, gen=None) if not f.startswith(":")]
    assert frames and "event: idle" in frames[0]

    # Mismatched generation -> stale frame, no replay
    mgr._turn_gen[cid] = 5
    frames = [f async for f in mgr.subscribe_turn(cid, gen=2)]
    assert len(frames) == 1 and "event: stale" in frames[0] and '"gen": 5' in frames[0]

    # cancel_turn bumps the generation
    before = mgr.get_turn_gen(cid)
    await mgr.cancel_turn(cid)
    assert mgr.get_turn_gen(cid) == before + 1

    # ---- context_usage: persisted message usage ----
    db.add_message(cid, role="assistant", content="hi", usage={"prompt_tokens": 111, "completion_tokens": 22, "cache_n": 5, "context_native": 65536})
    monkeypatch.setattr(agent_manager, "load_config", lambda: {"provider": {"type": "ollama"}, "desktop": {}, "strata": {}})
    u = await mgr.context_usage(cid)
    assert u["source"] == "message" and u["prompt_tokens"] == 111 and u["context_native"] == 65536

    # ---- context_usage: usage.jsonl fallback (no messages with usage) ----
    db.add_message(cid, role="assistant", content="no usage")
    real_get_messages = db.get_messages
    monkeypatch.setattr(db, "get_messages", lambda _cid: [])
    usage_log = tmp_path / "usage.jsonl"
    usage_log.write_text(json.dumps({"prompt_tokens": 7, "completion_tokens": 3, "cache_n": 1}) + "\n")
    u = await mgr.context_usage(cid)
    assert u["source"] == "usage_log" and u["prompt_tokens"] == 7 and u["completion_tokens"] == 3

    # ---- context_usage: SDK cumulative usage is the last resort (no engine, no log, no messages) ----
    class FakeSession:
        class agent:
            is_started = True

            class conversation:
                total_usage = SimpleNamespace(prompt_token_count=999, candidates_token_count=50, cached_content_token_count=10)

    mgr._sessions[cid] = FakeSession()
    monkeypatch.setattr(db, "get_messages", lambda _cid: [])
    usage_log.write_text("")
    u = await mgr.context_usage(cid)
    assert u["source"] == "sdk" and u["prompt_tokens"] == 999 and u["completion_tokens"] == 50 and u["cache_n"] == 10

    # ---- context_usage: strata engine ground truth wins over everything ----
    async def _fake_live(cfg):
        return {"context_native": 262144, "context_used": 45123, "cache_n": 44000, "prompt_n": 1123, "completion_tokens": 77}

    monkeypatch.setattr(agent_manager.strata, "get_live_context", _fake_live)
    monkeypatch.setattr(
        agent_manager.providers, "get_provider_upstream", lambda cfg: {"type": "strata"}
    )
    u = await mgr.context_usage(cid)
    assert u["source"] == "engine" and u["prompt_tokens"] == 45123
    assert u["context_native"] == 262144 and u["cache_n"] == 44000

    # ---- broken agent falls through without raising ----
    class BrokenAgent:
        is_started = True

        @property
        def conversation(self):
            raise RuntimeError("boom")

    mgr._sessions[cid] = SimpleNamespace(agent=BrokenAgent())
    monkeypatch.setattr(db, "get_messages", real_get_messages)
    usage_log.write_text("")
    db.add_message(cid, role="assistant", content="again", usage={"prompt_tokens": 42})

    async def _dead_live(cfg):
        raise RuntimeError("engine down")

    monkeypatch.setattr(agent_manager.strata, "get_live_context", _dead_live)
    u = await mgr.context_usage(cid)
    assert u["source"] == "message" and u["prompt_tokens"] == 42


def test_conv_flags_cached_and_mcp_scan_throttle(monkeypatch):
    """Per-tool-call conv flag reads must be cached (TTL), and the MCP
    directory scan must be throttled — not kicked off on every file edit."""
    agent_manager._CONV_FLAGS_CACHE.clear()
    agent_manager._MCP_SCAN_LAST_TS = 0.0

    calls = {"n": 0}
    real_get = db.get_conversation
    conv = db.create_conversation(title="flags", workspace=str(Path.cwd()))

    def counting_get(cid):
        calls["n"] += 1
        return real_get(cid)

    monkeypatch.setattr(db, "get_conversation", counting_get)
    f1 = agent_manager._conv_flags_cached(conv["id"])
    f2 = agent_manager._conv_flags_cached(conv["id"])
    f3 = agent_manager._conv_flags_cached(conv["id"])
    assert f1 and f2 == f1
    assert calls["n"] == 1, f"conv flags must be cached; got {calls['n']} SQLite reads"

    # TTL expiry forces a refresh
    agent_manager._CONV_FLAGS_CACHE[conv["id"]] = (0.0, f1)  # stale timestamp
    agent_manager._conv_flags_cached(conv["id"])
    assert calls["n"] == 2

    # MCP scan throttle: first call schedules, immediate second is a no-op
    scheduled: list = []
    monkeypatch.setattr(agent_manager.asyncio, "create_task", lambda coro: scheduled.append(coro) or None)
    monkeypatch.setattr(agent_manager.asyncio, "to_thread", lambda fn, *a: ("thread", fn))
    agent_manager._maybe_trigger_mcp_scan()
    assert len(scheduled) == 1
    agent_manager._maybe_trigger_mcp_scan()  # within cooldown
    assert len(scheduled) == 1, "MCP scan must be throttled within the cooldown window"
    # After the cooldown it fires again
    agent_manager._MCP_SCAN_LAST_TS = 0.0
    agent_manager._maybe_trigger_mcp_scan()
    assert len(scheduled) == 2
    # cleanup pending coroutines
    for c in scheduled:
        if hasattr(c, "close"):
            c.close()


def test_resume_budget_capped_for_cold_sessions():
    """Cold-session hydration must not re-feed the full 80k+ transcript —
    the budget is capped to 25% of the compaction limit (<= 24k tokens)."""
    import inspect
    from app.agent_manager import AgentManager
    src = inspect.getsource(AgentManager._get_or_create_session)
    assert "min(24000" in src or "* 0.25" in src, "resume budget must be capped, not 0.85"
    assert "0.85" not in src, "old 85% resume budget regressed back in"
