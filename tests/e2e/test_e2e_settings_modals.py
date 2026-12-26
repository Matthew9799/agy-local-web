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
    orig_url = before.get("connection", {}).get("base_url") or before.get("base_url") or ""
    url_input = page.query_selector("#conn-base-url")
    assert url_input is not None
    original = url_input.input_value()
    url_input.fill("http://127.0.0.1:9/v1")
    with page.expect_response(lambda r: "/api/settings/connection" in r.url and r.request.method in ("PUT", "POST", "PATCH")) as resp_info:
        page.click("#btn-conn-save")
    assert resp_info.value.status == 200
    saved = client.get("/api/settings/connection").json()
    saved_url = saved.get("connection", {}).get("base_url") or saved.get("base_url") or ""
    assert saved_url == "http://127.0.0.1:9/v1", f"expected persisted base_url, got {saved}"
    # restore the original value
    if original or orig_url:
        url_input.fill(original or orig_url)
        with page.expect_response(lambda r: "/api/settings/connection" in r.url and r.request.method in ("PUT", "POST", "PATCH")) as resp_info2:
            page.click("#btn-conn-save")
        assert resp_info2.value.status == 200
    after = client.get("/api/settings/connection").json()
    after_url = after.get("connection", {}).get("base_url") or after.get("base_url") or ""
    assert after_url == (original or orig_url)


# ---------------------------------------------------------------- MCP tab

def test_mcp_tab_lists_servers_and_controls(page):
    """MCP pane shows the server registry, scan button, and add form toggle."""
    _open_settings(page)
    _stab(page, "mcp")
    for sel in ("#btn-mcp-scan", "#btn-mcp-add-toggle", "#mcp-search", "#mcp-filter"):
        assert page.query_selector(sel) is not None, sel


def test_mcp_search_filters_list(page, client):
    """Typing in #mcp-search narrows the visible server rows."""
    client.post(
        "/api/mcp/servers",
        json={"id": "e2e-filter-srv", "name": "E2E Filter Match", "transport": "stdio", "command": "echo", "enabled": False},
    )
    _open_settings(page)
    _stab(page, "mcp")
    page.wait_for_timeout(300)
    before = page.evaluate(
        "document.querySelectorAll('#mcp-table-body tr').length"
    )
    assert before >= 1, "expected at least one seeded MCP server row"
    page.fill("#mcp-search", "zzz-no-match-xyz")
    page.wait_for_timeout(200)
    after = page.evaluate(
        "document.querySelectorAll('#mcp-table-body tr').length"
    )
    assert after < before, f"expected search to filter rows (before={before}, after={after})"
    client.delete("/api/mcp/servers/e2e-filter-srv")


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
    """#btn-mcp-scan triggers POST /api/mcp/scan and completes cleanly."""
    _open_settings(page)
    _stab(page, "mcp")
    with page.expect_response(lambda r: "/api/mcp/scan" in r.url and r.request.method == "POST") as resp_info:
        page.click("#btn-mcp-scan")
    assert resp_info.value.status == 200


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
    assert len(inputs) == 2
    inputs[0].fill("CurrentWrongPass1!")
    inputs[1].fill("short")
    page.click("#pw-form button[type=submit]")
    page.wait_for_timeout(400)
    invalid = inputs[1].evaluate("el => !el.validity.valid")
    toast_txt = page.evaluate("document.getElementById('toast')?.classList.contains('hidden') ? '' : (document.getElementById('toast')?.textContent || '')")
    assert invalid or toast_txt, "short password must fail HTML5 validation or show an error toast"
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
    """#btn-push-test produces a visible toast message."""
    _open_settings(page)
    _stab(page, "general")
    page.click("#btn-push-test")
    page.wait_for_selector("#toast:not(.hidden)", timeout=5000)
    assert (page.text_content("#toast") or "").strip()


def test_download_backup_button(page):
    """#btn-download-backup triggers GET /api/backup/export returning 200."""
    _open_settings(page)
    _stab(page, "general")
    with page.expect_response(lambda r: "/api/backup/export" in r.url) as resp_info:
        page.click("#btn-download-backup")
    assert resp_info.value.status == 200
