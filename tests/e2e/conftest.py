"""E2E fixtures: live Rust agy-local-web binary on a real port, isolated
Postgres schema, a scripted fake OpenAI-compatible LLM (no real ML traffic), and a
logged-in Playwright browser.

The whole session shares one server + Postgres schema. Each test gets a fresh browser
*context* (clean cookies/localStorage) but the DB persists so cross-test
state (conversations, templates, personas) is observable.

NOTE: all environment isolation happens INSIDE the session-scoped `e2e_env`
fixture (and is restored on teardown) — never at module import time. The
`tests.e2e.db_helpers` module is imported only as a test-side Postgres helper to
seed the shared database the Rust server reads (the Python FastAPI backend and
its `app/{db,auth,...}` modules were removed in the v5.0.0 Rust rewrite).
"""

from __future__ import annotations

import os
import shutil
import socket
import sys
import tempfile
import threading
import time
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from tests.e2e.mock_model import MockAgent  # noqa: E402


def _free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


_RESPONSE_LOG: list[str] = []
_CONSOLE_LOG: list[str] = []


_E2E_ENV_KEYS = (
    "AGY_DATA_DIR", "AGY_WEB_DB_PATH", "AGY_WEB_UPLOAD_DIR", "AGY_WEB_SDK_DIR",
    "AGY_USAGE_LOG", "AGY_LOCAL_CONFIG", "AGY_DEFAULT_WORKSPACE", "AGY_WORKSPACES",
    "AGY_LOG_DIR", "AGY_DISK_PATHS", "AGY_HOST_EXEC", "AGY_WEB_USERNAME",
    "AGY_WEB_PASSWORD", "AGY_SESSION_SECRET", "AGY_WEB_SECRET", "LLM_PROVIDER",
    "LLM_API_KEY", "LLM_BASE_URL", "LLM_MODEL", "STRATA_API_KEY",
    "AGY_WEB_PASSWORD_HASH", "GEMINI_API_KEY", "IN_DOCKER",
    "STRATA_HOST", "STRATA_PORT", "STRATA_MAC", "UPSTREAM_API_KEY",
    "AGY_PG_URL", "AGY_PG_SCHEMA", "AGY_STATIC_DIR", "AGY_SHARED_SKILLS_DIR",
)


def _start_fake_llm(port: int):
    """Scriptable OpenAI-compatible stub: /v1/models + streaming /v1/chat/completions."""
    import json as _json
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *a):  # noqa: D102
            pass

        def _send(self, code, body: bytes, ctype="application/json"):
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            if self.path.rstrip("/").endswith("/models"):
                body = _json.dumps({"data": [{"id": "mock-llm", "context_length": 131072}]}).encode()
                self._send(200, body)
            elif self.path.rstrip("/").endswith(("/health", "/props")):
                self._send(200, _json.dumps({"status": "ok"}).encode())
            else:
                self._send(404, b"{}")

        def do_POST(self):
            length = int(self.headers.get("Content-Length", 0))
            raw = self.rfile.read(length)
            if not self.path.rstrip("/").endswith("/chat/completions"):
                self._send(404, b"{}")
                return
            try:
                req = _json.loads(raw.decode("utf-8"))
            except Exception:
                req = {}
            msgs = req.get("messages") or []
            if req.get("stream") is False:
                body = _json.dumps({
                    "choices": [{"message": {"content": "TITLE: Mock Conversation\nSUMMARY: Mock summary for sidebar."}}]
                }).encode()
                self._send(200, body)
                return

            last_role = msgs[-1].get("role") if msgs else ""
            if last_role == "tool":
                chunks = [type("T", (), {"text": "done after tool"})()]
                delay = 0.0
            else:
                prompt = str((msgs[-1].get("content") if msgs else "") or "")
                chunks, delay = MockAgent.consume_for_prompt(prompt)

            if isinstance(chunks, dict) and "__raise__" in chunks:
                err_body = _json.dumps({"error": {"message": chunks["__raise__"]}}).encode()
                self._send(500, err_body)
                return

            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "close")
            self.end_headers()

            try:
                for ch in chunks:
                    cname = type(ch).__name__
                    if cname == "Thought":
                        payload = {"choices": [{"index": 0, "delta": {"reasoning_content": ch.text}}]}
                    elif cname == "ToolCall":
                        payload = {
                            "choices": [{
                                "index": 0,
                                "delta": {
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": ch.id,
                                        "type": "function",
                                        "function": {"name": ch.name, "arguments": _json.dumps(ch.args)},
                                    }]
                                },
                            }]
                        }
                    elif cname in ("Text", "T"):
                        payload = {"choices": [{"index": 0, "delta": {"content": ch.text}}]}
                    else:
                        continue
                    self.wfile.write(f"data: {_json.dumps(payload)}\n\n".encode())
                    self.wfile.flush()
                    if delay:
                        time.sleep(delay)
                    if cname == "ToolCall":
                        break
                usage_ev = {"choices": [], "usage": {"prompt_tokens": 12, "completion_tokens": 8}}
                self.wfile.write(f"data: {_json.dumps(usage_ev)}\n\n".encode())
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            except Exception:
                pass

    srv = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


