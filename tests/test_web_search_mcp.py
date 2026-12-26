"""Offline unit & security-invariant tests for web_search_mcp.py."""

from __future__ import annotations

import ipaddress
import sys
import types
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

# CI runner venv omits the optional `mcp` server dependency; stub FastMCP so
# pure offline security/sanitization helpers in web_search_mcp.py stay testable.
try:
    import mcp.server.fastmcp  # noqa: F401
except ModuleNotFoundError:
    _mcp = types.ModuleType("mcp")
    _mcp_srv = types.ModuleType("mcp.server")
    _mcp_fast = types.ModuleType("mcp.server.fastmcp")

    class _StubFastMCP:
        def __init__(self, *args, **kwargs):
            pass

        def tool(self, *args, **kwargs):
            return lambda fn: fn

    _mcp_fast.FastMCP = _StubFastMCP
    sys.modules.setdefault("mcp", _mcp)
    sys.modules.setdefault("mcp.server", _mcp_srv)
    sys.modules.setdefault("mcp.server.fastmcp", _mcp_fast)

import web_search_mcp as wsm  # noqa: E402


def test_envelope_marks_untrusted_and_compact_shape():
    env = wsm.envelope("web_search", "ok", data={"items": []}, untrusted=True)
    assert env["tool"] == "web_search"
    assert env["status"] == "ok"
    assert env["untrusted"] is True
    assert env["data"] == {"items": []}


def test_sanitize_strips_control_chars_and_truncates():
    raw = "hello\x00\x07\x1bworld " + ("x" * 100)
    out = wsm.sanitize(raw, limit=25)
    assert "\x00" not in out
    assert "\x07" not in out
    assert "\x1b" not in out
    assert len(out) <= 40


def test_sanitize_url_blocks_dangerous_schemes_and_defangs():
    assert wsm.sanitize_url("javascript:alert(1)") == ""
    assert wsm.sanitize_url("file:///etc/passwd") == ""
    good = wsm.sanitize_url("https://example.com/a?b=1")
    assert "example.com" in good
    assert good.startswith("hxxps://") or good.startswith("https://")


def test_ip_is_public_blocks_private_loopback_metadata():
    for addr in ("127.0.0.1", "10.0.0.1", "192.168.1.5", "172.16.0.1", "169.254.169.254", "::1"):
        assert not wsm._ip_is_public(ipaddress.ip_address(addr)), f"{addr} must be blocked"
    assert wsm._ip_is_public(ipaddress.ip_address("93.184.216.34"))


def test_html_to_text_strips_script_and_style():
    html = "<html><head><style>body{color:red}</style></head><body><script>alert(1)</script><p>Safe text</p></body></html>"
    text = wsm.html_to_text(html, limit=200)
    assert "Safe text" in text
    assert "alert(1)" not in text
    assert "color:red" not in text


def test_clamp_int_handles_bounds_and_bad_input():
    assert wsm._clamp_int("not-an-int", 10, 1, 20) == 10
    assert wsm._clamp_int(-5, 10, 1, 20) == 1
    assert wsm._clamp_int(99, 10, 1, 20) == 20
    assert wsm._clamp_int(7, 10, 1, 20) == 7


def test_fetch_url_blocks_loopback_without_network():
    with pytest.raises(ValueError, match="non-public host"):
        wsm.fetch_url("http://127.0.0.1:8080/secret")
    env = wsm.web_fetch("http://127.0.0.1:8080/secret", backend="searxng")
    assert env["status"] == "refused"
    assert not env.get("untrusted")
