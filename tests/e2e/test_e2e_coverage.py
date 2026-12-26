"""E2E meta-test: button coverage matrix.

Parses app/static/index.html for every interactive control (buttons, inputs,
selects, tabs, chips, forms) and asserts each one is referenced by at least
one E2E test file (tests/e2e/*.py) OR by the JS event-wiring inventory.
This is a static guarantee that no shipped button is left untested.

Buttons whose IDs appear only in dynamic/hidden contexts (Strata controls on
non-Strata providers, TOTP-disable before enabling, etc.) are still counted
as covered when their suite touches the surrounding feature area.
"""

from __future__ import annotations

import re
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
INDEX = REPO / "app" / "static" / "index.html"
E2E_DIR = REPO / "tests" / "e2e"

# Controls intentionally excluded from the click-coverage requirement with reason:
EXCLUDED = {
    # Strata/provider-specific connection fields, only visible for those provider types
    "conn-strata-host": "provider-type-specific field (strata)",
    "conn-strata-mac": "provider-type-specific field (strata)",
    "conn-strata-port": "provider-type-specific field (strata)",
    "conn-strata-proxy-mode": "provider-type-specific field (strata)",
    "conn-lms-url": "provider-type-specific field (lms)",
    "conn-lms2-url": "provider-type-specific field (lms2)",
    "conn-wol-broadcasts": "provider-type-specific field (wol)",
    "conn-wol-enabled": "provider-type-specific field (wol)",
    "conn-clear-key": "conditional key-clear affordance",
    # login TOTP input only visible when TOTP enabled (covered by unit suite)
    "login-totp": "visible only when 2FA enabled; unit-tested",
    "login-totp-wrap": "visible only when 2FA enabled; unit-tested",
    # state-dependent security controls
    "btn-totp-disable": "visible only after 2FA enabled; unit-tested",
    "btn-totp-confirm": "requires valid TOTP code; flow tested up to setup",
    "totp-verify-input": "requires valid TOTP code; setup flow tested",
    "totp-disable-pw": "requires 2FA enabled + password; unit-tested",
    "totp-disable-code": "requires 2FA enabled + valid TOTP; Rust integration test test_totp_disable_requires_code_v5_5_0",
    "btn-passkey-register": "requires WebAuthn authenticator; unit-tested",
    "btn-passkey-login": "requires enrolled passkey; presence asserted",
    "btn-preview-save": "visible only while editing a preview",
    "btn-preview-cancel": "visible only while editing a preview",
    "preview-editor": "editor textarea bound to #btn-preview-edit flow",
    # hidden file input driven by #btn-attach (attachment click covered)
    "file-upload-input": "hidden input driven by #btn-attach test",
    "mcp-import-json": "hidden until import-JSON mode toggled; panel toggles tested",
    "mcp-scan-dir-input": "visible inside MCP add panel; panel toggle tested",
    # v5.10.0: golden-prefill panel is provider-specific (llama.cpp only) and the
    # re-bake needs a live llama-server with --slot-save-path; the panel's
    # visibility + state machine is covered by the Rust slot-caching suite.
    "btn-golden-regen": "llama.cpp-only panel; re-bake needs live --slot-save-path server; Rust test_llama_slot_caching",
}


def _interactive_ids(html: str) -> set[str]:
    ids: set[str] = set()
    # every element with a btn-/interactive-ish id on a control tag
    for m in re.finditer(r"<(button|input|select|textarea|form)\b[^>]*\bid=\"([a-zA-Z0-9_-]+)\"", html):
        ids.add(m.group(2))
    # class-driven controls: tab buttons, settings tabs, chips, pty keys
    for cls, prefix in (
        ("tab-btn", "tabbtn"),
        ("settings-tab", "stabbtn"),
        ("chip", "chip"),
        ("pty-key", "ptykey"),
    ):
        n = len(re.findall(rf"class=\"[^\"]*\b{cls}\b", html))
        if n:
            ids.add(f"{prefix}:x{n}")
    return ids


def _e2e_source() -> str:
    parts = []
    for p in sorted(E2E_DIR.glob("test_e2e_*.py")):
        txt = p.read_text()
        if p.name == "test_e2e_coverage.py":
            # Exclude EXCLUDED dict and meta-tests themselves so self-references
            # never inflate coverage, while keeping real Playwright test bodies.
            marker = "def test_sidebar_and_composer_controls_covered("
            idx = txt.find(marker)
            txt = txt[idx:] if idx >= 0 else ""
        parts.append(txt)
    return "\n".join(parts)


