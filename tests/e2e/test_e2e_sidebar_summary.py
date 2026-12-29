"""E2E UX suite: sidebar conversation summaries + resizable sidebar.

Covers the LLM summary preview line under each conversation title, the
SSE-driven live update after a mocked turn, and the drag/double-click
resize handle (persisted width, clamping, narrow-mode class).
"""

from __future__ import annotations


def _wait_conv_summary(page, cid: str, timeout_ms: int = 12000):
    page.wait_for_function(
        """(cid) => {
            const row = [...document.querySelectorAll('#conv-list .conv-item')]
              .find(el => el.querySelector('.conv-title')?.textContent);
            return !!document.querySelector('#conv-list .conv-summary');
        }""",
        arg=cid,
        timeout=timeout_ms,
    )


# ---------------------------------------------------------------- summary preview

def test_conversation_summary_preview_is_hidden_after_turn(page):
    """After a mocked turn the sidebar shows a cleanly padded title row with no bottom description."""
    page.click("#btn-new-chat")
    page.wait_for_timeout(100)
    page.fill("#prompt-input", "run docker ffmpeg version check")
    page.keyboard.press("Enter")
    page.wait_for_function(
        "() => document.getElementById('messages').textContent.includes('Mock response')",
        timeout=15000,
    )
    page.wait_for_timeout(150)
    layout = page.evaluate(
        """() => {
            const list = document.getElementById('conv-list');
            const rows = [...document.querySelectorAll('#conv-list .conv-item')];
            const first = rows[0];
            const csList = list ? getComputedStyle(list) : null;
            const csRow = first ? getComputedStyle(first) : null;
            return {
                summaryCount: document.querySelectorAll('#conv-list .conv-summary').length,
                titleText: first?.querySelector('.conv-title')?.textContent?.trim() || '',
                rowGap: csList ? parseFloat(csList.rowGap || csList.gap || '0') : 0,
                padTop: csRow ? parseFloat(csRow.paddingTop || '0') : 0,
            };
        }"""
    )
    assert layout["summaryCount"] == 0, f"expected hidden/absent .conv-summary, got {layout}"
    assert layout["titleText"], "expected a non-empty sidebar title"
    assert layout["rowGap"] >= 6, f"expected >= 6px spacing between chats, got {layout}"
    assert layout["padTop"] >= 10, f"expected comfortable row padding, got {layout}"


def test_summary_endpoint_via_api(page):
    """POST /api/conversations/{cid}/summary forces a refresh and returns the conv."""
    result = page.evaluate(
        """async () => {
            const list = await (await fetch('/api/conversations')).json();
            const cid = list.conversations[0]?.id;
            if (!cid) return { skipped: true };
            const r = await fetch(`/api/conversations/${cid}/summary`, { method: 'POST' });
            const body = await r.json();
            return { status: r.status, summary: body.conversation?.summary ?? null };
        }"""
    )
    if result.get("skipped"):
        return  # no conversations seeded; nothing to refresh
    assert result["status"] == 200
    # summary may be '' for an empty conversation, but the endpoint must succeed
    assert result["summary"] is None or isinstance(result["summary"], str)


# ---------------------------------------------------------------- resizable sidebar

def test_sidebar_resizer_exists_and_has_separator_role(page):
    resizer = page.locator("#sidebar-resizer")
    assert resizer.count() == 1
    assert resizer.get_attribute("role") == "separator"
    assert "resize" in (resizer.get_attribute("title") or "").lower()


def test_sidebar_drag_resize_updates_width_and_persists(page):
    """Pointer-drag on the handle changes --sidebar-w and stores it in localStorage."""
    box = page.locator("#sidebar-resizer").bounding_box()
    assert box, "resizer has no bounding box on desktop viewport"
    start_w = page.evaluate(
        "document.getElementById('sidebar').getBoundingClientRect().width"
    )
    page.mouse.move(box["x"] + box["width"] / 2, box["y"] + box["height"] / 2)
    page.mouse.down()
    page.mouse.move(box["x"] + 120, box["y"] + box["height"] / 2, steps=6)
    page.mouse.up()
    page.wait_for_timeout(100)

    new_w = page.evaluate(
        "document.getElementById('sidebar').getBoundingClientRect().width"
    )
    assert new_w > start_w + 60, f"expected wider sidebar after drag: {start_w} -> {new_w}"
    stored = page.evaluate("localStorage.getItem('agy_sidebar_w')")
    assert stored and int(stored) == round(new_w), f"persisted width mismatch: {stored} vs {new_w}"
    # body cleanup: no lingering resize artifacts
    assert "sidebar-resizing" not in (page.evaluate("document.body.className") or "")


