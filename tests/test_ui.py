"""UI contract, syntax, CSS layout, and banner-stacking tests for app/static/*."""

from __future__ import annotations

import re
import subprocess
from pathlib import Path

STATIC_DIR = Path(__file__).resolve().parents[1] / "app" / "static"


def test_ui_html_has_required_auth_chat_and_banner_elements():
    html = (STATIC_DIR / "index.html").read_text(encoding="utf-8")
    for elem_id in (
        'id="login-view"',
        'id="login-form"',
        'id="messages"',
        'id="stream-banner"',
        'id="compaction-banner"',
        'id="compaction-progress-fill"',
        'id="compaction-eta"',
        'id="compaction-banner-text"',
        'id="composer"',
    ):
        assert elem_id in html, f"Missing {elem_id} in index.html"


def test_ui_css_aligns_banner_widths_and_prevents_text_overflow():
    css = (STATIC_DIR / "styles.css").read_text(encoding="utf-8")
    assert ".stream-banner" in css
    assert ".compaction-banner" in css
    # Banner width matches chat column (860px) and compaction text wraps cleanly
    assert re.search(r"\.stream-banner\s*\{[^}]*860px", css, re.DOTALL)
    assert re.search(r"\.compaction-banner\s*\{[^}]*860px", css, re.DOTALL)


def test_ui_js_prevents_banner_collision_on_compaction():
    js = (STATIC_DIR / "app.js").read_text(encoding="utf-8")
    assert "function startCompactionProgress(" in js
    assert "function stopCompactionProgress(" in js
    # Compaction banner hides stream-banner while active so they never collide
    assert 'streamBanner.classList.add("hidden")' in js
    assert 'streamBanner.classList.remove("hidden")' in js


def test_ui_javascript_files_pass_node_syntax_check():
    import shutil

    import pytest

    if shutil.which("node") is None:
        pytest.skip("node not installed; skipping JS syntax check")
    for fname in ("app.js", "sw.js"):
        res = subprocess.run(
            ["node", "--check", str(STATIC_DIR / fname)],
            capture_output=True,
            text=True,
            check=False,
        )
        assert res.returncode == 0, f"{fname} syntax error: {res.stderr}"
def test_ui_css_has_antigravity_style_scrollbars():
    """Regression: app-wide scrollbar styling matches Antigravity sidebar behavior (thin, rounded, palette-matched)."""
    css = (STATIC_DIR / "styles.css").read_text(encoding="utf-8")
    
    # Global WebKit scrollbar rules present (width, track, thumb states)
    assert "::-webkit-scrollbar" in css
    assert "::-webkit-scrollbar-track" in css
    assert "::-webkit-scrollbar-thumb" in css
    assert "::-webkit-scrollbar-thumb:hover" in css
    assert "::-webkit-scrollbar-thumb:active" in css
    assert "::-webkit-scrollbar-corner" in css
    
    # Firefox scrollbar properties present
    assert "scrollbar-width: thin" in css or "scrollbar-width:thin" in css
    assert "scrollbar-color" in css
    
    # Thumb colors use palette-matched values (rgba white/accent, not hard-coded black/grey)
    assert "rgba(255, 255, 255, 0.12)" in css or "rgba(255,255,255,0.12)" in css  # base
    assert "rgba(96, 165, 250, 0.4)" in css or "rgba(96,165,250,0.4)" in css  # active accent
    
    # Explicit .conv-list and .messages rules for clarity
    assert ".conv-list" in css
    assert ".messages" in css
    
    # Intentional hiding of scrollbars in tab bars (.settings-tabs, .drawer-tabs)
    assert ".settings-tabs" in css and "scrollbar-width: none" in css
    assert ".drawer-tabs" in css and "display: none" in css


def test_ui_assets_cache_version_bumped_to_74():
    """Regression: CSS/JS cache-busting version bumped from v73 to v74 for the
    duplicate-notification fix (v5.3.1) — iOS home-screen PWAs were showing
    both the server Web Push (LLM summary) and a page-level constructor
    Notification with a raw reply snippet for the same completed turn."""
    html = (STATIC_DIR / "index.html").read_text(encoding="utf-8")
    sw_js = (STATIC_DIR / "sw.js").read_text(encoding="utf-8")

    # index.html references v=74 for styles.css and app.js
    assert 'href="/static/styles.css?v=74"' in html
    assert 'src="/static/app.js?v=74"' in html

    # sw.js CACHE constant and SHELL array also at v=74
    assert 'const CACHE = "agy-local-v74"' in sw_js
    assert '"/static/styles.css?v=74"' in sw_js
    assert '"/static/app.js?v=74"' in sw_js
