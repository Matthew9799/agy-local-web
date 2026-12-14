"""Capture README screenshots of agy-local-web via Playwright against a
sandboxed E2E-style instance (fresh temp DB + scripted mock LLM), so the
gallery is reproducible and independent of the live production container.

Mirrors the environment bootstrapped by tests/e2e/conftest.py::e2e_env,
logs in through the real login form, seeds a demo conversation with a
scripted plan card, then walks the same surfaces as
scripts/capture_readme_screenshots.py.

Usage:
    cargo build --release --locked
    .venv/bin/python scripts/capture_readme_screenshots_e2e.py [out_dir]

Screenshots land in docs/screenshots/ as PNG by default.
"""

import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO))

import httpx
from playwright.sync_api import sync_playwright

RESULTS: list[tuple[str, str]] = []


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


# ---------------------------------------------------------------- mock LLM
class _LLM(BaseHTTPRequestHandler):
    def log_message(self, *a):  # noqa: D102
        pass

    def _send(self, code, body: bytes, ctype="application/json"):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        p = self.path.rstrip("/")
        if p.endswith("/models"):
            self._send(200, json.dumps({"data": [{"id": "mock-llm", "context_length": 131072}]}).encode())
        elif p.endswith(("/health", "/props")):
            self._send(200, b'{"status":"ok"}')
        else:
            self._send(404, b"{}")

    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        raw = self.rfile.read(length)
        if not self.path.rstrip("/").endswith("/chat/completions"):
            self._send(404, b"{}")
            return
        try:
            req = json.loads(raw.decode())
        except Exception:
            req = {}
        msgs = req.get("messages") or []
        last = (msgs[-1].get("content") or "") if msgs else ""
        if req.get("stream") is False:
            self._send(200, json.dumps({
                "choices": [{"message": {"content": "TITLE: Demo Conversation\nSUMMARY: Playwright README demo session."}}]
            }).encode())
            return
        # Stream a canned assistant reply (SSE).
        chunks = [
            "Here is a quick overview of what this console can do:\n\n",
            "- **Multi-provider LLM connections** with live model discovery\n",
            "- **Deterministic workflows** with parallel levels and templates\n",
            "- **Subagents** with a live inspector, plus tools, ops, and MCP registry\n\n",
            "Everything you see here is the shipped UI, captured with Playwright.",
        ]
        cid = "chatcmpl-readme"
        for i, text in enumerate(chunks):
            delta = {"content": text} if i else {"role": "assistant", "content": text}
            self._send(200, b"") if False else None
            if i == 0:
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.end_headers()
            payload = json.dumps({"id": cid, "object": "chat.completion.chunk",
                                  "choices": [{"delta": delta, "finish_reason": None}]})
            self.wfile.write(f"data: {payload}\n\n".encode())
        final = json.dumps({"id": cid, "object": "chat.completion.chunk",
                            "choices": [{"delta": {}, "finish_reason": "stop"}]})
        self.wfile.write(f"data: {final}\n\ndata: [DONE]\n\n".encode())


# ------------------------------------------------------------- demo seeding
DEMO_CONV_ID = uuid.uuid4().hex[:12]


def seed_demo(db_path: Path):
    import sqlite3
    conn = sqlite3.connect(str(db_path), timeout=30)
    now = time.time()
    conn.execute(
        "INSERT INTO conversations (id, title, workspace, summary, created_at, updated_at) VALUES (?, 'README demo session', ?, 'Playwright-captured demo conversation for the README gallery.', ?, ?)",
        (DEMO_CONV_ID, '/workspace', now, now),
    )
    # A user turn with a rich assistant reply incl. a plan table (task card)
    # and a tool-activity row, so the chat screenshot shows real UI structure.
    import hashlib
    conn.execute(
        "INSERT INTO messages (id, conversation_id, role, content, thoughts, tools_json, segments_json, usage_json, status, created_at) "
        "VALUES (?, ?, 'user', ?, '', '[]', '[]', '{}', 'done', ?)",
        (uuid.uuid4().hex[:12], DEMO_CONV_ID, "What can this console do? Show me a plan.", now - 60),
    )
    assistant = (
        "Here is the plan I would run for this workspace audit:\n\n"
        "| # | Step | Status |\n| --- | --- | --- |\n"
        "| 1 | Scan repo for secrets | done |\n"
        "| 2 | Audit dependency pins | running |\n"
        "| 3 | Draft hardening notes | pending |\n\n"
        "I also ran `cargo test` and `npm test` — both suites are green."
    )
    conn.execute(
        "INSERT INTO messages (id, conversation_id, role, content, thoughts, tools_json, segments_json, usage_json, status, created_at) "
        "VALUES (?, ?, 'assistant', ?, 'Reviewing the request…', '[]', '[]', '{\"prompt_tokens\":1840,\"completion_tokens\":212}', 'done', ?)",
        (uuid.uuid4().hex[:12], DEMO_CONV_ID, assistant, now - 30),
    )
    conn.commit()
    conn.close()


