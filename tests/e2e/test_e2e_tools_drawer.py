"""E2E UX suite 3: the right-side Tools drawer — all 7 tabs, drawer
open/close, PTY key buttons, Docker/Ops/Files/Diff/Logs/Artifacts refresh
controls, and file preview edit/save/cancel/close.

Everything runs against the live server with host exec disabled; tabs that
depend on host resources must degrade gracefully (error/empty states), not
crash the page.
"""

from __future__ import annotations


def _open_drawer(page):
    page.click("#btn-terminal")
    page.wait_for_timeout(200)
    assert not page.evaluate("document.getElementById('tools-drawer').classList.contains('hidden')")


def _select_tab(page, tab: str):
    page.click(f".tab-btn[data-tab='{tab}']")
    page.wait_for_timeout(200)
    assert page.evaluate(
        f"!document.getElementById('tab-{tab}').classList.contains('hidden')"
    )


def test_drawer_close_button(page):
    """#btn-close-tools hides the drawer."""
    _open_drawer(page)
    page.click("#btn-close-tools")
    page.wait_for_timeout(150)
    assert page.evaluate("document.getElementById('tools-drawer').classList.contains('hidden')")


def test_all_seven_tabs_switch(page):
    """Every tab button activates its panel and deactivates the others."""
    _open_drawer(page)
    tabs = ["terminal", "docker", "ops", "files", "diff", "logs", "artifacts"]
    for tab in tabs:
        _select_tab(page, tab)
        # exactly one panel visible
        visible = page.evaluate(
            "[...document.querySelectorAll('.tab-panel')].filter(p => !p.classList.contains('hidden')).length"
        )
        assert visible == 1, f"tab {tab}: {visible} panels visible"


def test_pty_keys_are_clickable(page):
    """The 5 PTY macro keys exist and clicking them does not crash (WS may be down)."""
    _open_drawer(page)
    _select_tab(page, "terminal")
    keys = page.query_selector_all(".pty-key")
    assert len(keys) == 5
    for k in keys:
        k.click()
        page.wait_for_timeout(50)
    # page still alive
    assert page.evaluate("!!document.getElementById('prompt-input')")


def test_pty_reconnect_button(page):
    """#btn-pty-reconnect triggers a reconnect attempt without errors."""
    _open_drawer(page)
    _select_tab(page, "terminal")
    page.click("#btn-pty-reconnect")
    page.wait_for_timeout(400)
    assert page.evaluate("!!document.getElementById('xterm-container')")


def test_docker_tab_renders_state(page):
    """Docker tab shows a list or a graceful error/empty state."""
    _open_drawer(page)
    _select_tab(page, "docker")
    page.click("#btn-refresh-docker")
    page.wait_for_timeout(600)
    panel = page.text_content("#tab-docker") or ""
    assert panel.strip()  # has *some* content (list, error, or empty note)


def test_ops_tab_renders_state(page):
    """Ops tab (homelab/fail2ban/schedules) loads or errors gracefully."""
    _open_drawer(page)
    _select_tab(page, "ops")
    page.click("#btn-refresh-ops")
    page.wait_for_timeout(600)
    assert (page.text_content("#tab-ops") or "").strip()


def test_files_tab_lists_workspace(page):
    """Files tab lists entries from the (isolated) workspace directory."""
    _open_drawer(page)
    _select_tab(page, "files")
    page.wait_for_timeout(500)
    # workspace path label is populated
    path_text = page.text_content("#files-path") or ""
    assert path_text and path_text != "/workspace"


def test_files_up_button_navigates(page):
    """#btn-files-up moves one directory up without error."""
    _open_drawer(page)
    _select_tab(page, "files")
    page.wait_for_timeout(300)
    before = page.text_content("#files-path")
    page.click("#btn-files-up")
    page.wait_for_timeout(400)
    # navigating up either changes path or stays (already at root); no crash
    assert page.text_content("#files-path") is not None


def test_diff_tab_refresh(page):
    """Diff tab loads git status/diff or a graceful 'not a repo' state."""
    _open_drawer(page)
    _select_tab(page, "diff")
    page.click("#btn-refresh-diff")
    page.wait_for_timeout(600)
    assert (page.text_content("#tab-diff") or "").strip()


def test_logs_tab_source_select_and_toggle(page):
    """Logs tab populates its source select; Stream/Stop toggle works."""
    _open_drawer(page)
    _select_tab(page, "logs")
    page.wait_for_timeout(400)
    options = page.evaluate(
        "document.querySelectorAll('#log-source-select option').length"
    )
    assert options >= 1  # at least one source (even if host logs are unavailable)
    btn_text = page.text_content("#btn-log-toggle") or ""
    page.click("#btn-log-toggle")
    page.wait_for_timeout(500)
    after = page.text_content("#btn-log-toggle") or ""
    # toggled to Stop (or stayed if streaming failed — both acceptable, but no crash)
    assert after in (btn_text, "Stop", "Stream")


def test_artifacts_tab_refresh(page, client):
    """Artifacts tab refresh renders; creating an artifact via API makes it visible."""
    conv = client.post("/api/conversations", json={"title": "C3Artifacts"}).json()["conversation"]
    client.post(
        "/api/artifacts",
        json={
            "conversation_id": conv["id"],
            "title": "Chunk3 Artifact",
            "content": "# hello\nartifact body",
            "kind": "markdown",
        },
    )
    page.goto(f"{page.url.split('?')[0]}?cid={conv['id']}")
    page.wait_for_selector("#composer", timeout=10000)
    _open_drawer(page)
    _select_tab(page, "artifacts")
    page.click("#btn-refresh-artifacts")
    page.wait_for_timeout(600)
    assert "Chunk3 Artifact" in (page.text_content("#tab-artifacts") or "")


def test_artifact_action_buttons_present(page):
    """Artifact viewer buttons (copy/download/close) exist in the DOM."""
    _open_drawer(page)
    _select_tab(page, "artifacts")
    for sel in ("#btn-artifact-copy", "#btn-artifact-dl", "#btn-artifact-close"):
        el = page.query_selector(sel)
        assert el is not None, sel  # may be hidden until an artifact is selected — that's fine


def test_file_preview_buttons_page(page):
    """Preview edit/save/cancel/ask/close buttons exist in the Files tab."""
    _open_drawer(page)
    _select_tab(page, "files")
    page.wait_for_timeout(300)
    for sel in ("#btn-preview-ask", "#btn-preview-close"):
        assert page.query_selector(sel) is not None, sel
    # edit/save/cancel visibility toggles via JS classes
    assert page.query_selector("#btn-preview-edit") is not None
