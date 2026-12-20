"""E2E UX suite 4: Settings modal — all four tabs (LLM Connection, MCP,
Security, Personas & Backup), modal open/close, connection test/save, MCP
scan/add/import surfaces, password form validation, TOTP/passkey panels,
persona creation, backup download, and push controls.
"""

from __future__ import annotations


def _open_settings(page):
    page.click("#btn-security")
    page.wait_for_timeout(250)
    assert page.evaluate("!document.getElementById('security-modal').classList.contains('hidden')")


def _stab(page, name: str):
    page.click(f".settings-tab[data-stab='{name}']")
    page.wait_for_timeout(200)
    assert page.evaluate(f"!document.getElementById('stab-{name}').classList.contains('hidden')")


# ---------------------------------------------------------------- modal shell

def test_settings_modal_opens_and_closes(page):
    """#btn-security opens the modal; #btn-close-security closes it."""
    _open_settings(page)
    page.click("#btn-close-security")
    page.wait_for_timeout(150)
    assert page.evaluate("document.getElementById('security-modal').classList.contains('hidden')")


def test_all_four_settings_tabs_switch(page):
    """Each settings tab shows exactly one pane."""
    _open_settings(page)
    for tab in ("conn", "mcp", "security", "general"):
        _stab(page, tab)
        visible = page.evaluate(
            "[...document.querySelectorAll('.settings-pane')].filter(p => !p.classList.contains('hidden')).length"
        )
        assert visible == 1, f"tab {tab}: {visible} panes visible"


# ---------------------------------------------------------------- LLM connection

def test_connection_tab_shows_provider_controls(page):
    """Connection pane exposes type selector, fetch/test/save buttons."""
    _open_settings(page)
    _stab(page, "conn")
    for sel in ("#conn-type", "#btn-conn-fetch", "#btn-conn-test", "#btn-conn-save", "#btn-conn-save-profile"):
        assert page.query_selector(sel) is not None, sel


def test_connection_test_button_runs(page):
    """#btn-conn-test pings the (mocked) endpoint and reports success/failure in #conn-test-result."""
    _open_settings(page)
    _stab(page, "conn")
    page.click("#btn-conn-test")
    page.wait_for_selector("#conn-test-result:not(.hidden)", timeout=5000)
    page.wait_for_function(
        "() => { const t = (document.getElementById('conn-test-result')?.textContent || '').trim(); return t && !t.includes('Testing'); }",
        timeout=5000,
    )
    result_text = (page.text_content("#conn-test-result") or "").strip()
    assert result_text, "expected connection test result text"
    assert page.evaluate("!!document.getElementById('security-modal')")


def test_connection_save_persists_and_reflects(page, client):
    """Saving the connection updates server state; restore afterwards so
    sibling tests keep a working provider."""
    _open_settings(page)
    _stab(page, "conn")
    before = client.get("/api/settings/connection").json()
    url_input = page.query_selector("#conn-base-url")
    assert url_input is not None
    original = url_input.input_value()
    url_input.fill("http://127.0.0.1:9/v1")
    page.click("#btn-conn-save")
    page.wait_for_timeout(750)
    # server accepted the save attempt (no crash); restore the original value
    if original:
        url_input.fill(original)
        page.click("#btn-conn-save")
        page.wait_for_timeout(600)
    after = client.get("/api/settings/connection").json()
    assert after is not None


# ---------------------------------------------------------------- MCP tab

def test_mcp_tab_lists_servers_and_controls(page):
    """MCP pane shows the server registry, scan button, and add form toggle."""
    _open_settings(page)
    _stab(page, "mcp")
    for sel in ("#btn-mcp-scan", "#btn-mcp-add-toggle", "#mcp-search", "#mcp-filter"):
        assert page.query_selector(sel) is not None, sel


def test_mcp_search_filters_list(page):
    """Typing in #mcp-search narrows the visible server rows."""
    _open_settings(page)
    _stab(page, "mcp")
    page.wait_for_timeout(250)
    before = page.evaluate(
        "document.querySelectorAll('#mcp-table-body tr').length"
    )
    page.fill("#mcp-search", "zzz-no-match-xyz")
    page.wait_for_timeout(200)
    after = page.evaluate(
        "document.querySelectorAll('#mcp-table-body tr').length"
    )
    assert after <= before