@pytest.fixture(scope="session")
def e2e_env(tmp_path_factory):
    """Boot the compiled Rust agy-local-web binary against the fake OpenAI LLM server."""
    import subprocess

    orig_env = {k: os.environ.get(k) for k in _E2E_ENV_KEYS}
    tmp_root = tmp_path_factory.mktemp("agy_e2e_root")
    e2e_tmp = Path(tempfile.mkdtemp(prefix="agy_e2e_"))
    db_path = tmp_root / "agy_local.db"
    (e2e_tmp / "workspace").mkdir(parents=True, exist_ok=True)
    port = _free_port()
    fake_llm_port = _free_port()
    fake_llm = _start_fake_llm(fake_llm_port)

    import uuid as _uuid

    pg_url = (
        os.environ.get("AGY_PG_TEST_URL")
        or os.environ.get("AGY_PG_URL")
        or "postgres://agy:agytest@127.0.0.1:54329/agy"
    )
    pg_schema = f"e2e_{_uuid.uuid4().hex[:12]}"

    env_updates = {
        "HOST": "127.0.0.1",
        "PORT": str(port),
        "AGY_DATA_DIR": str(e2e_tmp),
        "AGY_PG_URL": pg_url,
        "AGY_PG_SCHEMA": pg_schema,
        "AGY_WEB_UPLOAD_DIR": str(e2e_tmp / "uploads"),
        "AGY_WEB_SDK_DIR": str(e2e_tmp / "sdk_sessions"),
        "AGY_USAGE_LOG": str(e2e_tmp / "usage.jsonl"),
        "AGY_LOCAL_CONFIG": str(e2e_tmp / "agy_config.json"),
        "AGY_DEFAULT_WORKSPACE": str(e2e_tmp / "workspace"),
        "AGY_WORKSPACES": str(e2e_tmp / "workspace"),
        "AGY_LOG_DIR": str(e2e_tmp / "logs"),
        "AGY_DISK_PATHS": str(e2e_tmp),
        "AGY_SHARED_SKILLS_DIR": str(e2e_tmp / "shared_skills"),
        "AGY_STATIC_DIR": str(Path(__file__).resolve().parents[2] / "app" / "static"),
        "AGY_HOST_EXEC": "0",
        "AGY_WEB_USERNAME": "e2eadmin",
        "AGY_WEB_PASSWORD": "E2E-Password-123!",
        "AGY_SESSION_SECRET": "e2e-session-secret-not-for-production",
        "AGY_WEB_SECRET": "e2e-web-secret",
        "LLM_PROVIDER": "llama_cpp",
        "LLM_BASE_URL": f"http://127.0.0.1:{fake_llm_port}/v1",
        "LLM_MODEL": "mock-llm",
    }
    for k, v in env_updates.items():
        os.environ[k] = v
    for k in ("LLM_API_KEY", "STRATA_API_KEY", "AGY_WEB_PASSWORD_HASH",
              "GEMINI_API_KEY", "IN_DOCKER", "STRATA_HOST", "STRATA_PORT",
              "STRATA_MAC", "UPSTREAM_API_KEY"):
        os.environ.pop(k, None)

    from tests.e2e import db_helpers as db_mod

    db_mod.PG_URL = pg_url
    db_mod.PG_SCHEMA = pg_schema
    db_mod.DB_PATH = e2e_tmp
    db_mod.init_settings_table()
    db_mod.set_setting("password_hash", db_mod.hash_password("E2E-Password-123!"))
    db_mod.set_setting(
        "llm_connection",
        {
            "type": "llama_cpp",
            "base_url": f"http://127.0.0.1:{fake_llm_port}/v1",
            "model": "mock-llm",
            "extra_headers": {},
            "compaction_token_threshold": 96000,
        },
    )
    MockAgent.reset()

    repo_root = Path(__file__).resolve().parents[2]
    # Prefer explicit AGY_E2E_BIN; otherwise pick the newest built binary across
    # target/ci, target/release, and target-agent/release to avoid stale-binary traps.
    override_bin = os.environ.get("AGY_E2E_BIN", "").strip()
    if override_bin:
        rust_bin = Path(override_bin)
    else:
        candidates = [
            repo_root / "target" / "ci" / "agy-local-web",
            repo_root / "target" / "release" / "agy-local-web",
            repo_root / "target-agent" / "release" / "agy-local-web",
        ]
        existing = [p for p in candidates if p.is_file()]
        rust_bin = max(existing, key=lambda p: p.stat().st_mtime) if existing else candidates[1]
    assert rust_bin.is_file(), f"Missing Rust release binary at {rust_bin}"

    server_log_path = e2e_tmp / "server.log"
    server_log = open(server_log_path, "w+", encoding="utf-8")
    proc = subprocess.Popen(
        [str(rust_bin)],
        cwd=str(repo_root),
        env=os.environ.copy(),
        stdout=server_log,
        stderr=subprocess.STDOUT,
    )

    # Wait for health
    import httpx

    base = f"http://127.0.0.1:{port}"
    deadline = time.time() + 15
    while time.time() < deadline:
        try:
            r = httpx.get(f"{base}/api/health", timeout=1.0)
            if r.status_code == 200:
                break
        except Exception:
            time.sleep(0.05)
    else:
        proc.kill()
        server_log.flush()
        server_log.seek(0)
        tail = server_log.read()[-2000:]
        server_log.close()
        raise RuntimeError(f"Rust E2E server never became healthy; log tail:\n{tail}")

    yield {
        "base_url": base,
        "db_path": e2e_tmp,
        "pg_url": pg_url,
        "pg_schema": pg_schema,
        "tmp_root": tmp_root,
        "e2e_tmp": e2e_tmp,
    }

    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
    server_log.close()
    fake_llm.shutdown()
    shutil.rmtree(e2e_tmp, ignore_errors=True)
    from tests.e2e import db_helpers as _db

    try:
        _db.drop_schema(pg_schema)
    except Exception as exc:
        import warnings

        warnings.warn(f"Failed to drop E2E Postgres schema {pg_schema}: {exc}")
    _db.DB_PATH = Path(orig_env.get("AGY_DATA_DIR") or "/data")
    _db.PG_SCHEMA = orig_env.get("AGY_PG_SCHEMA") or "public"
    for k, v in orig_env.items():
        if v is None:
            os.environ.pop(k, None)
        else:
            os.environ[k] = v


