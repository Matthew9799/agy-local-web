from __future__ import annotations

import asyncio
import io
import json
import sys
import zipfile
from pathlib import Path
from types import SimpleNamespace

import pytest
from fastapi.testclient import TestClient

from app import auth, db, main


def _auth_client() -> tuple[TestClient, str]:
    token, sid = auth.create_session_token("testadmin", ip="127.0.0.1", user_agent="pytest")
    client = TestClient(main.app)
    client.cookies.set(auth.SESSION_COOKIE_NAME, token)
    return client, sid


def test_main_static_and_security_routes(monkeypatch):
    client, cur_sid = _auth_client()

    # Static / PWA
    assert client.get("/").status_code == 200
    assert client.get("/favicon.ico").status_code == 200
    assert client.get("/apple-touch-icon.png").status_code == 200
    assert client.get("/sw.js").status_code == 200
    assert client.get("/api/health").json()["ok"] is True

    # Auth me + sessions
    me = client.get("/api/auth/me")
    assert me.status_code == 200 and me.json()["username"] == "testadmin"

    _, other_sid = auth.create_session_token("testadmin", ip="10.0.0.2", user_agent="other")
    sess_list = client.get("/api/security/sessions").json()["sessions"]
    assert any(s["id"] == cur_sid and s["is_current"] for s in sess_list)
    assert client.post("/api/security/sessions/revoke-others").json()["revoked"] >= 1
    assert client.delete(f"/api/security/sessions/{other_sid}").status_code == 200
    assert client.delete("/api/security/sessions/missing-sid").status_code == 404

    # TOTP setup/enable/disable
    setup = client.post("/api/security/totp/setup").json()
    assert "secret" in setup and "qr_svg" in setup
    import time

    code = auth._totp_at(setup["secret"], int(time.time() // 30))
    assert client.post("/api/security/totp/enable", json={"secret": setup["secret"], "code": code}).json()["ok"] is True
    assert client.post("/api/security/totp/disable", json={"current_password": "wrong"}).status_code == 400
    assert client.post("/api/security/totp/disable", json={"current_password": "TestPassword123!"}).json()["ok"] is True

    # Password change
    assert client.post("/api/security/password", json={"current_password": "wrong", "new_password": "newpass123"}).status_code == 400
    assert client.post("/api/security/password", json={"current_password": "TestPassword123!", "new_password": "NewPassword123!"}).json()["ok"] is True
    assert client.post("/api/security/password", json={"current_password": "NewPassword123!", "new_password": "TestPassword123!"}).json()["ok"] is True

    # Passkey routes (mocked auth helpers)
    monkeypatch.setattr(auth, "begin_passkey_registration", lambda u, r: {"challenge": "reg"})
    monkeypatch.setattr(auth, "complete_passkey_registration", lambda u, n, c, r: {"id": "pk1", "name": n})
    monkeypatch.setattr(auth, "begin_passkey_login", lambda u, r: {"challenge": "auth", "challenge_id": "c1"})
    monkeypatch.setattr(auth, "complete_passkey_login", lambda u, cid, cred, r: "admin")

    assert client.post("/api/auth/passkey/register/options").json()["challenge"] == "reg"
    assert client.post("/api/auth/passkey/register/verify", json={"name": "Key", "credential": {}}).json()["ok"] is True
    assert client.post("/api/auth/passkey/login/options", json={"username": "admin"}).json()["challenge_id"] == "c1"
    assert client.post("/api/auth/passkey/login/verify", json={"username": "admin", "challenge_id": "c1", "credential": {}}).json()["ok"] is True
    assert isinstance(client.get("/api/security/passkeys").json()["passkeys"], list)
    assert client.delete("/api/security/passkeys/missing").status_code == 404

    assert client.post("/api/auth/logout").json()["ok"] is True


def test_main_status_settings_profiles_push_mcp(monkeypatch, tmp_path: Path):
    client, _ = _auth_client()

    monkeypatch.setattr(
        main.providers,
        "get_unified_status",
        lambda cfg: asyncio.sleep(0, result={"desktop_reachable": True, "loaded": True, "model": "qwen", "models": ["qwen"], "provider": "strata"}),
    )
    monkeypatch.setattr(main.strata, "send_wol", lambda cfg: asyncio.sleep(0, result={"ok": True}))
    monkeypatch.setattr(main.strata, "ensure_loaded", lambda cfg: asyncio.sleep(0, result={"loaded": True, "model": "qwen"}))
    monkeypatch.setattr(main.strata, "unload_model", lambda cfg: asyncio.sleep(0, result={"ok": True}))
    monkeypatch.setattr(main.manager, "close_all", lambda: asyncio.sleep(0))

    assert client.get("/api/status").json()["loaded"] is True
    assert client.post("/api/strata/wake").json()["ok"] is True
    assert client.post("/api/strata/load").json()["status"]["loaded"] is True
    assert client.post("/api/strata/unload").json()["ok"] is True

    # Connection settings GET / PUT / test
    assert "connection" in client.get("/api/settings/connection").json()
    put_res = client.put(
        "/api/settings/connection",
        json={"type": "ollama", "base_url": "http://127.0.0.1:11434/v1", "model": "llama3", "api_key": "sk-1"},
    )
    assert put_res.status_code == 200 and put_res.json()["ok"] is True
    assert client.put("/api/settings/connection", json={"type": "bad_type"}).status_code == 400

    monkeypatch.setattr(
        main.providers,
        "list_provider_models",
        lambda **kw: asyncio.sleep(0, result={"ok": True, "models": ["llama3"]}),
    )
    assert client.post(
        "/api/settings/connection/test",
        json={"type": "ollama", "base_url": "http://127.0.0.1:11434/v1", "model": "llama3"},
    ).json()["ok"] is True

    # Profiles CRUD
    profs = client.post(
        "/api/settings/profiles",
        json={
            "name": "Local Ollama",
            "connection": {"type": "ollama", "base_url": "http://127.0.0.1:11434/v1", "model": "llama3"},
        },
    ).json()["profiles"]
    pid = profs[0]["id"]
    assert any(p["id"] == pid for p in client.get("/api/settings/profiles").json()["profiles"])
    assert client.post(f"/api/settings/profiles/{pid}/activate").json()["ok"] is True
    assert client.delete(f"/api/settings/profiles/{pid}").json()["ok"] is True
    assert client.delete("/api/settings/profiles/nonexistent").status_code == 404

    # Config & Settings
    assert "workspaces" in client.get("/api/config").json()
    assert "idle_unload_minutes" in client.get("/api/settings").json()
    assert client.patch("/api/settings", json={"idle_unload_minutes": 15}).json()["idle_unload_minutes"] == 15

    # Push routes
    monkeypatch.setattr(main.push, "get_public_key", lambda origin_host="": "pub-key-b64")
    monkeypatch.setattr(main.push, "add_subscription", lambda s, user_agent="", origin_host="": [s])
    monkeypatch.setattr(main.push, "remove_subscription", lambda ep: [])
    monkeypatch.setattr(main.push, "send_push", lambda *a, **kw: asyncio.sleep(0, result={"sent": 1, "failed": 0}))

    assert client.get("/api/push/vapid-public-key").json()["public_key"] == "pub-key-b64"
    assert client.post("/api/push/subscribe", json={"endpoint": "https://push.example/1", "keys": {"p256dh": "a", "auth": "b"}}).json()["ok"] is True
    assert client.post("/api/push/test").json()["sent"] == 1
    assert client.post("/api/push/unsubscribe", json={"endpoint": "https://push.example/1"}).json()["ok"] is True

    # MCP routes
    monkeypatch.setattr(main.manager, "close_idle_sessions", lambda: asyncio.sleep(0))
    assert isinstance(client.get("/api/mcp/servers").json()["servers"], list)
    srv = client.post(
        "/api/mcp/servers",
        json={"name": "My Tool", "transport": "stdio", "command": "python3", "args": ["-m", "tool"], "enabled": True},
    ).json()["server"]
    sid = srv["id"]
    assert client.patch(f"/api/mcp/servers/{sid}", json={"enabled": False}).json()["server"]["enabled"] is False
    assert client.post("/api/mcp/import-json", json={"json_text": json.dumps({"mcpServers": {"X": {"url": "http://127.0.0.1:9000/mcp"}}}), "auto_enable": True}).json()["imported_count"] == 1
    assert client.put("/api/mcp/scan-dirs", json={"dirs": [str(tmp_path)]}).json()["scan_dirs"] == [str(tmp_path)]
    assert "found_count" in client.post("/api/mcp/scan").json()
    assert client.delete(f"/api/mcp/servers/{sid}").json()["ok"] is True


def test_main_personas_templates_artifacts_uploads_and_conversations(monkeypatch, tmp_path: Path):
    client, _ = _auth_client()

    # Personas / Templates / Artifacts
    p = client.post("/api/personas", json={"name": "Reviewer", "instructions": "Review carefully"}).json()["persona"]
    assert any(x["id"] == p["id"] for x in client.get("/api/personas").json()["personas"])
    assert client.delete(f"/api/personas/{p['id']}").json()["ok"] is True

    t = client.post("/api/templates", json={"name": "Bugfix", "prompt": "Fix {issue}"}).json()["template"]
    assert any(x["id"] == t["id"] for x in client.get("/api/templates").json()["templates"])
    assert client.delete(f"/api/templates/{t['id']}").json()["ok"] is True

    # Uploads
    main.UPLOAD_DIR.mkdir(parents=True, exist_ok=True)
    up = client.post("/api/uploads", files={"file": ("hello.txt", b"hello world", "text/plain")}).json()
    assert up["text"] == "hello world"
    fname = Path(up["path"]).name
    assert client.get(f"/api/uploads/{fname}").text == "hello world"
    assert client.get("/api/uploads/missing.txt").status_code == 404

    # Conversations CRUD + Artifacts + Export + Fork + Regenerate + Chat/Stream/Queue/Cancel/Approvals
    conv = client.post("/api/conversations", json={"title": "Demo Conv", "workspace": str(tmp_path)}).json()["conversation"]
    cid = conv["id"]
    art = client.post("/api/artifacts", json={"conversation_id": cid, "title": "Note", "content": "Details", "kind": "markdown"}).json()["artifact"]
    assert any(x["id"] == art["id"] for x in client.get(f"/api/artifacts?conversation_id={cid}").json()["artifacts"])
    assert client.delete(f"/api/artifacts/{art['id']}").json()["ok"] is True

    m1 = db.add_message(cid, role="user", content="Ping", status="done")
    m2 = db.add_message(cid, role="assistant", content="Pong", thoughts="Think", tools=[{"id": "t1", "name": "ls", "status": "done", "result": "ok"}], status="done")

    assert any(c["id"] == cid for c in client.get("/api/conversations").json()["conversations"])
    got = client.get(f"/api/conversations/{cid}").json()
    assert got["conversation"]["id"] == cid and len(got["messages"]) == 2
    assert client.get(f"/api/messages/{m2['id']}/tool/t1").json()["tool"]["name"] == "ls"
    assert client.patch(f"/api/conversations/{cid}", json={"title": "Renamed"}).json()["conversation"]["title"] == "Renamed"
    assert "Pong" in client.get(f"/api/conversations/{cid}/export").text

    forked = client.post(f"/api/conversations/{cid}/fork", json={"up_to_message_id": m2["id"]}).json()["conversation"]
    assert forked["id"] != cid

    # Chat & Stream & Queue & Cancel & Approvals
    async def fake_sub(c_id: str, gen: int | None = None):
        yield "event: idle\ndata: {\"running\": false}\n\n"

    monkeypatch.setattr(main.manager, "start_or_queue", lambda c_id, prompt, **kw: (None, False))
    monkeypatch.setattr(main.manager, "subscribe_turn", fake_sub)
    monkeypatch.setattr(main.manager, "cancel_turn", lambda c_id: asyncio.sleep(0, result=True))
    monkeypatch.setattr(main.manager, "resolve_approval", lambda aid, allow: aid == "aid-1")

    chat_res = client.post(f"/api/conversations/{cid}/chat", json={"prompt": "Hi"})
    assert chat_res.status_code == 200 and "event: idle" in chat_res.text
    assert client.get(f"/api/conversations/{cid}/stream").status_code == 200
    assert client.get(f"/api/conversations/{cid}/stream?gen=3").status_code == 200
    ctx_res = client.get(f"/api/conversations/{cid}/context")
    assert ctx_res.status_code == 200 and "prompt_tokens" in ctx_res.json()
    assert client.get("/api/conversations/missing/context").status_code == 404
    assert client.delete(f"/api/conversations/{cid}/queue").json()["ok"] is True
    assert client.post(f"/api/conversations/{cid}/cancel").json()["cancelled"] is True
    assert "pending" in client.get(f"/api/conversations/{cid}/approvals").json()
    assert client.post("/api/approvals/aid-1", json={"allow": True}).json()["approved"] is True
    assert client.post("/api/approvals/missing", json={"allow": False}).status_code == 404

    regen = client.post(f"/api/conversations/{cid}/regenerate").json()
    assert regen["prompt"] == "Ping"
    assert client.delete(f"/api/conversations/{cid}").json()["ok"] is True


def test_main_terminal_docker_files_ops_schedules_backup_git_logs(monkeypatch, tmp_path: Path):
    client, _ = _auth_client()

    # Terminal one-shot
    monkeypatch.setattr(main, "host_exec_available", lambda: False)
    tr = client.post("/api/terminal/run", json={"command": "echo hello-term", "cwd": str(tmp_path), "timeout": 5}).json()
    assert tr["exit_code"] == 0 and "hello-term" in tr["stdout"]

    # Files list / read / write
    test_file = tmp_path / "note.txt"
    assert client.put("/api/files/write", json={"path": str(test_file), "content": "line1\nline2"}).json()["ok"] is True
    assert client.get(f"/api/files/read?path={test_file}").json()["content"] == "line1\nline2"
    assert any(e["name"] == "note.txt" for e in client.get(f"/api/files?path={tmp_path}").json()["entries"])

    # Ops summary & scripts
    scripts_dir = tmp_path / "scripts"
    scripts_dir.mkdir()
    (scripts_dir / "server_audit.sh").write_text("#!/bin/bash\nexit 0\n")
    monkeypatch.setattr(main, "get_scripts_dir", lambda: scripts_dir)
    monkeypatch.setattr(main, "get_disk_paths", lambda: [str(tmp_path)])
    summary = client.get("/api/ops/summary").json()
    assert "load" in summary and "ram" in summary and summary["scripts"][0]["script"] == "server_audit.sh"

    # Mocked subprocesses for docker, fail2ban, run-script, git, logs/sources
    class FakeProc:
        def __init__(self, rc: int = 0, out: bytes = b"", err: bytes = b""):
            self.returncode = rc
            self._out = out
            self._err = err

        async def communicate(self):
            return self._out, self._err

    async def fake_exec(*args, **kwargs):
        cmd = list(args)
        if cmd[:2] == ["docker", "ps"] and "--format" in cmd and "{{json .}}" in cmd:
            line = json.dumps({"Names": "web", "Image": "nginx", "State": "running", "Status": "Up", "Ports": "80/tcp"})
            return FakeProc(0, line.encode() + b"\n")
        if cmd[:2] == ["docker", "ps"]:
            return FakeProc(0, b"web\n")
        if cmd[:2] == ["docker", "restart"]:
            return FakeProc(0, b"web\n")
        if cmd[:2] == ["fail2ban-client", "set"]:
            return FakeProc(0, b"1\n")
        if cmd[:2] == ["git", "rev-parse"]:
            return FakeProc(0, b"true\n")
        if cmd[:2] == ["git", "status"]:
            return FakeProc(0, b" M app/main.py\n")
        if cmd[:2] == ["git", "diff"]:
            return FakeProc(0, b"diff --git a/x b/x\n")
        return FakeProc(0, b"")

    monkeypatch.setattr(asyncio, "create_subprocess_exec", fake_exec)

    assert client.get("/api/docker/containers").json()["containers"][0]["name"] == "web"
    assert client.post("/api/docker/containers/web/restart").json()["ok"] is True
    assert client.post("/api/docker/containers/agy-local-web/restart").status_code == 400
    assert client.post("/api/ops/fail2ban/unban", json={"jail": "sshd", "ip": "1.2.3.4"}).json()["ok"] is True
    assert client.post("/api/ops/run-script", json={"script": "server_audit.sh"}).json()["ok"] is True
    assert client.post("/api/ops/run-script", json={"script": "evil.sh"}).status_code == 400

    # Self-update endpoint: launches detached script (host wrapper when host-exec on)
    launched: list[list[str]] = []

    async def fake_exec_launch(*args, **kwargs):
        launched.append(list(args))
        return FakeProc(0, b"")

    real_path_exists = main.Path.exists
    monkeypatch.setattr(main.Path, "exists", lambda self: True)  # candidate script paths pass
    monkeypatch.setattr(main, "host_exec_available", lambda: True)
    monkeypatch.setattr(main, "get_host_user", lambda: "matt")
    monkeypatch.setattr(main.asyncio, "create_subprocess_exec", fake_exec_launch)
    su = client.post("/api/ops/self-update")
    assert su.status_code == 200 and su.json()["ok"] is True
    assert launched and launched[0][:2] == ["nsenter", "--target"]
    assert "self_update.sh" in launched[0][-1]
    # Restore real existence checks + original fake for the git assertions that follow
    monkeypatch.setattr(main.Path, "exists", real_path_exists)
    monkeypatch.setattr(main.asyncio, "create_subprocess_exec", fake_exec)

    gd = client.get(f"/api/git/diff?path={tmp_path}").json()
    assert gd["is_git_repo"] is True and "app/main.py" in gd["status"]

    log_dir = tmp_path / "logs"
    log_dir.mkdir()
    (log_dir / "app.log").write_text("line\n")
    monkeypatch.setattr(main, "LOG_DIR", log_dir)
    srcs = client.get("/api/logs/sources").json()["sources"]
    assert any(s["id"] == "file:app.log" for s in srcs)
    assert any(s["id"] == "docker:web" for s in srcs)

    # Schedules routes
    sc = client.post(
        "/api/schedules",
        json={"name": "Cron Job", "cron_expr": "0 * * * *", "prompt": "Ping", "workspace": str(tmp_path)},
    ).json()["schedule"]
    sid = sc["id"]
    assert any(s["id"] == sid for s in client.get("/api/schedules").json()["schedules"])
    assert client.patch(f"/api/schedules/{sid}", json={"enabled": False, "cron_expr": "*/5 * * * *"}).json()["schedule"]["enabled"] is False
    monkeypatch.setattr(main, "_execute_schedule", lambda s: asyncio.sleep(0))
    assert client.post(f"/api/schedules/{sid}/run").json()["ok"] is True
    assert client.delete(f"/api/schedules/{sid}").json()["ok"] is True

    # Backup export zip
    bak = client.get("/api/backup/export")
    assert bak.status_code == 200
    with zipfile.ZipFile(io.BytesIO(bak.content)) as zf:
        assert "agy_local.db" in zf.namelist()
        assert "config.json" in zf.namelist()


@pytest.mark.asyncio
async def test_main_proxy_schedules_logs_and_error_branches(monkeypatch, tmp_path: Path):
    # 1. internal_llm_proxy (403 bad token + 200 mocked stream)
    client = TestClient(main.app, client=("127.0.0.1", 50000))
    assert client.get("/internal/llm/wrong-token/v1/models").status_code == 403

    monkeypatch.setattr(
        main,
        "load_config",
        lambda: {
            "provider": {
                "type": "openai",
                "base_url": "https://api.example.com/v1",
                "api_key": "sk-secret",
                "model": "gpt-4o",
                "extra_headers": {"X-Custom": "1"},
            },
            "desktop": {"host": "127.0.0.1", "port": 8080, "wol_enabled": False, "mac": ""},
            "strata": {},
            "proxy": {"mode": "direct"},
            "agent": {"compaction_token_threshold": 96000},
        },
    )

    class FakeResp:
        status_code = 200
        headers = {"content-type": "application/json", "x-request-id": "req-1"}

        async def aiter_bytes(self):
            yield b'{"data": []}'

        async def aclose(self):
            return None

    class FakeHttpxClient:
        def __init__(self, **kw):
            pass

        def build_request(self, method, url, headers=None, content=None):
            return SimpleNamespace(method=method, url=url, headers=headers, content=content)

        async def send(self, req, stream=True):
            assert req.headers.get("Authorization") == "Bearer sk-secret"
            assert req.headers.get("X-Custom") == "1"
            return FakeResp()

        async def aclose(self):
            return None

    monkeypatch.setattr(main.httpx, "AsyncClient", FakeHttpxClient)
    tok = main.providers.INTERNAL_PROXY_TOKEN
    proxy_res = client.post(f"/internal/llm/{tok}/v1/chat/completions?foo=bar", json={"model": "gpt-4o"})
    assert proxy_res.status_code == 200 and proxy_res.json() == {"data": []}

    # 2. _execute_schedule
    sched = db.create_schedule(name="Auto", cron_expr="0 * * * *", prompt="Run check", workspace=str(tmp_path))

    async def _noop():
        return None

    def fake_start_or_queue(cid: str, prompt: str):
        db.add_message(cid, role="assistant", content="All healthy", status="done")
        return SimpleNamespace(task=asyncio.create_task(_noop())), False

    monkeypatch.setattr(main.manager, "start_or_queue", fake_start_or_queue)
    updated_sched = await main._execute_schedule(sched)
    assert updated_sched["last_status"] == "done" and "All healthy" in updated_sched["last_output"]

    # 3. /api/logs/stream + error branches
    authed, _ = _auth_client()
    log_dir = tmp_path / "logs_stream"
    log_dir.mkdir()
    (log_dir / "app.log").write_text("line1\n")
    monkeypatch.setattr(main, "LOG_DIR", log_dir)

    assert authed.get("/api/logs/stream?source=bad").status_code == 400
    assert authed.get("/api/logs/stream?source=file:../etc/passwd").status_code == 400
    assert authed.get("/api/logs/stream?source=file:missing.log").status_code == 404

    class FakeStdout:
        def __init__(self, lines):
            self._lines = list(lines)

        async def readline(self):
            return self._lines.pop(0) if self._lines else b""

    class FakeLogProc:
        def __init__(self, lines):
            self.stdout = FakeStdout(lines)
            self.returncode = 0

        def kill(self):
            pass

        async def communicate(self):
            return b"", b""

    async def fake_log_exec(*args, **kwargs):
        return FakeLogProc([b"hello log line\n"])

    monkeypatch.setattr(asyncio, "create_subprocess_exec", fake_log_exec)
    sres = authed.get("/api/logs/stream?source=file:app.log&tail=20")
    assert sres.status_code == 200 and "hello log line" in sres.text

    dres = authed.get("/api/logs/stream?source=docker:web&tail=20")
    assert dres.status_code == 200 and "hello log line" in dres.text

    # 4. 404 / 400 error branches across files, conversations, artifacts, schedules, docker, mcp
    assert authed.get(f"/api/files?path={tmp_path / 'nope'}").status_code == 400
    assert authed.get(f"/api/files/read?path={tmp_path / 'nope.txt'}").status_code == 404
    assert authed.get("/api/conversations/missing-cid").status_code == 404
    assert authed.patch("/api/conversations/missing-cid", json={"title": "X"}).status_code == 404
    assert authed.delete("/api/conversations/missing-cid").status_code == 404
    assert authed.get("/api/conversations/missing-cid/export").status_code == 404
    assert authed.post("/api/conversations/missing-cid/fork", json={}).status_code == 404
    assert authed.post("/api/conversations/missing-cid/regenerate").status_code == 404
    assert authed.post("/api/conversations/missing-cid/chat", json={"prompt": "hi"}).status_code == 404
    assert authed.get("/api/conversations/missing-cid/stream").status_code == 404
    assert authed.delete("/api/personas/missing").status_code == 404
    assert authed.delete("/api/templates/missing").status_code == 404
    assert authed.delete("/api/artifacts/missing").status_code == 404
    assert authed.delete("/api/mcp/servers/missing").status_code == 404
    assert authed.patch("/api/mcp/servers/missing", json={"enabled": True}).status_code == 404
    assert authed.post("/api/mcp/import-json", json={"json_text": "{bad"}).status_code == 400
    assert authed.patch("/api/schedules/missing", json={"enabled": False}).status_code == 404
    assert authed.delete("/api/schedules/missing").status_code == 404
    assert authed.post("/api/schedules/missing/run").status_code == 404
    assert authed.post("/api/docker/containers/bad$name/restart").status_code == 400
    assert authed.post("/api/ops/fail2ban/unban", json={"jail": "bad!", "ip": "1.2.3.4"}).status_code == 400
    assert authed.post("/api/schedules", json={"name": "Bad", "cron_expr": "not-a-cron", "prompt": "x"}).status_code == 400

    # 5. Strata & Gemini connection PUT/test + login error/TOTP + queued chat
    monkeypatch.setattr(main.manager, "close_all", lambda: asyncio.sleep(0))
    monkeypatch.setattr(
        main.providers,
        "get_unified_status",
        lambda cfg: asyncio.sleep(0, result={"desktop_reachable": True, "loaded": False}),
    )
    res_strata = authed.put(
        "/api/settings/connection",
        json={
            "type": "strata",
            "strata_host": "10.0.0.10",
            "strata_port": 8080,
            "strata_mac": "aa:bb:cc:dd:ee:ff",
            "wol_enabled": True,
            "proxy_mode": "direct",
            "model": "qwen",
        },
    )
    assert res_strata.status_code == 200 and res_strata.json()["ok"] is True

    res_gem = authed.put(
        "/api/settings/connection",
        json={"type": "gemini", "api_key": "gem-test-key", "model": "gemini-2.5-flash"},
    )
    assert res_gem.status_code == 200 and res_gem.json()["ok"] is True

    test_gem = authed.post(
        "/api/settings/connection/test",
        json={"type": "gemini", "api_key": "gem-test-key", "model": "gemini-2.5-flash"},
    )
    assert test_gem.status_code == 200 and test_gem.json()["ok"] is True

    # Login wrong password + TOTP required branch
    anon = TestClient(main.app)
    assert anon.post("/api/auth/login", json={"username": "testadmin", "password": "wrong"}).status_code == 401
    db.set_setting("totp_enabled", True)
    db.set_setting("totp_secret", "JBSWY3DPEHPK3PXP")
    totp_resp = anon.post("/api/auth/login", json={"username": "testadmin", "password": "TestPassword123!"})
    assert totp_resp.status_code == 401

    # Queued chat response branch
    c_q = authed.post("/api/conversations", json={"title": "Q", "workspace": str(tmp_path)}).json()["conversation"]
    monkeypatch.setattr(main.manager, "start_or_queue", lambda cid, p, **kw: (None, True))
    monkeypatch.setattr(main.manager, "get_queue", lambda cid: ["next"])
    q_res = authed.post(f"/api/conversations/{c_q['id']}/chat", json={"prompt": "steer"})
    assert q_res.status_code == 200 and q_res.json()["queued"] is True