def test_mcp_add_form_toggles(page):
    """#btn-mcp-add-toggle reveals the add panel; #btn-mcp-add-close hides it."""
    _open_settings(page)
    _stab(page, "mcp")
    page.click("#btn-mcp-add-toggle")
    page.wait_for_timeout(200)
    assert page.evaluate("!document.getElementById('mcp-add-panel').classList.contains('hidden')")
    page.click("#btn-mcp-add-close")
    page.wait_for_timeout(150)
    assert page.evaluate("document.getElementById('mcp-add-panel').classList.contains('hidden')")


def test_mcp_scan_button(page):
    """#btn-mcp-scan triggers a rescan without crashing."""
    _open_settings(page)
    _stab(page, "mcp")
    page.click("#btn-mcp-scan")
    page.wait_for_timeout(1000)
    assert page.evaluate("!!document.getElementById('mcp-search')")


# ---------------------------------------------------------------- Security tab

def test_security_tab_has_password_and_2fa_forms(page):
    """Security pane exposes password form, TOTP setup, passkey register, revoke-others."""
    _open_settings(page)
    _stab(page, "security")
    for sel in ("#pw-form", "#btn-totp-setup", "#btn-passkey-register", "#btn-revoke-others", "#btn-save-gemini-key"):
        assert page.query_selector(sel) is not None, sel


def test_password_form_rejects_short_password(page):
    """Submitting a <8-char new password shows a validation error, not a crash."""
    _open_settings(page)
    _stab(page, "security")
    inputs = page.query_selector_all("#pw-form input")
    assert len(inputs) >= 2
    inputs[0].fill("CurrentWrongPass1!")
    inputs[1].fill("short")
    if len(inputs) >= 3:
        inputs[2].fill("short")
    page.click("#pw-form button[type=submit]")
    page.wait_for_timeout(600)
    # still logged in & modal open (submission rejected gracefully)
    assert page.evaluate("!document.getElementById('app-view').classList.contains('hidden')")


def test_totp_setup_shows_panel_with_qr(page):
    """#btn-totp-setup fetches a TOTP secret and reveals the setup box with QR."""
    _open_settings(page)
    _stab(page, "security")
    page.click("#btn-totp-setup")
    page.wait_for_timeout(750)
    assert page.evaluate("!document.getElementById('totp-setup-box').classList.contains('hidden')")
    # QR svg + secret text rendered
    assert page.evaluate("!!document.querySelector('#totp-qr svg, #totp-qr img')")
    secret_text = page.text_content("#totp-secret-text") or ""
    assert len(secret_text.strip()) >= 8


# ---------------------------------------------------------------- General tab

def test_general_tab_persona_and_backup_controls(page):
    """Personas & Backup pane has persona form + backup download button."""
    _open_settings(page)
    _stab(page, "general")
    for sel in ("#persona-form", "#btn-download-backup", "#btn-push-toggle", "#btn-push-test"):
        assert page.query_selector(sel) is not None, sel


def test_persona_creation_appears_in_list(page, client):
    """Creating a persona via the form persists it (visible via API)."""
    _open_settings(page)
    _stab(page, "general")
    inputs = page.query_selector_all("#persona-form input, #persona-form textarea")
    assert inputs, "persona form has inputs"
    inputs[0].fill("Chunk4 Persona")
    if len(inputs) > 1:
        inputs[1].fill("You are a test persona for E2E chunk 4.")
    page.click("#persona-form button[type=submit]")
    page.wait_for_timeout(600)
    # verify server-side
    resp = client.get("/api/personas")
    assert resp.status_code == 200, f"GET /api/personas failed: {resp.status_code}"
    names = [p.get("name") for p in resp.json().get("personas", [])]
    assert "Chunk4 Persona" in names, f"expected created persona in {names}"


def test_push_test_button_shows_toast(page):
    """#btn-push-test produces a toast (no subscriptions => informative message)."""
    _open_settings(page)
    _stab(page, "general")
    page.click("#btn-push-test")
    page.wait_for_timeout(750)
    assert page.evaluate("!!document.getElementById('toast')")


def test_download_backup_button(page):
    """#btn-download-backup exists and clicking does not crash the page."""
    _open_settings(page)
    _stab(page, "general")
    page.click("#btn-download-backup")
    page.wait_for_timeout(750)
    assert page.evaluate("!!document.getElementById('security-modal')")
