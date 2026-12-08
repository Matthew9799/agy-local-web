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

def test_conversation_summary_preview_renders_after_turn(page):
    """After a mocked turn the sidebar row grows a .conv-summary preview line."""
    page.click("#btn-new-chat")
    page.wait_for_timeout(200)
    page.fill("#prompt-input", "summarize me please")
    page.keyboard.press("Enter")
    page.wait_for_function(
        "() => document.getElementById('messages').textContent.includes('Mock response')",
        timeout=15000,
    )
    # The backend schedules a summary refresh when the turn settles; the SSE
    # `summary` event (or the next list reload) must surface a preview line.
    page.wait_for_function(
        """() => {
            const rows = document.querySelectorAll('#conv-list .conv-item');
            return [...rows].some(r => r.querySelector('.conv-summary'));
        }""",
        timeout=12000,
    )
    summary_text = page.evaluate(
        """() => {
            const rows = document.querySelectorAll('#conv-list .conv-item');
            for (const r of rows) {
                const s = r.querySelector('.conv-summary');
                if (s && s.textContent.trim()) return s.textContent.trim();
            }
            return '';
        }"""
    )
    assert summary_text, "expected a non-empty summary preview"
    # Concise enough for the side pane: hard cap enforced server-side.
    assert len(summary_text) <= 200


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
    page.wait_for_timeout(200)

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
    page.wait_for_timeout(200)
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
    """[[CHAT_META:...]] streamed at start of LLM response updates title & summary immediately and stays hidden from bubble."""
    from tests.e2e.mock_model import MockAgent, Text

    def script(_prompt, _idx):
        return [
            Text('[[CHAT_META: title="Live GPU Memory" | summary="Inspecting VRAM footprint and streaming metadata cleanly."]]\n'),
            Text("Visible answer after tag."),
        ]

    MockAgent.instances[-1].set_script(script)
    try:
        page.click("#btn-new-chat")
        page.wait_for_timeout(150)
        page.fill("#prompt-input", "streamed metadata test")
        page.keyboard.press("Enter")
        page.wait_for_function(
            "() => document.getElementById('messages').textContent.includes('Visible answer after tag.')",
            timeout=15000,
        )
        # Wait briefly for live SSE title & summary DOM application
        page.wait_for_function(
            """() => {
                const t = document.querySelector('#conv-list .conv-item.active .conv-title');
                const s = document.querySelector('#conv-list .conv-item.active .conv-summary');
                return t && t.textContent.includes('Live GPU Memory')
                    && s && s.textContent.includes('Inspecting VRAM footprint');
            }""",
            timeout=10000,
        )
        msg_text = page.evaluate("document.getElementById('messages').textContent")
        assert "CHAT_META" not in msg_text, f"CHAT_META leaked into messages: {msg_text}"
        assert page.evaluate("document.getElementById('topbar-conv-title').textContent") == "Live GPU Memory"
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
        page.wait_for_timeout(150)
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
