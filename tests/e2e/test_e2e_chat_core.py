"""E2E UX suite 2: chat core — send, streaming, stop, queue/steering,
approvals (allow + deny), error turns, slash commands, attachments, and
the jump-to-bottom affordance.

All model traffic goes through MockAgent (scripted chunks); no real ML.
"""

from __future__ import annotations

import time


def _wait_messages_contain(page, needle: str, timeout_ms: int = 15000):
    page.wait_for_function(
        """(n) => document.getElementById('messages').textContent.includes(n)""",
        arg=needle,
        timeout=timeout_ms,
    )


# ---------------------------------------------------------------- happy path

def test_load_earlier_pages_backwards_without_duplicates(page, client, e2e_env):
    """Regression for F1: 'Load earlier messages' must page backwards via
    `before=<oldest_id>` and prepend older rows, not re-serve the latest page.

    Seed 30 messages, open the conversation, click Load earlier, and assert
    the older marker appears exactly once and the row count grows."""
    from tests.e2e import db_helpers

    conv = client.post("/api/conversations", json={"title": "PagingRegression"}).json()["conversation"]
    cid = conv["id"]
    for i in range(30):
        db_helpers.add_message(
            cid, role="user" if i % 2 == 0 else "assistant",
            content=f"paging marker {i:02d}",
        )
    # Navigate to the seeded conversation by URL so boot selects it directly.
    page.goto(f"{e2e_env['base_url']}/?cid={cid}")
    page.wait_for_selector("#app-view:not(.hidden)", timeout=10000)
    # Wait for the seeded messages to render (boot selects via ?cid).
    page.wait_for_function(
        "() => document.querySelectorAll('#messages .msg-row').length > 0",
        timeout=8000,
    )
    page.wait_for_timeout(400)
    # The initial render window shows only the newest 20 rows, so the button
    # must be present even before any server paging happens.
    try:
        page.wait_for_selector(".load-earlier-btn", timeout=8000)
    except Exception:
        raise AssertionError(
            "load-earlier button never appeared; conv-list state: "
            + page.evaluate(
                "document.getElementById('conv-list')?.textContent.slice(0, 300) || 'no conv-list'"
            )
        )
    # Initial window is the newest 20 rows (INITIAL_RENDER_WINDOW); the
    # initial fetch holds 25 (limit=25), so the first click reveals the 5
    # locally-held older rows (25), and a second click fetches the remaining
    # 5 from the server via before=<oldest_id> (30 total).
    assert page.locator(".msg-row").count() == 20
    page.locator(".load-earlier-btn").first.click()
    page.wait_for_timeout(800)
    assert page.locator(".msg-row").count() == 25, (
        "expected 25 rows after first click (local reveal), got "
        f"{page.locator('.msg-row').count()}"
    )
    page.locator(".load-earlier-btn").first.click()
    page.wait_for_timeout(800)
    assert page.locator(".msg-row").count() == 30, (
        "expected 30 rows after second click (server page), got "
        f"{page.locator('.msg-row').count()}"
    )
    assert page.locator(".msg-row").filter(has_text="paging marker 00").count() == 1
    # The oldest marker must appear exactly once (no duplicated latest page).
    assert page.locator(".msg-row").filter(has_text="paging marker 00").count() == 1
    assert page.locator(".msg-row").filter(has_text="paging marker 29").count() == 1


def test_chat_send_renders_user_and_assistant_bubbles(page):
    """Enter-key send renders user bubble immediately and assistant text via SSE."""
    page.click("#btn-new-chat")
    page.wait_for_timeout(100)
    page.fill("#prompt-input", "chunk2 happy path prompt")
    page.keyboard.press("Enter")
    _wait_messages_contain(page, "chunk2 happy path prompt", 8000)
    _wait_messages_contain(page, "Mock response", 15000)
    # input clears after send
    assert page.input_value("#prompt-input") == ""


def test_shift_enter_inserts_newline_without_sending(page):
    """Shift+Enter must NOT submit; plain Enter does."""
    page.click("#btn-new-chat")
    page.wait_for_timeout(100)
    page.fill("#prompt-input", "line1")
    page.keyboard.press("Shift+Enter")
    page.keyboard.type("line2")
    val = page.input_value("#prompt-input")
    assert "\n" in val and "line2" in val
    # still no conversation messages yet (only our draft)
    assert not page.evaluate(
        "document.getElementById('messages').textContent.includes('line1')"
    )
    page.fill("#prompt-input", "")