@pytest.fixture(autouse=True)
def _isolated_db(e2e_env):
    """Keep the shared session DB pinned in tests.e2e.db_helpers before each test."""
    MockAgent.reset()
    from tests.e2e import db_helpers as _db

    _db.DB_PATH = e2e_env["db_path"]
    yield


@pytest.fixture(autouse=True)
def _pin_e2e_credentials(e2e_env):
    """Ensure the E2E password hash exists in the shared session DB."""
    from tests.e2e import db_helpers as _db

    _db.DB_PATH = e2e_env["db_path"]
    if not _db.get_setting("password_hash"):
        _db.set_setting("password_hash", _db.hash_password("E2E-Password-123!"))
    yield


def _authed_client(e2e_env):
    """An httpx client carrying a valid session cookie for the live E2E server."""
    import httpx

    from tests.e2e import db_helpers as _auth

    token, _sid = _auth.create_session_token("e2eadmin", ip="127.0.0.1")
    c = httpx.Client(base_url=e2e_env["base_url"], timeout=10.0)
    c.cookies.set(_auth.SESSION_COOKIE_NAME, token)
    return c


@pytest.fixture(autouse=True)
def _quiesce_running_turns(e2e_env):
    """Guarantee a clean, idle server before every test.

    The v5.1.1 approval gate parks a turn on `run_command` / file-edit tool
    calls until a human allows/denies it (300s timeout). If a test leaves such
    a turn parked, its conversation stays `running`; the NEXT test's fresh
    browser page auto-selects that most-recently-updated conversation and
    reconnects to the live turn (replaying the stale `approval_required`
    banner and sticking `state.streaming=true`), so that test's send is
    silently queued instead of streamed — the assistant response lands in the
    DB but never renders. This fixture cancels stragglers and waits for the
    server to go idle so each test starts from a known-good state."""
    import time

    c = _authed_client(e2e_env)
    try:
        # Cancel any turn still running (e.g. parked at the approval gate) and
        # drop queued follow-ups so they can't drain into this test.
        for _ in range(2):
            convs = c.get("/api/conversations").json().get("conversations", [])
            running = [cv["id"] for cv in convs if cv.get("running") and cv.get("id")]
            for cid in running:
                try:
                    c.post(f"/api/conversations/{cid}/cancel")
                except Exception:
                    pass
                try:
                    c.delete(f"/api/conversations/{cid}/queue")
                except Exception:
                    pass
            if not running:
                break
            time.sleep(0.15)
        # Wait (bounded) for the server to report no running turns.
        deadline = time.time() + 10
        while time.time() < deadline:
            convs = c.get("/api/conversations").json().get("conversations", [])
            if not any(cv.get("running") for cv in convs):
                break
            time.sleep(0.125)
    finally:
        c.close()
    # Defensive: ensure no stale global mock script survives into this test.
    MockAgent.reset()
    yield