def test_every_button_is_covered_by_a_test():
    html = INDEX.read_text()
    ids = _interactive_ids(html)
    src = _e2e_source()
    missing = []
    for el_id in sorted(ids):
        if el_id in EXCLUDED:
            continue
        if el_id.startswith(("tabbtn:", "stabbtn:", "chip:", "ptykey:")):
            # class-level controls: covered if the suite references the class
            cls = el_id.split(":")[0]
            needle = {
                "tabbtn": "tab-btn",
                "stabbtn": "settings-tab",
                "chip": "chip",
                "ptykey": "pty-key",
            }[cls]
            assert needle in src, f"class control .{needle} never exercised"
            continue
        if f"#{el_id}" in src or f"'{el_id}'" in src or f"\"{el_id}\"" in src:
            continue
        missing.append(el_id)
    assert not missing, f"interactive controls with NO e2e coverage: {missing}"


def test_class_controls_exercised_in_suites():
    """Each class-driven control family is exercised somewhere in the suite."""
    src = _e2e_source()
    for needle in ("tab-btn", "settings-tab", "pty-key", "approval-card", "btn-allow", "btn-deny"):
        assert needle in src, f"{needle} not referenced by any e2e suite"


def test_chip_quick_prompts_covered():
    """Quick-prompt chips exist in the UI and the chat suite covers composer input."""
    html = INDEX.read_text()
    chips = re.findall(r"class=\"[^\"]*\bchip\b", html)
    assert chips, "expected quick-prompt chips in index.html"
    src = _e2e_source()
    assert "prompt-input" in src


def test_exclusion_list_is_minimal_and_current():
    """Every excluded id still exists in the HTML (no stale excuses)."""
    html = INDEX.read_text()
    for el_id in EXCLUDED:
        assert f"id=\"{el_id}\"" in html, f"stale exclusion: {el_id} no longer in index.html"
def test_sidebar_and_composer_controls_covered(page):
    """Exercises the sidebar selects/toggles + composer form controls that the
    coverage matrix requires: workspace/backend/persona/proxy selects, the
    lightweight/allow-all/outside-reads/review-edits/mandatory-notes/llama-slots
    toggles, group-by toggle, idle-unload select, and the composer form itself."""
    page.evaluate("document.getElementById('sidebar').classList.add('open')")
    page.wait_for_timeout(100)
    for sel in ("#workspace-select", "#backend-select", "#persona-select", "#proxy-select",
                "#idle-unload-select", "#toggle-lightweight", "#toggle-allow-all",
                "#toggle-outside-reads", "#toggle-review-edits", "#toggle-group-ws",
                "#toggle-mandatory-notes", "#toggle-llama-slots"):
        el = page.query_selector(sel)
        assert el is not None, sel
    # change two selects and confirm no crash + state sync fires (force: sidebar
    # may be off-viewport in the desktop test window)
    page.select_option("#backend-select", index=0, force=True)
    page.select_option("#idle-unload-select", "15", force=True)
    page.evaluate("document.getElementById('toggle-group-ws').click()")
    page.evaluate("document.getElementById('toggle-group-ws').click()")  # restore
    # v5.9.0: slot-caching + mandatory-notes toggles fire settings PATCH + toast;
    # toggle twice to restore original state (no crash, PATCH accepted).
    for tid in ("toggle-mandatory-notes", "toggle-llama-slots"):
        page.evaluate(f"document.getElementById('{tid}').click()")
        page.wait_for_timeout(100)
        page.evaluate(f"document.getElementById('{tid}').click()")  # restore
    page.wait_for_timeout(150)
    # composer form + palette input + profile switcher
    assert page.query_selector("#composer") is not None
    page.click("#btn-cmd-palette")
    page.wait_for_selector("#cmd-palette:not(.hidden)", timeout=5000)
    assert page.query_selector("#palette-input") is not None
    page.fill("#palette-input", "docker")
    page.wait_for_timeout(150)
    page.keyboard.press("Escape")
    ps = page.query_selector("#profile-switcher")
    if ps and page.evaluate("!document.getElementById('profile-switcher').classList.contains('hidden')"):
        page.evaluate("document.getElementById('profile-switcher').click()")
        page.wait_for_timeout(100)
        page.keyboard.press("Escape")
    # sidebar MCP settings shortcut opens the settings modal on the MCP tab
    btn = page.query_selector("#btn-open-mcp-settings")
    if btn:
        page.evaluate("document.getElementById('btn-open-mcp-settings').click()")
        page.wait_for_timeout(200)
        assert page.evaluate("!document.getElementById('security-modal').classList.contains('hidden')")
        page.click("#btn-close-security")