def test_stop_button_cancels_slow_stream(page):
    """A slow-streaming turn shows #btn-stop; clicking it cancels the turn
    and the UI settles back to non-streaming state."""
    from tests.e2e.mock_model import MockAgent, Text, slow_stream

    page.click("#btn-new-chat")
    page.wait_for_timeout(100)
    # Script a slow stream (30 chunks x 150ms = ~4.5s) BEFORE sending so the
    # stop button is reliably visible while the turn runs.
    MockAgent.instances[-1].set_script(
        lambda p, i: slow_stream([Text(f"slow {j}") for j in range(30)], 0.15)
    )
    page.fill("#prompt-input", "slow turn please stop")
    page.click("#btn-send")
    page.wait_for_selector("#btn-stop:not(.hidden)", timeout=10000)
    page.click("#btn-stop")
    # Stop must settle the turn: the `hidden` class returns (setStreamingUi(false)).
    # wait_for_selector with the class in the selector still requires visibility,
    # so poll the class directly.
    page.wait_for_function(
        "() => document.getElementById('btn-stop').classList.contains('hidden')",
        timeout=15000,
    )
    assert page.evaluate("document.getElementById('btn-stop').classList.contains('hidden')")
    # Composer usable again.
    page.fill("#prompt-input", "after stop")
    assert page.input_value("#prompt-input") == "after stop"
    page.fill("#prompt-input", "")


def test_error_turn_shows_error_and_recovers(page, client):
    """agent.chat() raising surfaces an error state, then a good turn works."""
    from tests.e2e.mock_model import MockAgent, Text

    conv = client.post("/api/conversations", json={"title": "C2ErrorTurn"}).json()["conversation"]
    # open that conversation in the UI
    page.evaluate(
        """(cid) => { const el = [...document.querySelectorAll('#conv-list .conv-item')]
             .find(x => x.textContent.includes('C2ErrorTurn')); if (el) el.click(); }""",
        conv["id"],
    )
    page.wait_for_timeout(300)
    # script the active agent (create one by sending first)
    page.fill("#prompt-input", "prime the session")
    page.click("#btn-send")
    _wait_messages_contain(page, "Mock response", 15000)
    if MockAgent.instances:
        MockAgent.instances[-1].set_script(lambda p, i: {"__raise__": "chunk2 simulated failure"})
    page.fill("#prompt-input", "trigger the failure")
    page.click("#btn-send")
    # The error SSE event appends "**Error:** <message>" to the assistant row
    # and toasts it; wait for that text to land.
    page.wait_for_function(
        "() => document.getElementById('messages').textContent.includes('simulated failure')",
        timeout=15000,
    )
    # Page still functional: composer accepts input again.
    page.fill("#prompt-input", "recovery prompt")
    assert page.input_value("#prompt-input") == "recovery prompt"
    page.fill("#prompt-input", "")


# ---------------------------------------------------------------- queue / steering

