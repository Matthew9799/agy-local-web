"""Capture README screenshots of the live agy-local-web app via Playwright.

Uses a pre-minted session cookie (agy_local_session) so no password needed.
Screenshots land in /home/matt/agy-local-web/docs/screenshots/.
"""

import os
import sys
from pathlib import Path

from playwright.sync_api import sync_playwright

BASE = os.environ.get("AGY_BASE_URL", "http://127.0.0.1:8090")
OUT = Path(__file__).resolve().parents[1] / "docs" / "screenshots"

RESULTS = []


def shot(page, name, note=""):
    path = OUT / f"{name}.png"
    page.screenshot(path=str(path), timeout=15000)
    RESULTS.append((name, str(path), note))
    print(f"[ok] {name}.png {note}", flush=True)


def safe(page, name, fn, note=""):
    try:
        fn()
    except Exception as e:  # noqa: BLE001
        print(f"[skip] {name}: {type(e).__name__}: {str(e)[:140]}", flush=True)


def main():
    token = os.environ.get("AGY_SESSION_TOKEN", "").strip()
    if not token:
        print("Set AGY_SESSION_TOKEN env var before running.", file=sys.stderr)
        return 1
    OUT.mkdir(parents=True, exist_ok=True)
    with sync_playwright() as p:
        browser = p.chromium.launch(headless=True)

        # 1. Login page (fresh context, no cookie)
        anon = browser.new_context(viewport={"width": 1440, "height": 900}, device_scale_factor=2)
        apage = anon.new_page()
        apage.goto(BASE, wait_until="domcontentloaded")
        apage.wait_for_selector("#login-view:not(.hidden)", state="visible", timeout=15000)
        apage.wait_for_timeout(800)
        safe(apage, "01-login", lambda: shot(apage, "01-login", "login view"))
        anon.close()

        ctx = browser.new_context(viewport={"width": 1440, "height": 900}, device_scale_factor=2)
        ctx.add_cookies([{"name": "agy_local_session", "value": token, "url": BASE}])
        page = ctx.new_page()

        # 2. Main chat
        page.goto(BASE, wait_until="domcontentloaded")
        page.wait_for_selector("#app-view:not(.hidden)", state="visible", timeout=20000)
        page.wait_for_timeout(2500)
        safe(page, "02-chat-main", lambda: shot(page, "02-chat-main", "chat view with sidebar + composer"))

        # 3. Open an existing conversation (if any)
        def open_conv():
            convs = page.locator("#conv-list > *")
            if convs.count() == 0:
                raise RuntimeError("no conversations in list")
            convs.nth(0).click()
            page.wait_for_timeout(2000)
            shot(page, "03-conversation", "opened first conversation")
        safe(page, "03-conversation", open_conv)

        # 4. Settings modal (gear button) - LLM Connection tab
        def open_settings():
            page.evaluate("""() => {
              const el = [...document.querySelectorAll('button')].find(b => {
                const t = ((b.title || '') + ' ' + (b.getAttribute('aria-label') || '')).toLowerCase();
                return t.includes('setting');
              });
              if (el) el.click();
            }""")
            page.wait_for_timeout(1000)
            page.wait_for_selector(".tab-panel:not(.hidden)", timeout=5000)
            page.wait_for_timeout(600)
            shot(page, "04-settings", "settings modal")
        safe(page, "04-settings", open_settings)
        # close any open modal
        page.evaluate("""() => {
          document.querySelectorAll('.modal-overlay:not(.hidden) button').forEach(b => {
            const t = ((b.title||'')+(b.getAttribute('aria-label')||'')+b.textContent).toLowerCase();
            if (t.includes('close') || t.includes('✕') || t.includes('×')) b.click();
          });
        }""")
        page.keyboard.press("Escape")
        page.wait_for_timeout(500)

        # 5. Tools drawer tabs
        def click_tab(tid):
            tab = tid.removeprefix("tab-")
            page.evaluate(f"document.querySelector('.drawer-tabs [data-tab=\"{tab}\"]')?.click()")
            page.wait_for_timeout(1400)

        safe(page, "05-files", lambda: (click_tab("tab-files"), shot(page, "05-files", "file browser")))
        safe(page, "06-terminal", lambda: (click_tab("tab-terminal"), page.wait_for_timeout(1500), shot(page, "06-terminal", "web terminal")))
        safe(page, "07-logs", lambda: (click_tab("tab-logs"), shot(page, "07-logs", "log viewer")))
        safe(page, "08-docker", lambda: (click_tab("tab-docker"), page.wait_for_timeout(1800), shot(page, "08-docker", "docker panel")))
        safe(page, "09-diff", lambda: (click_tab("tab-diff"), shot(page, "09-diff", "git diff viewer")))
        safe(page, "10-artifacts", lambda: (click_tab("tab-artifacts"), shot(page, "10-artifacts", "artifacts tab")))
        safe(page, "11-ops", lambda: (click_tab("tab-ops"), page.wait_for_timeout(1800), shot(page, "11-ops", "ops panel")))
        safe(page, "12-subagents", lambda: (click_tab("tab-subagents"), page.wait_for_timeout(1200), shot(page, "12-subagents", "subagents panel")))

        # 6. MCP settings section (inside settings modal per stab-* ids)
        def mcp_section():
            page.evaluate("""() => {
              const el = [...document.querySelectorAll('button')].find(b => {
                const t = ((b.title || '') + ' ' + (b.getAttribute('aria-label') || '')).toLowerCase();
                return t.includes('setting');
              });
              if (el) el.click();
            }""")
            page.wait_for_timeout(800)
            page.evaluate("document.getElementById('stab-mcp')?.click()")
            page.wait_for_timeout(1200)
            shot(page, "13-mcp", "MCP registry settings")
            page.keyboard.press("Escape")
            page.wait_for_timeout(400)
        safe(page, "13-mcp", mcp_section)

        # 7. Workflow builder modal
        def wf_builder():
            page.evaluate("document.getElementById('btn-workflow-new')?.click()")
            page.wait_for_timeout(1200)
            shot(page, "14-workflow-builder", "workflow builder modal")
            page.evaluate("document.getElementById('btn-close-workflow')?.click()")
            page.wait_for_timeout(400)
        safe(page, "14-workflow-builder", wf_builder)

        # 8. Command palette
        def palette():
            page.evaluate("document.getElementById('btn-cmd-palette')?.click()")
            page.wait_for_timeout(700)
            shot(page, "15-command-palette", "command palette")
            page.keyboard.press("Escape")
            page.wait_for_timeout(300)
        safe(page, "15-command-palette", palette)

        # 9. Mobile viewport chat
        mctx = browser.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=3, is_mobile=True, has_touch=True)
        mctx.add_cookies([{"name": "agy_local_session", "value": token, "url": BASE}])
        mpage = mctx.new_page()

        def mobile():
            mpage.goto(BASE, wait_until="domcontentloaded")
            mpage.wait_for_selector("#app-view:not(.hidden)", state="visible", timeout=20000)
            mpage.wait_for_timeout(2200)
            shot(mpage, "16-mobile-chat", "390x844 mobile viewport")
        safe(mpage, "16-mobile-chat", mobile)
        mctx.close()

        browser.close()

    print("\nCaptured:", len(RESULTS))
    for name, path, note in RESULTS:
        print(f"  {name}.png  {note}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
