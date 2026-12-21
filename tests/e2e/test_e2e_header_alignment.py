"""Header alignment regression: the topbar status cluster (green status dot +
Review/Auto pill) must align with the chat column's right edge.

The chat column (`#messages`) is inset by `.messages` horizontal padding
(14px desktop, 10px at <=900px), while the topbar used its own padding
(12px desktop, 8px at <=900px). The topbar's right edge therefore sat 2px
inside the chat column's right edge. The topbar must use the same horizontal
padding as `.messages` (and as `.composer`) so the cluster's right edge
lines up with the chat content edge. The cluster is not the rightmost
topbar element (icon action buttons sit to its right), so the alignment is
verified via the padding relationship, not a bounding-box comparison.
"""

from __future__ import annotations


def _measure_header_alignment(page):
    return page.evaluate(
        """() => {
          const topbar = document.querySelector('.topbar');
          const cluster = document.getElementById('status-dot')?.closest('.status-cluster');
          const messages = document.getElementById('messages');
          const composer = document.querySelector('.composer');
          if (!topbar || !cluster || !messages) return null;
          const topbarPadRight = parseFloat(getComputedStyle(topbar).paddingRight);
          const messagesPadRight = parseFloat(getComputedStyle(messages).paddingRight);
          const composerPadRight = composer ? parseFloat(getComputedStyle(composer).paddingRight) : null;
          return {
            topbarPadRight,
            messagesPadRight,
            composerPadRight,
            padDelta: Math.abs(topbarPadRight - messagesPadRight),
            composerPadDelta: composerPadRight == null ? null : Math.abs(topbarPadRight - composerPadRight),
          };
        }"""
    )


def test_status_cluster_aligns_with_chat_right_edge(page):
    """Desktop: topbar right padding == chat/messages right padding (within 1px)."""
    page.wait_for_timeout(400)
    m = _measure_header_alignment(page)
    assert m is not None, "topbar/status cluster/messages must be present"
    assert m["padDelta"] <= 1, (
        f"topbar right padding ({m['topbarPadRight']}px) must match the chat "
        f"column right padding ({m['messagesPadRight']}px); delta {m['padDelta']}px"
    )


def test_status_cluster_aligns_with_chat_right_edge_mobile(e2e_env):
    """<=900px viewport: same alignment after the responsive topbar override."""
    import pytest

    pytest.importorskip("playwright.sync_api", reason="playwright not installed")
    from playwright.sync_api import sync_playwright

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=True)
        ctx = browser.new_context(viewport={"width": 800, "height": 700})
        page = ctx.new_page()
        page.goto(e2e_env["base_url"])
        page.wait_for_selector("#login-view:not(.hidden)", timeout=15000)
        page.fill("#login-user", "e2eadmin")
        page.fill("#login-pass", "E2E-Password-123!")
        page.click("#login-form button[type=submit]")
        page.wait_for_function(
            "() => !document.getElementById('app-view').classList.contains('hidden')",
            timeout=10000,
        )
        page.wait_for_timeout(400)
        m = _measure_header_alignment(page)
        assert m is not None, "topbar/status cluster/messages must be present"
        assert m["padDelta"] <= 1, (
            f"mobile topbar right padding ({m['topbarPadRight']}px) must match "
            f"the chat column right padding ({m['messagesPadRight']}px); "
            f"delta {m['padDelta']}px"
        )
        ctx.close()
        browser.close()