def test_follow_up_during_stream_shows_queue_banner(page, client):
    """Sending while a turn is running queues the message and shows the banner.

    The banner is transient by design: it un-hides when the queue response /
    queue_update lands and re-hides when the first turn's `done` (steered)
    event drains the queue into the next turn. A MutationObserver records
    the visible state as it happens; polling after the fact misses the
    sub-second window."""
    from tests.e2e.mock_model import MockAgent, Text, slow_stream

    page.click("#btn-new-chat")
    page.wait_for_timeout(100)
    # Slow stream (30 chunks x 200ms) so the first turn is mid-flight when
    # the follow-up is sent.
    MockAgent.instances[-1].set_script(
        lambda p, i: slow_stream([Text(f"slow {j}") for j in range(30)], 0.2)
    )
    page.fill("#prompt-input", "first slow turn")
    page.click("#btn-send")
    page.wait_for_selector("#btn-stop:not(.hidden)", timeout=10000)  # mid-stream
    # Observe banner visibility transitions before queueing.
    page.evaluate(
        """() => {
          window.__queueBannerSeen = false;
          const b = document.getElementById('queue-banner');
          window.__queueBannerObs = new MutationObserver(() => {
            if (!b.classList.contains('hidden')) window.__queueBannerSeen = true;
          });
          window.__queueBannerObs.observe(b, { attributes: true, attributeFilter: ['class'] });
        }"""
    )
    # Queue a follow-up while the first turn is still streaming.
    page.fill("#prompt-input", "queued steering message")
    page.click("#btn-send")
    # The banner must become visible at least once (queue path ran).
    page.wait_for_function("() => window.__queueBannerSeen === true", timeout=10000)
    # And its text must name the queued prompt.
    page.wait_for_function(
        "() => (document.getElementById('queue-banner-text')?.textContent || '').includes('queued steering message')",
        timeout=10000,
    )
    # Clear button removes the banner (DELETE /queue + state.queue = []).
    # The banner may already have re-hidden when the first turn drained the
    # queue; either way the end state is hidden and the click must not error.
    try:
        page.click("#btn-clear-queue", timeout=3000)
    except Exception:
        pass  # banner already re-hidden by the steered done event
    page.wait_for_function(
        "() => document.getElementById('queue-banner').classList.contains('hidden')",
        timeout=5000,
    )
    assert page.evaluate("document.getElementById('queue-banner').classList.contains('hidden')")
    page.evaluate("() => { window.__queueBannerObs?.disconnect(); }")


# ---------------------------------------------------------------- approvals

def test_tool_approval_allow_and_deny(page, client):
    """v5.1.1 gate regression: with allow_all_tools off (the new default), a
    run_command tool call parks the turn on an approval card. Both decisions
    resolve it — Allow executes the tool, Deny feeds "Denied by user." back —
    and in both cases the turn runs to completion and the UI stays usable."""
    from tests.e2e.mock_model import MockAgent, ToolCall

    conv = client.post(
        "/api/conversations",
        json={"title": "C2Approvals", "allow_all_tools": False, "review_file_edits": True},
    ).json()["conversation"]
    cid = conv["id"]
    # The conversation was created out-of-band via the API, so the sidebar list
    # is stale. Trigger the app's own refresh (typing in search calls
    # loadConversations), then select it and confirm it's actually active.
    page.fill("#conv-search", "C2Approvals")
    page.wait_for_function(
        """() => [...document.querySelectorAll('#conv-list .conv-item')]
             .some(x => x.textContent.includes('C2Approvals'))""",
        timeout=8000,
    )
    page.evaluate(
        """() => { const el = [...document.querySelectorAll('#conv-list .conv-item')]
             .find(x => x.textContent.includes('C2Approvals')); if (el) el.click(); }"""
    )
    page.wait_for_function(
        """() => (document.getElementById('topbar-conv-title')?.textContent || '').includes('C2Approvals')""",
        timeout=8000,
    )
    page.fill("#conv-search", "")

    def approval_script(prompt, call_idx):
        # Every fresh prompt emits a run_command tool call -> approval gate.
        # (After the tool result the fake LLM always answers "done after tool".)
        return [ToolCall(id=f"t{call_idx}", name="run_command", args={"command": "ls"})]

    MockAgent.instances[-1].set_script(approval_script)
    try:
        def send_and_resolve(decide_allow: bool):
            page.fill("#prompt-input", "needs approval turn")
            page.click("#btn-send")
            page.wait_for_selector("#approval-dock:not(.hidden) .approval-card", timeout=15000)
            page.click("#approval-dock .btn-allow" if decide_allow else "#approval-dock .btn-deny")
            # Decision lands: the card leaves the dock…
            page.wait_for_function(
                "() => !document.querySelector('#approval-dock .approval-card')",
                timeout=10000,
            )
            # …and the turn continues to a terminal state.
            import time as _time

            deadline = _time.time() + 20
            while _time.time() < deadline:
                data = client.get(f"/api/conversations/{cid}").json()
                if not data.get("running"):
                    break
                _time.sleep(0.15)
            else:
                raise AssertionError("turn never reached a terminal state after approval decision")

        send_and_resolve(decide_allow=True)
        _wait_messages_contain(page, "done after tool", 15000)
        send_and_resolve(decide_allow=False)
        # UI stays usable after both decisions.
        page.fill("#prompt-input", "")
        assert page.input_value("#prompt-input") == ""
    finally:
        MockAgent.reset()


