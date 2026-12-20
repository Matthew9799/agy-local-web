#!/usr/bin/env python3
"""Playwright UI audit sweep against the LIVE agy-local-web container.

Logs in with the credentials supplied by the user, exercises every major
surface, and writes a screenshot + console-error report per page into
reports/audit-2026-12-19/. Credentials come from env vars only.

Run:  .venv/bin/python scripts/audit_ui.py
"""
import json
import os
import sys
import time
from pathlib import Path

from playwright.sync_api import sync_playwright

BASE = os.environ.get("AGY_BASE", "http://127.0.0.1:8090")
OUT = Path(os.environ.get("AGY_AUDIT_OUT", "reports/audit-ui"))

results = []


def record(page, name, action):
    shot = OUT / f"{name}.png"
    page.screenshot(path=str(shot), full_page=False)
    errors = []
    for line in page.evaluate("() => window.__auditErrors || []"):
        errors.append(line)
    results.append({"page": name, "action": action, "screenshot": str(shot),
                    "console_errors": errors})
    print(f"[{name}] {action} -> {shot}", flush=True)


def install_error_collector(page):
    page.add_init_script(
        "window.__auditErrors = []; "
        "window.addEventListener('error', e => window.__auditErrors.push(e.message)); "
        "window.addEventListener('unhandledrejection', e => window.__auditErrors.push('unhandledrejection: ' + String(e.reason)));"
    )


def main():
    user = os.environ.get("AGY_USER")
    pw = os.environ.get("AGY_PASS")
    if not user or not pw:
        print("AGY_USER / AGY_PASS env vars are required", file=sys.stderr)
        sys.exit(2)
    OUT.mkdir(parents=True, exist_ok=True)

    with sync_playwright() as p:
        browser = p.chromium.launch(headless=True)
        ctx = browser.new_context(viewport={"width": 1440, "height": 900})
        page = ctx.new_page()
        install_error_collector(page)

        page.goto(BASE, wait_until="networkidle", timeout=30000)
        # Login (password form is the default path; passkey button is optional)
        if page.locator("#login-pass").count():
            page.fill("#login-user", user)
            page.fill("#login-pass", pw)
            page.click('button[type="submit"]')
            page.wait_for_selector("#app-view:not(.hidden)", timeout=20000)
            record(page, "01_main_after_login", "login with password")
        else:
            print("Login form not found; already logged in?")
            record(page, "01_main_after_login", "no login form present")

        # Wait for boot: conversation list or empty state
        page.wait_for_timeout(1500)
        record(page, "02_boot_settled", "after 1.5s settle")

        # Open Settings (connection tab)
        page.click("#btn-security")
        page.wait_for_timeout(800)
        record(page, "03_settings_conn_tab", "open settings")
        for tab, name in [("mcp", "04_settings_mcp_tab"),
                          ("security", "05_settings_security_tab")]:
            try:
                page.locator(f'[data-stab="{tab}"]').first.click()
                page.wait_for_timeout(600)
                record(page, name, f"settings tab {tab}")
            except Exception as exc:  # noqa: BLE001
                print(f"tab {tab} failed: {exc}")
        page.keyboard.press("Escape")
        page.wait_for_timeout(300)

        # Sidebar / drawers
        for sel, name in [("#btn-new-chat", "06_new_chat_btn"),
                          ("#btn-workflows", "07_workflows_chip")]:
            try:
                if page.locator(sel).count() and page.locator(sel).is_visible():
                    page.click(sel)
                    page.wait_for_timeout(700)
                    record(page, name, f"click {sel}")
                    page.keyboard.press("Escape")
            except Exception as exc:  # noqa: BLE001
                print(f"{sel} failed: {exc}")

        # New conversation via button if present
        if page.locator("#btn-new-chat").count():
            page.click("#btn-new-chat")
            page.wait_for_timeout(800)
            record(page, "08_new_conversation", "create new conversation")
            # Send a prompt (provider may be offline; verify UI behaviour)
            page.fill("#prompt-input", "Audit ping: reply with one short sentence.")
            page.click("#btn-send")
            page.wait_for_timeout(2500)
            record(page, "09_prompt_sent", "send prompt, 2.5s later")
            page.wait_for_timeout(3000)
            record(page, "10_prompt_settled", "send prompt, 5.5s later")
            # Stop if still streaming
            if page.locator("#btn-stop").is_visible():
                page.click("#btn-stop")
                page.wait_for_timeout(1000)
                record(page, "11_turn_stopped", "stop streaming")

        # Load-earlier button probe (only meaningful with >25 messages)
        if page.locator(".load-earlier-btn").count():
            before = page.locator(".msg-row").count()
            page.locator(".load-earlier-btn").first.click()
            page.wait_for_timeout(1200)
            after = page.locator(".msg-row").count()
            record(page, "12_load_earlier", f"rows before={before} after={after}")
            print(f"LOAD-EARLIER rows {before} -> {after}")
        else:
            print("no load-earlier button (conversation <= 25 msgs or windowed)")

        # Console errors summary
        errs = page.evaluate("() => window.__auditErrors || []")
        print(f"\nCONSOLE ERRORS: {len(errs)}")
        for e in errs:
            print("  -", e)
        (OUT / "audit_results.json").write_text(json.dumps(results, indent=2))
        browser.close()
        if errs:
            sys.exit(1)


if __name__ == "__main__":
    main()
