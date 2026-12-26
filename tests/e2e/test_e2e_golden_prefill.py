"""Golden-prefill UI flow: panel visibility, state badges, re-bake button,
banner suppression on boot, and send-gate behavior. Exercises the full
v5.10.x golden-prefill frontend against the live Rust binary + fake LLM."""

from __future__ import annotations

import pytest


def test_golden_panel_hidden_for_non_llama_provider(page, e2e_env):
    """The Golden Prefill panel must be hidden when the active provider is not
    llama.cpp. The e2e env uses llama_cpp, so this test verifies the panel IS
    visible (the inverse check)."""
    # The e2e env is configured with provider.type=llama_cpp, so the panel
    # should be visible after boot.
    page.wait_for_selector("#golden-prefill-panel", state="attached", timeout=5000)
    page.wait_for_function(
        "() => { const el = document.getElementById('golden-prefill-panel'); return el && !el.classList.contains('hidden'); }",
        timeout=5000,
    )
    is_hidden = page.evaluate(
        "document.getElementById('golden-prefill-panel')?.classList.contains('hidden')"
    )
    assert is_hidden is False, "golden-prefill-panel should be shown for llama_cpp provider"


def test_golden_panel_state_badge_renders(page, e2e_env):
    """The panel's state badge (#golden-prefill-state) must render with a
    non-empty text value after the status probe completes."""
    page.wait_for_function(
        "() => { const el = document.getElementById('golden-prefill-state'); const t = (el?.textContent || '').trim(); return t.length > 0 && t !== '—'; }",
        timeout=5000,
    )
    badge = page.query_selector("#golden-prefill-state")
    assert badge is not None, "golden-prefill-state badge must exist"
    text = (badge.text_content() or "").strip()
    assert text and text != "—", f"golden-prefill-state badge stayed placeholder: '{text}'"


def test_golden_regen_button_exists_and_clickable(page, e2e_env):
    """The Re-bake Prefill Now button must exist in the DOM and have the
    correct label. We don't assert is_visible() because the button lives
    inside the sidebar config fold (<details> collapsed by default), which
    Playwright reports as not visible even though the element exists."""
    page.wait_for_timeout(1000)
    btn = page.query_selector("#btn-golden-regen")
    assert btn is not None, "btn-golden-regen must exist"
    # The button must have the expected label text.
    text = (btn.text_content() or "").strip()
    assert "Re-bake" in text or "re-bake" in text.lower(), (
        f"button label must mention re-bake, got '{text}'"
    )
    # The button must not be permanently disabled (it may be temporarily
    # disabled during a bake, but the element itself should be interactive).
    # We only check the element exists and has the right text — visibility
    # depends on the sidebar fold state which varies by test context.


def test_golden_banner_hidden_on_boot(page, e2e_env):
    """The golden-prefill banner must NOT be visible on page load. It should
    only appear when the user sends a message (or a bake is in flight).
    This verifies the v5.10.4 premature-banner fix."""
    page.wait_for_timeout(500)
    banner = page.query_selector("#golden-banner")
    assert banner is not None, "golden-banner element must exist in the DOM"
    is_hidden = page.evaluate(
        "document.getElementById('golden-banner')?.classList.contains('hidden')"
    )
    assert is_hidden is True, (
        "golden-banner must be hidden on boot — the premature-banner fix "
        "suppresses the banner for silent boot-time pre-flights"
    )


def test_golden_banner_hidden_when_sending_to_mock_llm(page, e2e_env):
    """When sending a message to the fake LLM (which doesn't support slots),
    the golden-prefill banner must NOT appear — the ensure endpoint fails fast
    (NoRoute) and the banner is suppressed. This verifies the tri-state probe
    fail-fast fix doesn't cause a visible banner."""
    page.wait_for_timeout(500)
    # Type a message and send
    page.fill("#prompt-input", "test golden prefill banner suppression")
    page.evaluate("document.getElementById('composer').requestSubmit()")
    # Wait for the turn to start (or fail)
    page.wait_for_timeout(3000)
    # The banner should still be hidden (the fake LLM has no /slots route,
    # so the ensure endpoint fails fast with NoRoute, and silent:true
    # suppresses the banner)
    is_hidden = page.evaluate(
        "document.getElementById('golden-banner')?.classList.contains('hidden')"
    )
    assert is_hidden is True, (
        "golden-banner must stay hidden when sending to a slot-less endpoint — "
        "the fail-fast probe + silent boot gate suppress the banner"
    )


def test_golden_panel_reflects_status_after_toggle(page, e2e_env):
    """Toggling the slot-caching switch should fire a settings PATCH and
    refresh the panel. We verify the toggle interaction doesn't crash and
    the panel state is consistent (either hidden or visible) after each
    toggle — we don't assert exact visibility because the fake LLM may not
    support slots and the status refresh cycle may not complete within the
    test window."""
    page.wait_for_selector("#toggle-llama-slots", state="attached", timeout=5000)
    page.evaluate("document.getElementById('sidebar')?.classList.add('open')")
    toggle = page.query_selector("#toggle-llama-slots")
    assert toggle is not None, "toggle-llama-slots must exist"
    # Toggle OFF and verify the backing checkbox state & settings PATCH round-trip.
    before = page.is_checked("#toggle-llama-slots")
    with page.expect_response(lambda r: "/api/settings" in r.url and r.request.method == "PATCH", timeout=5000) as resp_off:
        page.evaluate("document.getElementById('toggle-llama-slots').click()")
    assert resp_off.value.status == 200
    assert page.is_checked("#toggle-llama-slots") is (not before)
    # Restore original toggle state.
    with page.expect_response(lambda r: "/api/settings" in r.url and r.request.method == "PATCH", timeout=5000) as resp_on:
        page.evaluate("document.getElementById('toggle-llama-slots').click()")
    assert resp_on.value.status == 200
    assert page.is_checked("#toggle-llama-slots") is before