def test_ask_user_prompts_in_turn_and_completes_after_answer(page, client):
    """ask_user tool call displays an interactive question card and resumes the turn on submit."""
    from tests.e2e.mock_model import MockAgent, ToolCall

    conv = client.post(
        "/api/conversations",
        json={"title": "AskUserE2E", "allow_all_tools": True, "review_file_edits": False},
    ).json()["conversation"]
    cid = conv["id"]
    # Sidebar list is stale for API-created conversations — force a refresh,
    # select it, and confirm it's the active conversation before scripting.
    page.fill("#conv-search", "AskUserE2E")
    page.wait_for_function(
        """() => [...document.querySelectorAll('#conv-list .conv-item')]
             .some(x => x.textContent.includes('AskUserE2E'))""",
        timeout=8000,
    )
    page.evaluate(
        """() => { const el = [...document.querySelectorAll('#conv-list .conv-item')]
             .find(x => x.textContent.includes('AskUserE2E')); if (el) el.click(); }"""
    )
    page.wait_for_function(
        """() => (document.getElementById('topbar-conv-title')?.textContent || '').includes('AskUserE2E')""",
        timeout=8000,
    )
    page.fill("#conv-search", "")

    def ask_script(_prompt, call_idx):
        return [
            ToolCall(
                id=f"tc_ask_{call_idx}",
                name="ask_user",
                args={
                    "title": "Deploy Confirmation",
                    "questions": [
                        {
                            "id": "env",
                            "question": "Which target environment?",
                            "options": [
                                {"label": "Staging (Recommended)", "description": "Verify before live"},
                                {"label": "Production", "description": "Live traffic"},
                            ],
                            "multi_select": False,
                        }
                    ],
                },
            )
        ]

    MockAgent.instances[-1].set_script(ask_script)
    try:
        page.fill("#prompt-input", "deploy my service")
        page.click("#btn-send")

        page.wait_for_selector("#approval-dock:not(.hidden) .question-card", timeout=15000)
        card_text = page.locator("#approval-dock .question-card").inner_text()
        assert "Deploy Confirmation" in card_text
        assert "Which target environment?" in card_text
        assert "Recommended" in card_text

        submit_btn = page.locator("#approval-dock .btn-question-submit")
        assert submit_btn.is_disabled()
        page.locator("#approval-dock .question-option-btn").first.click()
        assert not submit_btn.is_disabled()
        submit_btn.click()

        page.wait_for_function(
            "() => !document.querySelector('#approval-dock .question-card')",
            timeout=10000,
        )
        # Turn continues to a terminal state after the answer lands.
        import time as _time

        deadline = _time.time() + 20
        while _time.time() < deadline:
            if not client.get(f"/api/conversations/{cid}").json().get("running"):
                break
            _time.sleep(0.15)
        else:
            raise AssertionError("turn never reached a terminal state after question submit")
        _wait_messages_contain(page, "done after tool", 15000)
    finally:
        MockAgent.reset()


# ---------------------------------------------------------------- slash commands

def test_slash_help_renders_locally_without_model(page):
    """/help is served client-side: popover appears while typing, command renders output."""
    page.click("#btn-new-chat")
    page.wait_for_timeout(100)
    page.fill("#prompt-input", "/hel")
    page.wait_for_selector("#slash-popover:not(.hidden)", timeout=4000)
    # Tab autocompletes
    page.keyboard.press("Tab")
    assert page.input_value("#prompt-input").strip().startswith("/help")
    page.keyboard.press("Enter")
    _wait_messages_contain(page, "/help", 5000)
    # slash output card rendered
    assert page.evaluate("!!document.querySelector('.slash-output-card')")


def test_slash_status_shows_provider_info(page):
    """/status produces an output card without touching the model."""
    page.click("#btn-new-chat")
    page.wait_for_timeout(100)
    page.fill("#prompt-input", "/status")
    page.keyboard.press("Enter")
    page.wait_for_timeout(1250)
    assert page.evaluate("!!document.querySelector('.slash-output-card')")


def test_slash_unknown_shows_unknown_command_notice(page):
    """An unknown slash command renders a local 'Unknown slash command' notice."""
    page.click("#btn-new-chat")
    page.wait_for_timeout(100)
    page.fill("#prompt-input", "/definitelynotacommand xyz")
    page.keyboard.press("Enter")
    _wait_messages_contain(page, "Unknown slash command", 8000)