# ------------------------------------------------------------------ shots
def shot(page, out: Path, name: str, note: str = ""):
    path = out / f"{name}.png"
    page.screenshot(path=str(path), timeout=15000)
    RESULTS.append((name, note))
    print(f"[ok] {name} {note}", flush=True)


def safe(page, name, fn, note=""):
    try:
        fn()
    except Exception as e:  # noqa: BLE001
        print(f"[skip] {name}: {type(e).__name__}: {str(e)[:140]}", flush=True)


def main():
    out_dir = Path(sys.argv[1]) if len(sys.argv) > 1 else REPO / "docs" / "screenshots"
    out_dir.mkdir(parents=True, exist_ok=True)

    bin_path = REPO / "target" / "release" / "agy-local-web"
    if not bin_path.is_file():
        print("FATAL: build the release binary first (cargo build --release --locked)")
        return 1

    tmp_root = Path(tempfile.mkdtemp(prefix="agy_readme_"))
    db_path = tmp_root / "agy_local.db"
    port, llm_port = free_port(), free_port()
    llm = ThreadingHTTPServer(("127.0.0.1", llm_port), _LLM)
    threading.Thread(target=llm.serve_forever, daemon=True).start()

    env = os.environ.copy()
    env.update({
        "HOST": "127.0.0.1", "PORT": str(port),
        "AGY_DATA_DIR": str(tmp_root),
        "AGY_WEB_DB_PATH": str(db_path),
        "AGY_WEB_UPLOAD_DIR": str(tmp_root / "uploads"),
        "AGY_WEB_SDK_DIR": str(tmp_root / "sdk_sessions"),
        "AGY_USAGE_LOG": str(tmp_root / "usage.jsonl"),
        "AGY_LOCAL_CONFIG": str(tmp_root / "agy_config.json"),
        "AGY_DEFAULT_WORKSPACE": str(tmp_root / "workspace"),
        "AGY_WORKSPACES": str(tmp_root / "workspace"),
        "AGY_LOG_DIR": str(tmp_root / "logs"),
        "AGY_DISK_PATHS": str(tmp_root),
        "AGY_SHARED_SKILLS_DIR": str(tmp_root / "shared_skills"),
        "AGY_STATIC_DIR": str(REPO / "app" / "static"),
        "AGY_HOST_EXEC": "0",
        "AGY_WEB_USERNAME": "admin",
        "AGY_WEB_PASSWORD": "Readme-Demo-123!",
        "AGY_WEB_SECRET": "readme-demo-secret",
        "LLM_PROVIDER": "llama_cpp",
        "LLM_BASE_URL": f"http://127.0.0.1:{llm_port}/v1",
        "LLM_MODEL": "mock-llm",
    })
    for k in ("LLM_API_KEY", "STRATA_API_KEY", "AGY_WEB_PASSWORD_HASH", "GEMINI_API_KEY",
              "IN_DOCKER", "STRATA_HOST", "STRATA_PORT", "STRATA_MAC", "UPSTREAM_API_KEY"):
        env.pop(k, None)
    (tmp_root / "workspace").mkdir(parents=True, exist_ok=True)

    # Seed the DB (server creates schema on boot; seed after first healthy poll).
    proc = subprocess.Popen([str(bin_path)], cwd=str(REPO), env=env,
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    base = f"http://127.0.0.1:{port}"
    deadline = time.time() + 20
    while time.time() < deadline:
        try:
            if httpx.get(f"{base}/api/health", timeout=1.0).status_code == 200:
                break
        except Exception:
            time.sleep(0.2)
    else:
        proc.kill()
        print("FATAL: server never became healthy")
        return 1
    seed_demo(db_path)

    try:
        with sync_playwright() as p:
            browser = p.chromium.launch(headless=True)

            # 01 login (anonymous context)
            anon = browser.new_context(viewport={"width": 1440, "height": 900}, device_scale_factor=2)
            apage = anon.new_page()
            apage.goto(base, wait_until="domcontentloaded")
            apage.wait_for_selector("#login-view:not(.hidden)", state="visible", timeout=15000)
            apage.wait_for_timeout(600)
            safe(apage, "01-login", lambda: shot(apage, out_dir, "01-login", "login view"))
            anon.close()

            ctx = browser.new_context(viewport={"width": 1440, "height": 900}, device_scale_factor=2)
            page = ctx.new_page()

            # Log in through the real form.
            page.goto(base, wait_until="domcontentloaded")
            page.wait_for_selector("#login-view:not(.hidden)", state="visible", timeout=15000)
            page.fill("#login-user", "admin")
            page.fill("#login-pass", "Readme-Demo-123!")
            page.click("#login-form button[type=submit]")
            page.wait_for_selector("#app-view:not(.hidden)", state="visible", timeout=15000)
            page.wait_for_timeout(1200)

            # 02 main chat (fresh)
            safe(page, "02-chat-main", lambda: shot(page, out_dir, "02-chat-main", "chat view, sidebar + composer"))

            # 03 conversation with demo content
            def open_conv():
                convs = page.locator("#conv-list > *")
                if convs.count() == 0:
                    # sidebar list may need a refresh after seeding
                    page.reload(wait_until="domcontentloaded")
                    page.wait_for_selector("#app-view:not(.hidden)", timeout=15000)
                    page.wait_for_timeout(1500)
                    convs = page.locator("#conv-list > *")
                convs.nth(0).click()
                page.wait_for_timeout(1500)
                shot(page, out_dir, "03-conversation", "demo conversation")
            safe(page, "03-conversation", open_conv)

            # 04 settings modal (id=security-modal, panes are .settings-pane)
            def open_settings():
                page.evaluate("document.getElementById('btn-security')?.click()")
                page.wait_for_selector("#security-modal:not(.hidden)", timeout=5000)
                page.wait_for_selector("#stab-conn", state="visible", timeout=5000)
                page.wait_for_timeout(600)
                shot(page, out_dir, "04-settings", "settings modal")
            safe(page, "04-settings", open_settings)
            page.keyboard.press("Escape")
            page.wait_for_timeout(400)

            # 05-12 tools drawer tabs (drawer must be un-hidden; tabs are data-tab buttons)
            def click_tab(tid):
                page.evaluate(f"""() => {{
                  document.getElementById('tools-drawer')?.classList.remove('hidden');
                  document.querySelector('.drawer-tabs [data-tab=\"{tid}\"]')?.click();
                }}""")
                page.wait_for_timeout(1300)

            safe(page, "05-files", lambda: (click_tab("files"), shot(page, out_dir, "05-files", "file browser")))
            safe(page, "06-terminal", lambda: (click_tab("terminal"), page.wait_for_timeout(1200), shot(page, out_dir, "06-terminal", "web terminal")))
            safe(page, "07-logs", lambda: (click_tab("logs"), shot(page, out_dir, "07-logs", "log viewer")))
            safe(page, "08-docker", lambda: (click_tab("docker"), page.wait_for_timeout(1500), shot(page, out_dir, "08-docker", "docker panel")))
            safe(page, "09-diff", lambda: (click_tab("diff"), shot(page, out_dir, "09-diff", "git diff viewer")))
            safe(page, "10-artifacts", lambda: (click_tab("artifacts"), shot(page, out_dir, "10-artifacts", "artifacts tab")))
            safe(page, "11-ops", lambda: (click_tab("ops"), page.wait_for_timeout(1500), shot(page, out_dir, "11-ops", "ops panel")))
            safe(page, "12-subagents", lambda: (click_tab("subagents"), page.wait_for_timeout(1000), shot(page, out_dir, "12-subagents", "subagents panel")))

            # 13 MCP settings section
            def mcp_section():
                page.evaluate("document.getElementById('btn-security')?.click()")
                page.wait_for_selector("#security-modal:not(.hidden)", timeout=5000)
                page.wait_for_timeout(400)
                page.evaluate("document.querySelector('[data-stab=\"mcp\"]')?.click()")
                page.wait_for_timeout(1100)
                shot(page, out_dir, "13-mcp", "MCP registry settings")
                page.keyboard.press("Escape")
                page.wait_for_timeout(300)
            safe(page, "13-mcp", mcp_section)

            # 14 workflow builder modal
            def wf_builder():
                page.evaluate("document.getElementById('btn-workflow-new')?.click()")
                page.wait_for_timeout(1100)
                shot(page, out_dir, "14-workflow-builder", "workflow builder modal")
                page.evaluate("document.getElementById('btn-close-workflow')?.click()")
                page.wait_for_timeout(300)
            safe(page, "14-workflow-builder", wf_builder)

            # 15 command palette
            def palette():
                page.evaluate("document.getElementById('btn-cmd-palette')?.click()")
                page.wait_for_timeout(600)
                shot(page, out_dir, "15-command-palette", "command palette")
                page.keyboard.press("Escape")
                page.wait_for_timeout(300)
            safe(page, "15-command-palette", palette)

            # 16 mobile viewport chat
            mctx = browser.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=3,
                                       is_mobile=True, has_touch=True)
            mpage = mctx.new_page()

            def mobile():
                mpage.goto(base, wait_until="domcontentloaded")
                mpage.wait_for_selector("#login-view:not(.hidden)", timeout=15000)
                mpage.fill("#login-user", "admin")
                mpage.fill("#login-pass", "Readme-Demo-123!")
                mpage.click("#login-form button[type=submit]")
                mpage.wait_for_selector("#app-view:not(.hidden)", timeout=15000)
                mpage.wait_for_timeout(1500)
                shot(mpage, out_dir, "16-mobile-chat", "390x844 mobile viewport")
            safe(mpage, "16-mobile-chat", mobile)
            mctx.close()

            browser.close()
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        llm.shutdown()
        shutil.rmtree(tmp_root, ignore_errors=True)

    print(f"\nCaptured: {len(RESULTS)}")
    for name, note in RESULTS:
        print(f"  {name}  {note}")
    return 0


if __name__ == "__main__":
    sys.exit(main())