def test_sidebar_width_survives_reload(page):
    """A resized sidebar keeps its width across a page reload (localStorage)."""
    page.evaluate("localStorage.setItem('agy_sidebar_w', '420')")
    page.reload()
    page.wait_for_function(
        "() => !document.getElementById('app-view').classList.contains('hidden')",
        timeout=15000,
    )
    w = page.evaluate("document.getElementById('sidebar').getBoundingClientRect().width")
    assert 400 <= w <= 440, f"expected ~420px restored width, got {w}"


def test_sidebar_double_click_resets_width(page):
    page.evaluate("localStorage.setItem('agy_sidebar_w', '520')")
    page.reload()
    page.wait_for_function(
        "() => !document.getElementById('app-view').classList.contains('hidden')",
        timeout=15000,
    )
    box = page.locator("#sidebar-resizer").bounding_box()
    page.mouse.dblclick(box["x"] + box["width"] / 2, box["y"] + box["height"] / 2)
    page.wait_for_timeout(100)
    w = page.evaluate("document.getElementById('sidebar').getBoundingClientRect().width")
    assert 280 <= w <= 310, f"expected reset to ~292px, got {w}"
    assert page.evaluate("localStorage.getItem('agy_sidebar_w')") == "292"


def test_sidebar_narrow_class_toggles_at_threshold(page):
    """Widths below 260px add .is-narrow (single-line summaries, tighter type)."""
    page.evaluate("localStorage.setItem('agy_sidebar_w', '240')")
    page.reload()
    page.wait_for_function(
        "() => !document.getElementById('app-view').classList.contains('hidden')",
        timeout=15000,
    )
    assert page.evaluate("document.getElementById('sidebar').classList.contains('is-narrow')")

    page.evaluate("localStorage.setItem('agy_sidebar_w', '400')")
    page.reload()
    page.wait_for_function(
        "() => !document.getElementById('app-view').classList.contains('hidden')",
        timeout=15000,
    )
    assert not page.evaluate("document.getElementById('sidebar').classList.contains('is-narrow')")


def test_sidebar_width_clamped_to_bounds(page):
    """Out-of-range persisted widths clamp into [220, 560]."""
    page.evaluate("localStorage.setItem('agy_sidebar_w', '9999')")
    page.reload()
    page.wait_for_function(
        "() => !document.getElementById('app-view').classList.contains('hidden')",
        timeout=15000,
    )
    w = page.evaluate("document.getElementById('sidebar').getBoundingClientRect().width")
    assert w <= 565, f"expected clamp to <=560, got {w}"

    page.evaluate("localStorage.setItem('agy_sidebar_w', '10')")
    page.reload()
    page.wait_for_function(
        "() => !document.getElementById('app-view').classList.contains('hidden')",
        timeout=15000,
    )
    w = page.evaluate("document.getElementById('sidebar').getBoundingClientRect().width")
    assert w >= 215, f"expected clamp to >=220, got {w}"


def test_streamed_chat_meta_updates_sidebar_immediately_and_strips_tag(page):
    """[[CHAT_TITLE:...]] streamed at start of LLM response updates Title-Case label immediately and stays hidden from bubble."""
    from tests.e2e.mock_model import MockAgent, Text

    def script(_prompt, _idx):
        return [
            Text('[[CHAT_TITLE: install sportarr docker container]]\n'),
            Text("Visible answer after tag."),
        ]

    MockAgent.instances[-1].set_script(script)
    try:
        page.click("#btn-new-chat")
        page.wait_for_timeout(75)
        page.fill("#prompt-input", "install sportarr docker container")
        page.keyboard.press("Enter")
        page.wait_for_function(
            "() => document.getElementById('messages').textContent.includes('Visible answer after tag.')",
            timeout=15000,
        )
        page.wait_for_function(
            """() => {
                const t = document.querySelector('#conv-list .conv-item.active .conv-title');
                return t && t.textContent.includes('Install Sportarr Docker Container');
            }""",
            timeout=10000,
        )
        msg_text = page.evaluate("document.getElementById('messages').textContent")
        assert "CHAT_TITLE" not in msg_text, f"CHAT_TITLE leaked into messages: {msg_text}"
        assert page.evaluate("document.getElementById('topbar-conv-title').textContent") == "Install Sportarr Docker Container"
        assert page.evaluate("document.querySelectorAll('#conv-list .conv-summary').length") == 0
    finally:
        MockAgent.reset()