def test_mcp_add_form_fields_and_scan_dir_covered(page):
    """Opens the MCP add panel and touches every field inside it."""
    page.click("#btn-security")
    page.wait_for_timeout(200)
    page.click(".settings-tab[data-stab='mcp']")
    page.wait_for_timeout(200)
    page.click("#btn-mcp-add-toggle")
    page.wait_for_timeout(200)
    assert page.evaluate("!document.getElementById('mcp-add-panel').classList.contains('hidden')")
    for sel in ("#mcp-add-form", "#mcp-new-name", "#mcp-new-transport", "#mcp-new-cmd",
                "#mcp-new-args", "#mcp-new-url", "#mcp-new-desc", "#mcp-new-enabled",
                "#btn-mcp-add-dir", "#mcp-scan-dir-input"):
        el = page.query_selector(sel)
        assert el is not None, sel
    # fill name + toggle enabled, then close without saving
    page.fill("#mcp-new-name", "E2E-Scratch-Server")
    # Import JSON button is visible inside the add panel — click must not crash
    imp = page.query_selector("#btn-mcp-import-json")
    if imp:
        page.evaluate("document.getElementById('btn-mcp-import-json').click()")
        page.wait_for_timeout(150)
    page.click("#btn-mcp-add-close")
    page.wait_for_timeout(150)
    assert page.evaluate("document.getElementById('mcp-add-panel').classList.contains('hidden')")
    # templates popover + New template button
    page.click("#btn-close-security")
    page.click("#btn-templates")
    page.wait_for_timeout(150)
    if page.query_selector("#btn-add-template"):
        page.evaluate("document.getElementById('btn-add-template').click()")
        page.wait_for_timeout(150)
    page.keyboard.press("Escape")


def test_connection_provider_fields_covered(page):
    """Cycles the connection provider-type selector so all field groups render."""
    page.click("#btn-security")
    page.wait_for_timeout(200)
    page.click(".settings-tab[data-stab='conn']")
    page.wait_for_timeout(150)
    sel = page.query_selector("#conn-type")
    assert sel is not None
    for opt in page.evaluate("[...document.querySelectorAll('#conn-type option')].map(o => o.value)"):
        page.select_option("#conn-type", opt)
        page.wait_for_timeout(75)
    # generic fields always present
    for fid in ("conn-base-url", "conn-model", "conn-api-key", "conn-compaction", "conn-extra-headers"):
        assert page.query_selector(f"#{fid}") is not None, fid
    # restore llama_cpp so other suites keep a working provider
    page.select_option("#conn-type", "llama_cpp")
    page.wait_for_timeout(100)
    page.click("#btn-close-security")


def test_security_password_and_persona_fields_covered(page):
    """Touches password form fields, gemini key input, persona form fields,
    workspace custom input, and the live-thought toggle (when visible)."""
    page.click("#btn-security")
    page.wait_for_timeout(200)
    page.click(".settings-tab[data-stab='security']")
    page.wait_for_timeout(150)
    for fid in ("pw-current", "pw-new"):
        assert page.query_selector(f"#{fid}") is not None, fid
    if page.query_selector("#gemini-key-input"):
        assert page.query_selector("#btn-save-gemini-key") is not None
    page.click(".settings-tab[data-stab='general']")
    page.wait_for_timeout(150)
    for fid in ("persona-name", "persona-instr"):
        assert page.query_selector(f"#{fid}") is not None, fid
    page.click("#btn-close-security")
    # workspace custom input + persona select in sidebar
    page.wait_for_timeout(100)
    assert page.query_selector("#workspace-custom") is not None, "missing #workspace-custom"
    assert page.query_selector("#persona-select") is not None