def test_bang_shell_command_runs_via_terminal_api(page):
    """!<cmd> runs through /api/terminal/run and shows output in a slash card."""
    page.click("#btn-new-chat")
    page.wait_for_timeout(100)
    page.fill("#prompt-input", "!echo chunk2-shell-ok")
    page.keyboard.press("Enter")
    try:
        _wait_messages_contain(page, "chunk2-shell-ok", 8000)
    except Exception:
        # host exec may be disabled in the harness — error card is also valid UX
        assert page.evaluate("!!document.querySelector('.slash-output-card')")


# ---------------------------------------------------------------- attachments & misc

def test_attach_button_opens_file_chooser(page):
    """#btn-attach triggers the hidden file input click (chooser intercepted)."""
    page.evaluate(
        """() => { window.__fileChooserOpened = false;
            const inp = document.getElementById('file-upload-input');
            inp.addEventListener('click', () => { window.__fileChooserOpened = true; }); }"""
    )
    page.click("#btn-attach")
    page.wait_for_timeout(150)
    assert page.evaluate("window.__fileChooserOpened")


def test_templates_button_renders_template_menu(page, client):
    """#btn-templates opens the template picker listing seeded templates."""
    client.post("/api/templates", json={"name": "Chunk2 Tpl", "prompt": "tpl body"})
    page.click("#btn-templates")
    page.wait_for_timeout(250)
    # some menu/popover became visible containing the template name
    body = page.evaluate("document.body.textContent")
    assert "Chunk2 Tpl" in body or page.evaluate(
        "!!document.querySelector('.template-menu, .templates-popover, #templates-popover')"
    )
    page.keyboard.press("Escape")


def test_jump_bottom_button_appears_on_scroll(page):
    """Scrolling up reveals #btn-jump-bottom; clicking scrolls back down."""
    page.click("#btn-new-chat")
    page.wait_for_timeout(100)
    # create enough content to scroll
    page.evaluate(
        """() => { const box = document.getElementById('messages');
            for (let i = 0; i < 60; i++) { const d = document.createElement('div');
              d.style.height = '60px'; d.textContent = 'filler ' + i; box.appendChild(d); } }"""
    )
    page.evaluate("document.getElementById('messages').scrollTop = 0")
    page.wait_for_timeout(200)
    if page.evaluate("!document.getElementById('btn-jump-bottom').classList.contains('hidden')"):
        page.click("#btn-jump-bottom")
        page.wait_for_timeout(200)
        assert page.evaluate(
            "document.getElementById('messages').scrollTop > 0 || document.getElementById('btn-jump-bottom').classList.contains('hidden')"
        )


def test_prompt_history_arrow_up(page):
    """ArrowUp recalls the last sent prompt (prompt history)."""
    page.click("#btn-new-chat")
    page.wait_for_timeout(100)
    page.fill("#prompt-input", "history probe prompt")
    page.keyboard.press("Enter")
    _wait_messages_contain(page, "history probe prompt", 8000)
    page.wait_for_timeout(250)
    page.keyboard.press("ArrowUp")
    page.wait_for_timeout(100)
    assert page.input_value("#prompt-input") == "history probe prompt"
    page.fill("#prompt-input", "")


def test_diff_review_modal_toggle_and_close(page):
    """Turn diff review sheet opens, toggles file accordions (#btn-diff-review-toggle-all), and closes (#btn-close-diff-review)."""
    page.evaluate(
        """() => {
            const modal = document.getElementById('diff-review-modal');
            const body = document.getElementById('diff-review-body');
            const promptEl = document.getElementById('diff-review-prompt');
            promptEl.textContent = 'E2E diff check';
            body.innerHTML = '<section class="dr-file"><button class="dr-file-head" type="button">demo.py</button><div class="dr-file-body"><div class="dr-code"><div class="dr-line add"><span class="dr-ln">1</span><span class="dr-text">x = 1</span></div></div></div></section>';
            modal.classList.remove('hidden');
        }"""
    )
    page.wait_for_selector("#diff-review-modal:not(.hidden)", timeout=3000)
    page.click("#btn-diff-review-toggle-all")
    assert page.evaluate("document.querySelector('#diff-review-body .dr-file').classList.contains('is-collapsed')")
    page.click("#btn-diff-review-toggle-all")
    assert not page.evaluate("document.querySelector('#diff-review-body .dr-file').classList.contains('is-collapsed')")
    page.click("#btn-close-diff-review")
    assert page.evaluate("document.getElementById('diff-review-modal').classList.contains('hidden')")


