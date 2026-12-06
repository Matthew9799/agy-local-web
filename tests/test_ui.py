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
