"""Round 5 regression tests for Python helpers (web_search_mcp.py, salvage.py)."""

from __future__ import annotations

import importlib.util
import sqlite3
import tempfile
from pathlib import Path
from unittest.mock import MagicMock, patch

import pytest

REPO = Path(__file__).resolve().parents[1]


def _load_mod(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def test_salvage_cleans_temp_file_on_exception(tmp_path: Path):
    salvage_mod = _load_mod("salvage_r5", REPO / "salvage.py")
    src = tmp_path / "src.db"
    dest = tmp_path / "dest.db"
    con = sqlite3.connect(src)
    con.execute("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT)")
    con.commit()
    con.close()

    with patch.object(salvage_mod, "_table_columns", side_effect=RuntimeError("boom")):
        with pytest.raises(RuntimeError, match="boom"):
            salvage_mod.salvage(str(src), str(dest))

    leftovers = list(tmp_path.glob(".salvage-*.tmp"))
    assert not leftovers, f"salvage leaked temp files on exception: {leftovers}"


def test_web_search_mcp_empty_location_redirect_raises_value_error():
    ws_mod = _load_mod("web_search_mcp_r5", REPO / "web_search_mcp.py")
    mock_resp = MagicMock()
    mock_resp.is_redirect = True
    mock_resp.headers = {"location": "   "}
    mock_resp.status_code = 302
    mock_resp.raise_for_status = MagicMock()  # no-op on 3xx in httpx
    mock_ctx = MagicMock()
    mock_ctx.__enter__.return_value = mock_resp
    mock_ctx.__exit__.return_value = False
    mock_client = MagicMock()
    mock_client.stream.return_value = mock_ctx
    mock_client.__enter__.return_value = mock_client
    mock_client.__exit__.return_value = False

    with (
        patch.object(ws_mod, "resolve_public_target", return_value=("93.184.216.34", "example.com", 443, ws_mod.httpx.URL("https://example.com"))),
        patch.object(ws_mod, "_get_fetch_client", return_value=mock_client),
        patch.object(ws_mod, "ALLOW_LOCAL_FETCH", False),
    ):
        with pytest.raises(ValueError, match="(?i)location"):
            ws_mod.fetch_url("https://example.com", max_chars=1024)
