"""E2E smoke tests: server boots, login works, app shell renders (chunk 0)."""

from __future__ import annotations


def test_health_endpoint(client):
    r = client.get("/api/health")
    assert r.status_code == 200


def test_unauthenticated_api_is_rejected(e2e_env):
    import httpx

    r = httpx.get(f"{e2e_env['base_url']}/api/config")
    assert r.status_code == 401


def test_login_page_renders_and_shows_login_view(page, e2e_env):
    # page fixture already logged in via real form; verify shell elements exist
    assert page.evaluate("!document.getElementById('app-view').classList.contains('hidden')")
    assert page.is_visible("#btn-new-chat")
    assert page.is_visible("#prompt-input")
    assert page.is_visible("#btn-send")


def test_login_with_bad_password_shows_error(logged_out):
    page = logged_out
    page.fill("#login-user", "e2eadmin")
    page.fill("#login-pass", "totally-wrong")
    page.click("#login-form button[type=submit]")
    page.wait_for_selector("#login-error:not(.hidden)", timeout=8000)
    err = page.text_content("#login-error") or ""
    assert "password" in err.lower() or "invalid" in err.lower()


def test_first_chat_streams_mock_response(page, client):
    """Send a prompt; the mocked model streams a thought + text back into the UI."""
    page.fill("#prompt-input", "Hello Antigravity E2E")
    page.click("#btn-send")
    try:
        page.wait_for_function(
            """() => document.getElementById('messages').textContent.includes('Mock response')""",
            timeout=15000,
        )
    except Exception:
        convs = client.get("/api/conversations").json().get("conversations", [])
        last = ""
        if convs:
            msgs = client.get(f"/api/conversations/{convs[0]['id']}").json().get("messages", [])
            last = str(msgs[-1])[:300] if msgs else ""
        banner = page.evaluate("document.getElementById('stream-banner-text')?.textContent")
        raise RuntimeError(f"no mock response. last_db_msg={last} banner={banner}")
    # conversation title should update from the prompt (server-side title event)
    page.wait_for_function(
        """() => (document.getElementById('conv-list').textContent || '').includes('Hello Antigravity')""",
        timeout=8000,
    )


def test_no_real_ml_communication(page, client):
    """Guard: turns are served by the mocked agent — the persisted assistant
    message contains the mock text and no real-engine error is recorded."""
    page.fill("#prompt-input", "prove no ML call")
    page.click("#btn-send")
    page.wait_for_function(
        """() => document.getElementById('messages').textContent.includes('Mock response')""",
        timeout=15000,
    )
    # The DB must hold the mocked completion, not an engine error
    convs = client.get("/api/conversations").json()["conversations"]
    assert convs, "conversation should exist"
    cid = convs[0]["id"]
    msgs = client.get(f"/api/conversations/{cid}").json()["messages"]
    assistant = [m for m in msgs if m["role"] == "assistant" and m["content"]]
    assert assistant and "Mock response" in assistant[-1]["content"]
    assert all("unreachable" not in m["content"] for m in assistant)