def test_streamed_leaked_plan_tag_is_stripped_in_browser(page):
    """[[PLAN:...]] streamed after [[CHAT_TITLE:...]] stays hidden from the rendered message."""
    from tests.e2e.mock_model import MockAgent, Text

    def script(_prompt, _idx):
        return [
            Text("[[CHAT_TITLE: agy web commit review]]"),
            Text("\n\n[[PLAN: 1 Locate agy web repo done · 2 Inspect latest commit done]]\n\n"),
            Text("Commit summary body."),
        ]

    MockAgent.instances[-1].set_script(script)
    try:
        page.click("#btn-new-chat")
        page.wait_for_timeout(75)
        page.fill("#prompt-input", "review commit")
        page.keyboard.press("Enter")
        page.wait_for_function(
            "() => document.getElementById('messages').textContent.includes('Commit summary body.')",
            timeout=15000,
        )
        msg_text = page.evaluate("document.getElementById('messages').textContent")
        assert "[[PLAN" not in msg_text, f"[[PLAN leaked into messages: {msg_text}"
        assert "CHAT_TITLE" not in msg_text, f"CHAT_TITLE leaked into messages: {msg_text}"
        assert page.evaluate("document.getElementById('topbar-conv-title').textContent") == "Agy Web Commit Review"
    finally:
        MockAgent.reset()


def test_executed_shell_commands_render_hardcoded_icons_and_descriptions(page):
    """Shell commands & fallback tools render representative filetype icons and hardcoded descriptions in UI."""
    from tests.e2e.mock_model import MockAgent, ToolCall

    def script(_prompt, _idx):
        return [
            ToolCall("tc_shell_1", "run_command", {"CommandLine": "cat README.md && git status"}),
        ]

    MockAgent.instances[-1].set_script(script)
    try:
        page.click("#btn-new-chat")
        page.wait_for_timeout(75)
        page.fill("#prompt-input", "run shell check")
        page.keyboard.press("Enter")
        page.wait_for_function(
            "() => document.querySelectorAll('.agy-act-row').length > 0",
            timeout=15000,
        )
        info = page.evaluate(
            """() => {
                const row = document.querySelector('.agy-act-row');
                return {
                    text: row ? row.textContent.trim() : '',
                    hasIcon: !!(row && row.querySelector('.agy-act-file-icon svg')),
                };
            }"""
        )
        assert info["hasIcon"], f"expected representative SVG icon in {info}"
        assert "Inspect" in info["text"] or "Checked" in info["text"] or "Ran" in info["text"], info
    finally:
        MockAgent.reset()


def test_live_tool_calls_open_activity_and_stack_while_generating(page, client):
    """Live activity accordion opens during generation so tool rows appear visibly, then settles on done."""
    from tests.e2e.mock_model import MockAgent, ToolCall

    conv = client.post(
        "/api/conversations",
        json={"title": "LiveStackE2E", "allow_all_tools": True, "review_file_edits": False},
    ).json()["conversation"]
    page.fill("#conv-search", "LiveStackE2E")
    page.wait_for_function(
        "() => [...document.querySelectorAll('#conv-list .conv-item')].some(x => x.textContent.includes('LiveStackE2E'))",
        timeout=8000,
    )
    page.evaluate(
        "() => { const el = [...document.querySelectorAll('#conv-list .conv-item')].find(x => x.textContent.includes('LiveStackE2E')); if (el) el.click(); }"
    )
    page.wait_for_function(
        "() => (document.getElementById('topbar-conv-title')?.textContent || '').includes('LiveStackE2E')",
        timeout=8000,
    )
    page.fill("#conv-search", "")

    def script(_prompt, _idx):
        return [
            ToolCall("call_1", "run_command", {"CommandLine": "sleep 0.6 && echo step1"}),
        ]

    MockAgent.instances[-1].set_script(script)
    try:
        page.fill("#prompt-input", "slow shell check")
        page.keyboard.press("Enter")
        page.wait_for_function(
            "() => { const d = document.querySelector('.agy-activity.is-live'); return !!(d && d.open && d.querySelectorAll('.agy-act-row').length > 0); }",
            timeout=15000,
        )
        live_info = page.evaluate(
            """() => {
                const det = document.querySelector('.agy-activity.is-live');
                const row = det && det.querySelector('.agy-act-row');
                return {
                    open: Boolean(det && det.open),
                    rowVisible: Boolean(row && row.offsetHeight > 0),
                };
            }"""
        )
        assert live_info["open"] is True and live_info["rowVisible"] is True, live_info
        page.wait_for_function(
            "() => !document.querySelector('.agy-activity.is-live')",
            timeout=15000,
        )
        settled_info = page.evaluate(
            """() => {
                const det = document.querySelector('.agy-activity');
                return {
                    open: Boolean(det && det.open),
                    rows: det ? det.querySelectorAll('.agy-act-row').length : 0,
                };
            }"""
        )
        assert settled_info["open"] is False and settled_info["rows"] == 1, settled_info
    finally:
        MockAgent.reset()
