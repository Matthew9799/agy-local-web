"""Edge-case tests pushing app/main.py toward 100% line coverage."""

from __future__ import annotations

import asyncio
import json
from pathlib import Path
from types import SimpleNamespace

import pytest
from fastapi.testclient import TestClient
from starlette.websockets import WebSocketDisconnect

from app import auth, db, main


def _authed(client_addr=("testclient", 50000)) -> tuple[TestClient, str]:
    token, sid = auth.create_session_token("testadmin", ip="127.0.0.1", user_agent="pytest")
    c = TestClient(main.app, client=client_addr)
    c.cookies.set(auth.SESSION_COOKIE_NAME, token)
    return c, sid


@pytest.mark.asyncio
async def test_main_background_loops_and_schedule_error(monkeypatch, tmp_path: Path):
    # 1. _execute_schedule with cron error + turn.task raising
    sched = db.create_schedule(name="Err", cron_expr="bad-cron", prompt="p", workspace=str(tmp_path))

    async def _boom():
        raise RuntimeError("turn exploded")

    monkeypatch.setattr(
        main.manager,
        "start_or_queue",
        lambda cid, prompt: (SimpleNamespace(task=asyncio.create_task(_boom())), False),
    )
    out = await main._execute_schedule(sched)
    assert out["last_status"] == "error" and "turn exploded" in out["last_output"]

    # 2. _schedule_loop: 1st sleep passes, runs due schedule, 2nd sleep cancels
    s_due = db.create_schedule(name="Due", cron_expr="* * * * *", prompt="run", workspace=str(tmp_path), enabled=True, next_run_at=None)
    s_off = db.create_schedule(name="Off", cron_expr="* * * * *", prompt="run", workspace=str(tmp_path), enabled=False)
    monkeypatch.setattr(main, "_execute_schedule", lambda s: asyncio.sleep(0))
    sleeps = {"n": 0}

    async def fake_sleep(sec):
        sleeps["n"] += 1
        if sleeps["n"] >= 2:
            raise asyncio.CancelledError()

    monkeypatch.setattr(main.asyncio, "sleep", fake_sleep)
    with pytest.raises(asyncio.CancelledError):
        await main._schedule_loop()
    assert db.get_schedule(s_due["id"])["next_run_at"] is not None

    # 3. _idle_unload_loop: unloads when idle > threshold on strata provider
    db.set_setting("idle_unload_minutes", 1)
    monkeypatch.setattr(main.manager, "active_turns", 0)
    monkeypatch.setattr(main.manager, "last_activity_ts", 0.0)
    monkeypatch.setattr(main, "load_config", lambda: {"provider": {"type": "strata"}})
    unloaded = []
    async def _fake_status(cfg):
        return {"desktop_reachable": True, "loaded": True}

    monkeypatch.setattr(main.strata, "get_full_status", _fake_status)

    async def fake_unload(cfg):
        unloaded.append(True)

    monkeypatch.setattr(main.strata, "unload_model", fake_unload)
    sleeps["n"] = 0
    with pytest.raises(asyncio.CancelledError):
        await main._idle_unload_loop()
    assert unloaded == [True]


def test_main_terminal_ws_and_one_shot_edges(monkeypatch, tmp_path: Path):
    # Unauthenticated WS closes with 4401
    anon = TestClient(main.app)
    with pytest.raises(WebSocketDisconnect):
        with anon.websocket_connect("/api/terminal/ws"):
            pass

    # Authenticated real PTY WS: send resize + exit command
    client, _ = _authed()
    monkeypatch.setattr(main, "host_exec_available", lambda: False)
    with client.websocket_connect(f"/api/terminal/ws?cwd={tmp_path}") as ws:
        ws.send_text(json.dumps({"type": "resize", "cols": 100, "rows": 30}))
        ws.send_text("echo PTY_OK; exit\n")
        collected = ""
        for _ in range(10):
            try:
                collected += ws.receive_text()
                if "PTY_OK" in collected:
                    break
            except Exception:
                break
        assert "PTY_OK" in collected

    # One-shot /api/terminal/run with host_exec_available=True + timeout=124
    class FakeProc:
        def __init__(self, rc=0):
            self.returncode = rc
            self.killed = False

        async def communicate(self):
            return b"out\n", b""

        def kill(self):
            self.killed = True

    monkeypatch.setattr(main, "host_exec_available", lambda: True)
    monkeypatch.setattr(main, "get_host_user", lambda: "matt")
    monkeypatch.setattr(asyncio, "create_subprocess_exec", lambda *a, **kw: asyncio.sleep(0, result=FakeProc(0)))
    r = client.post("/api/terminal/run", json={"command": "id", "cwd": str(tmp_path), "timeout": 5})
    assert r.json()["exit_code"] == 0

    # Timeout path
    async def timeout_wait_for(aw, timeout):
        if hasattr(aw, "close"):
            aw.close()
        raise asyncio.TimeoutError()

    monkeypatch.setattr(main.asyncio, "wait_for", timeout_wait_for)
    r_to = client.post("/api/terminal/run", json={"command": "sleep 9", "cwd": str(tmp_path), "timeout": 1})
    assert r_to.json()["exit_code"] == 124


