"""UI contract, syntax, CSS layout, and banner-stacking tests for app/static/*."""

from __future__ import annotations

import re
import subprocess
from pathlib import Path

STATIC_DIR = Path(__file__).resolve().parents[1] / "app" / "static"

CSS_MODULES = (
    "tokens.css",
    "primitives.css",
    "layout.css",
    "chat.css",
    "markdown.css",
    "activity.css",
    "composer.css",
    "drawer.css",
    "modals.css",
    "responsive.css",
)

JS_MODULES = (
    "core.js",
    "contracts.js",
    "markdown.js",
    "auth.js",
    "context-pill.js",
    "models.js",
    "conversations.js",
    "attachments.js",
    "tools-ui.js",
    "messages.js",
    "approval-dock.js",
    "streaming.js",
    "composer.js",
    "drawers.js",
    "subagents.js",
    "workflows.js",
    "settings.js",
)


def _read_all_css() -> str:
    return "\n".join((STATIC_DIR / "css" / name).read_text(encoding="utf-8") for name in CSS_MODULES)


def _read_all_js() -> str:
    parts = [(STATIC_DIR / "js" / name).read_text(encoding="utf-8") for name in JS_MODULES]
    parts.append((STATIC_DIR / "app.js").read_text(encoding="utf-8"))
    return "\n".join(parts)


def test_ui_html_has_required_auth_chat_and_banner_elements():
    html = (STATIC_DIR / "index.html").read_text(encoding="utf-8")
    for elem_id in (
        'id="login-view"',
        'id="login-form"',
        'id="messages"',
        'id="composer"',
    ):
        assert elem_id in html, f"Missing {elem_id} in index.html"


def test_ui_css_aligns_banner_widths_and_prevents_text_overflow():
    css = _read_all_css()
    assert ".compaction-banner" in css
    # Compaction banner width matches chat column (860px) and compaction text wraps cleanly
    assert re.search(r"\.compaction-banner\s*\{[^}]*860px", css, re.DOTALL)
    # The persistent stream/thinking banner above the composer was removed.
    assert ".stream-banner {" not in css
    assert ".stream-thought-peek" not in css


def test_ui_js_prevents_banner_collision_on_compaction():
    js = _read_all_js()
    assert "function startCompactionProgress(" in js
    assert "function stopCompactionProgress(" in js
    # The persistent stream banner is gone; compaction no longer toggles it.
    assert "streamBanner" not in js
    assert "stream-banner" not in js


def test_ui_javascript_files_pass_node_syntax_check():
    import shutil

    import pytest

    if shutil.which("node") is None:
        pytest.skip("node not installed; skipping JS syntax check")
    js_paths = [*(STATIC_DIR / "js" / name for name in JS_MODULES), STATIC_DIR / "app.js", STATIC_DIR / "sw.js"]
    for p in js_paths:
        res = subprocess.run(
            ["node", "--check", str(p)],
            capture_output=True,
            text=True,
            check=False,
        )
        assert res.returncode == 0, f"{p.name} syntax error: {res.stderr}"


def test_ui_css_has_antigravity_style_scrollbars():
    """Regression: app-wide scrollbar styling matches Antigravity sidebar behavior (thin, rounded, palette-matched)."""
    css = _read_all_css()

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
    assert "rgba(255, 255, 255, 0.12)" in css or "rgba(255,255,255,0.12)" in css
    assert "rgba(96, 165, 250, 0.4)" in css or "rgba(96,165,250,0.4)" in css

    # Explicit .conv-list and .messages rules for clarity
    assert ".conv-list" in css
    assert ".messages" in css

    # Intentional hiding of scrollbars in tab bars (.settings-tabs, .drawer-tabs)
    assert ".settings-tabs" in css and "scrollbar-width: none" in css
    assert ".drawer-tabs" in css and "display: none" in css


def test_ui_checkboxes_are_custom_themed():
    """v5.5.4: app-wide custom checkbox styling must exist in primitives.css."""
    prim = (STATIC_DIR / "css" / "primitives.css").read_text(encoding="utf-8")
    assert 'input[type="checkbox"]' in prim
    assert "appearance: none" in prim
    assert "linear-gradient(135deg, var(--accent-strong), var(--indigo))" in prim
    assert ":checked::after" in prim, "checked state must draw a checkmark"
    assert ":focus-visible" in prim, "focus ring must remain for keyboard users"


def test_ui_assets_cache_version_bumped_to_100():
    """Verify modular CSS/JS assets use v=100 in both index.html and sw.js.

    Review fix v5.5.9 (P2-7): this lockstep test now also pins the SW cache
    key and the intentionally-divergent `manifest.json?v=23` so a version
    drift in either direction fails CI instead of shipping a split-brain cache.
    """
    html = (STATIC_DIR / "index.html").read_text(encoding="utf-8")
    sw_js = (STATIC_DIR / "sw.js").read_text(encoding="utf-8")

    assert 'const CACHE = "agy-local-v100"' in sw_js
    assert not (STATIC_DIR / "styles.css").exists()

    for css_name in CSS_MODULES:
        asset = f"/static/css/{css_name}?v=100"
        assert f'href="{asset}"' in html, f"Missing {asset} in index.html"
        assert f'"{asset}"' in sw_js, f"Missing {asset} in sw.js"

    for js_name in JS_MODULES:
        asset = f"/static/js/{js_name}?v=100"
        assert f'src="{asset}"' in html, f"Missing {asset} in index.html"
        assert f'"{asset}"' in sw_js, f"Missing {asset} in sw.js"

    assert 'src="/static/vendor/purify.min.js"' in html
    assert '"/static/vendor/purify.min.js"' in sw_js
    assert 'src="/static/app.js?v=100"' in html
    assert '"/static/app.js?v=100"' in sw_js
    # manifest.json keeps its own version line by design — pin it so drift is caught.
    assert "manifest.json?v=23" in html
    assert '"/static/manifest.json?v=23"' in sw_js