@pytest.fixture
def client(e2e_env):
    """httpx client with a valid session cookie (logged in)."""
    import httpx

    from tests.e2e import db_helpers as _auth

    token, _sid = _auth.create_session_token("e2eadmin", ip="127.0.0.1")
    c = httpx.Client(base_url=e2e_env["base_url"], timeout=10.0)
    c.cookies.set(_auth.SESSION_COOKIE_NAME, token)
    yield c
    c.close()


def _start_page_logging(page):
    _RESPONSE_LOG.clear()
    _CONSOLE_LOG.clear()
    page.add_init_script(
        "window.__agyCspViolations = [];"
        "document.addEventListener('securitypolicyviolation', (e) => {"
        "  window.__agyCspViolations.push(`${e.violatedDirective}:${e.blockedURI}`);"
        "});"
    )
    page.on("response", lambda r: _RESPONSE_LOG.append(f"{r.status} {r.url}"))
    page.on("console", lambda m: _CONSOLE_LOG.append(f"{m.type}:{m.text[:200]}") if m.type == "error" else None)
    page.on("pageerror", lambda e: _CONSOLE_LOG.append(f"PAGEERR:{str(e)[:200]}"))


def _new_logged_in_context(e2e_env):
    """Create a fresh Chromium context and log in through the real login form."""
    pytest.importorskip("playwright.sync_api", reason="playwright not installed")
    from playwright.sync_api import sync_playwright

    pw = sync_playwright().start()
    browser = pw.chromium.launch(headless=True)
    context = browser.new_context(viewport={"width": 1440, "height": 900})
    context.set_default_timeout(8000)
    # NOTE: do NOT stub navigator.serviceWorker via init script — it breaks
    # app.js boot. In a fresh context, sw.js registration simply no-ops.
    context.clear_cookies()
    page = context.new_page()
    _start_page_logging(page)
    page.goto(e2e_env["base_url"])
    # login-view starts hidden; app.js reveals it after /api/auth/me returns 401.
    page.wait_for_selector("#login-view:not(.hidden)", timeout=15000)
    page.fill("#login-user", "e2eadmin")
    page.fill("#login-pass", "E2E-Password-123!")
    page.click("#login-form button[type=submit]")
    try:
        page.wait_for_function(
            "() => !document.getElementById('app-view').classList.contains('hidden')",
            timeout=10000,
        )
    except Exception:
        # Dump diagnostics so failures are self-explanatory in CI logs
        diag = {
            "loginErr": page.evaluate("document.getElementById('login-error')?.textContent"),
            "loginHidden": page.evaluate("document.getElementById('login-view')?.classList.contains('hidden')"),
            "responses": _RESPONSE_LOG[-15:],
            "console": _CONSOLE_LOG[-15:],
        }
        raise RuntimeError(f"login flow failed: {diag}") from None
    return pw, browser, context, page