def test_main_auth_proxy_connection_and_route_error_branches(monkeypatch, tmp_path: Path):
    client, _ = _authed(("127.0.0.1", 50000))

    # Auth / security error branches
    monkeypatch.setattr(auth, "begin_passkey_login", lambda u, r: (_ for _ in ()).throw(ValueError("no pk")))
    assert client.post("/api/auth/passkey/login/options", json={"username": "testadmin"}).status_code == 400
    monkeypatch.setattr(auth, "complete_passkey_login", lambda u, cid, cred, r: (_ for _ in ()).throw(ValueError("bad pk")))
    assert client.post("/api/auth/passkey/login/verify", json={"username": "testadmin", "challenge_id": "x", "credential": {}}).status_code == 401
    monkeypatch.setattr(auth, "complete_passkey_registration", lambda u, n, cred, r: (_ for _ in ()).throw(ValueError("bad reg")))
    assert client.post("/api/auth/passkey/register/verify", json={"name": "k", "credential": {}}).status_code == 400
    monkeypatch.setattr(auth, "set_new_password", lambda p: (_ for _ in ()).throw(ValueError("weak password")))
    assert client.post("/api/security/password", json={"current_password": "TestPassword123!", "new_password": "ValidLen123!"}).status_code == 400
    assert client.post("/api/security/totp/enable", json={"secret": "JBSWY3DPEHPK3PXP", "code": "000000"}).status_code == 400

    # internal_llm_proxy: no upstream configured + httpx send error
    monkeypatch.setattr(main, "load_config", lambda: {"provider": {"type": "openai", "base_url": ""}, "desktop": {}, "strata": {}, "proxy": {}})
    tok = main.providers.INTERNAL_PROXY_TOKEN
    monkeypatch.setattr(main.providers, "get_provider_upstream", lambda cfg: {"base_url": "", "api_key": "", "extra_headers": {}})
    assert client.get(f"/internal/llm/{tok}/v1/models").status_code == 502

    monkeypatch.setattr(main.providers, "get_provider_upstream", lambda cfg: {"base_url": "http://127.0.0.1:9999/v1", "api_key": "", "extra_headers": {}})

    class FailHttpx:
        def __init__(self, **kw):
            pass

        def build_request(self, *a, **kw):
            return SimpleNamespace()

        async def send(self, req, stream=True):
            raise RuntimeError("connect fail")

        async def aclose(self):
            return None

    monkeypatch.setattr(main.httpx, "AsyncClient", FailHttpx)
    assert client.get(f"/internal/llm/{tok}/v1/models").status_code == 502

    # /api/status cache hit + /api/strata/load error
    main.cache.cache_set("status", {"cached": True}, ttl_seconds=10)
    assert client.get("/api/status").json()["cached"] is True
    monkeypatch.setattr(main.strata, "ensure_loaded", lambda cfg: (_ for _ in ()).throw(RuntimeError("load fail")))
    assert client.post("/api/strata/load").status_code == 502

    # /api/settings/connection/test for strata + IN_DOCKER loopback rewrite
    monkeypatch.setattr(
        main,
        "load_config",
        lambda: {
            "provider": {"type": "strata", "api_key": "k", "model": "auto"},
            "desktop": {"host": "127.0.0.1", "port": 8080, "mac": ""},
            "strata": {"api_key": "k"},
            "proxy": {"mode": "direct", "lms2_proxy_url": "", "lms_proxy_url": ""},
            "agent": {"compaction_token_threshold": 96000},
        },
    )
    monkeypatch.setattr(
        main.strata,
        "get_full_status",
        lambda cfg: asyncio.sleep(0, result={"desktop_reachable": True, "auth_error": False, "model": "qwen", "context_native": 32768}),
    )
    res_st = client.post(
        "/api/settings/connection/test",
        json={"type": "strata", "strata_host": "10.0.0.5", "strata_port": 9100, "api_key": "k", "lms2_proxy_url": "http://p2:1", "lms_proxy_url": "http://p1:1"},
    )
    assert res_st.json()["ok"] is True

    monkeypatch.setenv("IN_DOCKER", "1")
    monkeypatch.setattr(main.providers, "list_provider_models", lambda **kw: asyncio.sleep(0, result={"ok": True, "base_url_seen": kw["base_url"]}))
    res_dock = client.post("/api/settings/connection/test", json={"type": "ollama", "base_url": "http://localhost:11434/v1"})
    assert "host.docker.internal" in res_dock.json()["base_url_seen"]

    # Profiles activation missing + empty profile + push error + mcp import empty
    assert client.post("/api/settings/profiles/missing/activate").status_code == 404
    monkeypatch.setattr(main.push, "add_subscription", lambda *a, **kw: (_ for _ in ()).throw(ValueError("bad sub")))
    assert client.post("/api/push/subscribe", json={"endpoint": "https://x", "keys": {"p256dh": "a", "auth": "b"}}).status_code == 400
    assert client.post("/api/mcp/import-json", json={"json_text": "{}"}).status_code == 400

    # Uploads traversal, invalid conversation workspace, tool missing, regenerate empty
    assert client.get("/api/uploads/bad..name").status_code == 400
    assert client.post("/api/conversations", json={"title": "Bad", "workspace": str(tmp_path / "missing")}).status_code == 400
    c = client.post("/api/conversations", json={"title": "OK", "workspace": str(tmp_path)}).json()["conversation"]
    assert client.patch(f"/api/conversations/{c['id']}", json={"workspace": str(tmp_path / "missing")}).status_code == 400
    assert client.get("/api/messages/missing/tool/t1").status_code == 404
    monkeypatch.setattr(main.manager, "close_session", lambda cid: asyncio.sleep(0))
    assert client.post(f"/api/conversations/{c['id']}/regenerate").status_code == 400

    # Docker non-zero exit + bad JSON, files read/write errors, ops fail2ban jails, run-script 404s, git non-repo
    class BadProc:
        def __init__(self, rc=1, out=b"", err=b"err"):
            self.returncode = rc
            self._out = out
            self._err = err

        async def communicate(self):
            return self._out, self._err

    monkeypatch.setattr(asyncio, "create_subprocess_exec", lambda *a, **kw: asyncio.sleep(0, result=BadProc(1, b"", b"docker err")))
    assert client.get("/api/docker/containers").status_code == 500
    assert client.post("/api/docker/containers/web/restart").status_code == 500
    assert client.post("/api/ops/fail2ban/unban", json={"jail": "sshd", "ip": "1.2.3.4"}).status_code == 500

    # Docker with bad JSON line
    monkeypatch.setattr(asyncio, "create_subprocess_exec", lambda *a, **kw: asyncio.sleep(0, result=BadProc(0, b"{notjson\n\n", b"")))
    assert client.get("/api/docker/containers").json()["containers"] == []

    # Files truncated / binary / missing parent / write failure
    big = tmp_path / "big.txt"
    big.write_bytes(b"a" * 250_000)
    assert client.get(f"/api/files/read?path={big}").json()["truncated"] is True
    binf = tmp_path / "bin.dat"
    binf.write_bytes(b"\x00\x01\x02")
    assert client.get(f"/api/files/read?path={binf}").json()["binary"] is True
    assert client.put("/api/files/write", json={"path": str(tmp_path / "missing_dir" / "f.txt"), "content": "x"}).status_code == 400
    assert client.put("/api/files/write", json={"path": str(tmp_path), "content": "x"}).status_code == 500

    # Run-script missing dir & missing script
    monkeypatch.setattr(main, "get_scripts_dir", lambda: None)
    assert client.post("/api/ops/run-script", json={"script": "server_audit.sh"}).status_code == 404
    sdir = tmp_path / "sdir"
    sdir.mkdir()
    monkeypatch.setattr(main, "get_scripts_dir", lambda: sdir)
    assert client.post("/api/ops/run-script", json={"script": "server_audit.sh"}).status_code == 404

    # Git diff when not a git repo
    monkeypatch.setattr(asyncio, "create_subprocess_exec", lambda *a, **kw: asyncio.sleep(0, result=BadProc(128, b"", b"")))
    assert client.get(f"/api/git/diff?path={tmp_path}").json()["is_git_repo"] is False

    # Schedules invalid cron on PATCH
    sc = client.post("/api/schedules", json={"name": "S", "cron_expr": "* * * * *", "prompt": "p", "workspace": str(tmp_path)}).json()["schedule"]
    assert client.patch(f"/api/schedules/{sc['id']}", json={"cron_expr": "bad"}).status_code == 400