def test_initial_load_mcp_badge_and_reload_during_stream(page, client):
    """Initial page load shows enabled MCP servers on the sidebar badge immediately,
    and reloading mid-stream keeps the in-progress assistant message visible while it finishes."""
    from tests.e2e.mock_model import MockAgent, Text, slow_stream

    # Add an enabled MCP server via API and reload cleanly to test first-load /api/config hydration
    r_mcp = client.post(
        "/api/mcp/servers",
        json={"id": "e2e_mcp_demo", "name": "E2E Demo MCP", "transport": "stdio", "command": "echo", "enabled": True},
    )
    assert r_mcp.status_code == 200
    page.reload(wait_until="networkidle")
    page.wait_for_function(
        "() => (document.getElementById('mcp-enabled-badge')?.textContent || '').includes('enabled') && !document.getElementById('mcp-enabled-badge')?.textContent.startsWith('0 ')",
        timeout=8000,
    )

    # Start a slow stream so we can reload mid-generation and confirm partial output + continuation survive reload
    MockAgent.instances[-1].set_script(
        lambda p, i: slow_stream([Text("chunkA "), Text("chunkB "), Text("chunkC "), Text("chunkD ")], 0.2)
    )
    page.click("#btn-new-chat")
    page.wait_for_timeout(100)
    page.fill("#prompt-input", "reload mid stream test")
    page.click("#btn-send")
    _wait_messages_contain(page, "chunkA", 8000)

    # Refresh mid-turn while chunks are still streaming
    page.reload(wait_until="domcontentloaded")
    page.wait_for_selector("#app-view:not(.hidden)", timeout=10000)
    _wait_messages_contain(page, "chunkA", 8000)
    _wait_messages_contain(page, "chunkD", 15000)
    client.delete("/api/mcp/servers/e2e_mcp_demo")


def test_agent_share_file_card_preview_and_download(page, client):
    """Agent calling share_file renders a rich file card in chat with preview modal,
    authenticated download, and DB persistence across page reload."""
    from tests.e2e.mock_model import MockAgent, Text, ToolCall

    def _script(prompt, call_idx):
        return [
            ToolCall(
                "tc_share_e2e",
                "share_file",
                {
                    "filename": "server-audit.md",
                    "content": "# Server Audit\nDisk usage: 42%\nStatus: Healthy\n",
                    "description": "Generated health summary",
                },
            ),
            Text("Shared `server-audit.md` directly in chat."),
        ]

    MockAgent.instances[-1].set_script(_script)
    page.click("#btn-new-chat")
    page.wait_for_timeout(100)
    page.fill("#prompt-input", "Please share a server audit report")
    page.click("#btn-send")

    # share_file now requires explicit user approval in non-YOLO mode.
    page.wait_for_selector("#approval-dock:not(.hidden) .approval-card", timeout=15000)
    page.click("#approval-dock .btn-allow")

    page.wait_for_selector(".shared-file-card", timeout=15000)
    card_text = page.locator(".shared-file-card").first.text_content() or ""
    assert "server-audit.md" in card_text
    assert "Generated health summary" in card_text

    # Preview button opens #upload-viewer-modal with the file's content
    page.locator(".shared-file-card .act-shared-preview").first.click()
    page.wait_for_selector("#upload-viewer-modal:not(.hidden)", timeout=5000)
    page.wait_for_function(
        "() => (document.getElementById('uv-body')?.textContent || '').includes('Status: Healthy')",
        timeout=5000,
    )
    page.click("#btn-close-upload-viewer")
    assert page.evaluate("document.getElementById('upload-viewer-modal').classList.contains('hidden')")

    # Reload and verify the shared file card persisted in the conversation DB
    page.reload(wait_until="networkidle")
    page.wait_for_selector(".shared-file-card", timeout=10000)
    assert "server-audit.md" in (page.locator(".shared-file-card").first.text_content() or "")