@pytest.fixture
def browser_ctx(e2e_env, _quiesce_running_turns):
    """Fresh headless-Chromium context per test, logged in via the real login form.

    Depends on `_quiesce_running_turns` so the server is guaranteed idle before
    the browser boots — otherwise boot auto-selects the most-recent conversation
    and reconnects to a leftover running/parked turn."""
    pw, browser, context, _page = _new_logged_in_context(e2e_env)
    yield context
    context.close()
    browser.close()
    pw.stop()


@pytest.fixture
def logged_out(e2e_env, request):
    """A fresh, logged-OUT context sitting on the login view (for auth UX tests)."""
    pytest.importorskip("playwright.sync_api", reason="playwright not installed")
    from playwright.sync_api import sync_playwright

    pw = sync_playwright().start()
    browser = pw.chromium.launch(headless=True)
    context = browser.new_context(viewport={"width": 1440, "height": 900})
    context.set_default_timeout(8000)
    context.clear_cookies()
    page = context.new_page()
    _start_page_logging(page)
    page.goto(e2e_env["base_url"])
    page.wait_for_selector("#login-view:not(.hidden)", timeout=15000)
    shot_dir = Path(__file__).resolve().parents[2] / "reports" / "e2e_screenshots" if os.environ.get("AGY_E2E_SCREENSHOTS") == "1" else None
    if shot_dir:
        shot_dir.mkdir(parents=True, exist_ok=True)
        try:
            page.screenshot(path=str(shot_dir / f"{request.node.name}__01_before.png"))
        except Exception:
            pass
    yield page
    if shot_dir:
        try:
            page.screenshot(path=str(shot_dir / f"{request.node.name}__02_after.png"))
        except Exception:
            pass
    if not request.node.get_closest_marker("allow_pageerror"):
        page_errs = [msg for msg in _CONSOLE_LOG if msg.startswith("PAGEERR:")]
        assert not page_errs, f"Uncaught pageerror(s) during {request.node.name}: {page_errs}"
    if not request.node.get_closest_marker("allow_csp_violation"):
        csp = [] if page.is_closed() else page.evaluate("() => window.__agyCspViolations || []")
        assert not csp, f"CSP violation(s) during {request.node.name}: {csp}"
    context.close()
    browser.close()
    pw.stop()


@pytest.fixture
def page(browser_ctx, request):
    """A ready page already inside the app shell (first tab)."""
    p = browser_ctx.pages[0]
    shot_dir = Path(__file__).resolve().parents[2] / "reports" / "e2e_screenshots" if os.environ.get("AGY_E2E_SCREENSHOTS") == "1" else None
    if shot_dir:
        shot_dir.mkdir(parents=True, exist_ok=True)
        try:
            p.screenshot(path=str(shot_dir / f"{request.node.name}__01_before.png"))
        except Exception:
            pass
    yield p
    if shot_dir:
        try:
            p.screenshot(path=str(shot_dir / f"{request.node.name}__02_after.png"))
        except Exception:
            pass
    # Fail loudly on uncaught JS exceptions or CSP violations in any E2E test.
    if not request.node.get_closest_marker("allow_pageerror"):
        page_errs = [msg for msg in _CONSOLE_LOG if msg.startswith("PAGEERR:")]
        assert not page_errs, f"Uncaught pageerror(s) during {request.node.name}: {page_errs}"
    if not request.node.get_closest_marker("allow_csp_violation"):
        csp = [] if p.is_closed() else p.evaluate("() => window.__agyCspViolations || []")
        assert not csp, f"CSP violation(s) during {request.node.name}: {csp}"

