"""Comprehensive tests for app/strata.py and app/providers.py (>80% line coverage)."""

from __future__ import annotations

import io
import json
import urllib.error
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from app import providers, strata


def _sample_cfg(mode: str = "lms2-proxy") -> dict:
    return {
        "desktop": {"host": "192.168.1.50", "port": 9000, "mac": "AA:BB:CC:DD:EE:FF", "wol_broadcasts": ["255.255.255.255"]},
        "strata": {"api_key": "k1", "fallback_model": "qwen", "load_timeout_seconds": 1},
        "proxy": {"mode": mode, "lms2_proxy_url": "http://127.0.0.1:4001/v1", "lms_proxy_url": "http://127.0.0.1:4000/v1"},
        "provider": {"type": "strata"},
    }


@pytest.mark.asyncio
async def test_strata_http_wol_status_load_unload_and_proxy(monkeypatch: pytest.MonkeyPatch):
    # _http_json_sync 200 JSON + non-JSON + HTTPError + generic exception
    resp_ok = MagicMock(status=200)
    resp_ok.read.return_value = b'{"ok": true}'
    resp_ok.__enter__ = MagicMock(return_value=resp_ok)
    resp_ok.__exit__ = MagicMock(return_value=False)
    with patch("urllib.request.urlopen", return_value=resp_ok):
        code, obj, _ = await strata.http_json("http://x/v1/status", api_key="k", payload={"a": 1})
        assert code == 200 and obj == {"ok": True}

    http_err = urllib.error.HTTPError("http://x", 401, "Unauthorized", {}, io.BytesIO(b'{"err":"nope"}'))
    with patch("urllib.request.urlopen", side_effect=http_err):
        code, obj, _ = strata._http_json_sync("http://x/v1/status")
        assert code == 401 and obj == {"err": "nope"}

    with patch("urllib.request.urlopen", side_effect=OSError("down")):
        code, obj, raw = strata._http_json_sync("http://x/v1/status")
        assert code == 0 and obj is None and "down" in raw

    # tcp_reachable
    sock_cm = MagicMock()
    sock_cm.__enter__ = MagicMock(return_value=sock_cm)
    sock_cm.__exit__ = MagicMock(return_value=False)
    with patch("socket.create_connection", return_value=sock_cm):
        assert await strata.tcp_reachable("http://127.0.0.1:8000") is True
    with patch("socket.create_connection", side_effect=OSError("refused")):
        assert await strata.tcp_reachable("http://127.0.0.1:8000") is False

    # send_wol & invalid MAC
    with pytest.raises(ValueError, match="Invalid MAC"):
        strata.send_wol_sync("bad-mac", ["255.255.255.255"])

    udp_sock = MagicMock()
    udp_sock.__enter__ = MagicMock(return_value=udp_sock)
    udp_sock.__exit__ = MagicMock(return_value=False)
    with (
        patch("socket.socket", return_value=udp_sock),
        patch("shutil.which", return_value="/usr/bin/wakeonlan"),
        patch("subprocess.run"),
    ):
        wol_res = await strata.send_wol(_sample_cfg())
        assert "wakeonlan-cli" in wol_res["sent_to"]

    # get_full_status
    with (
        patch("app.strata.http_json", new_callable=AsyncMock, return_value=(200, {"engine": "llama", "model": "m1", "loaded": True, "context": {"native": 32768}, "machine": {"gpu": "3090"}}, "")),
        patch("app.strata.tcp_reachable", new_callable=AsyncMock, return_value=True),
    ):
        st = await strata.get_full_status(_sample_cfg())
        assert st["desktop_reachable"] is True and st["loaded"] is True and st["gpu"] == "3090"

    # get_live_context: status last_timings + slots occupancy
    async def _fake_http(url, **kw):
        if url.endswith("/v1/status"):
            return 200, {"context": {"native": 262144}, "last_timings": {"cache_n": 44000, "prompt_n": 1123, "predicted_n": 77}}, ""
        if url.endswith("/slots"):
            return 200, [{"id": 0, "n_ctx": 262144, "is_processing": False, "n_prompt_tokens": 45123}], ""
        return 0, None, "unreachable"

    from app import cache as _strata_cache
    _strata_cache.cache_delete("strata_live_ctx|")
    with patch("app.strata.http_json", side_effect=_fake_http):
        live = await strata.get_live_context(_sample_cfg())
        assert live == {"context_native": 262144, "context_used": 45123, "cache_n": 44000, "prompt_n": 1123, "completion_tokens": 77}

    # get_live_context: slots-only (status down) -> n_ctx fallback, no occupancy
    async def _slots_only(url, **kw):
        if url.endswith("/v1/status"):
            return 500, None, "err"
        return 200, [{"n_ctx": 65536, "n_prompt_tokens": 0}], ""

    _strata_cache.cache_delete("strata_live_ctx|")
    with patch("app.strata.http_json", side_effect=_slots_only):
        live = await strata.get_live_context(_sample_cfg())
        assert live["context_native"] == 65536 and live["context_used"] is None

    # get_live_context: engine unreachable -> all None, no raise
    _strata_cache.cache_delete("strata_live_ctx|")
    with patch("app.strata.http_json", new_callable=AsyncMock, return_value=(0, None, "down")):
        live = await strata.get_live_context(_sample_cfg())
        assert live["context_used"] is None and live["context_native"] is None

    # ensure_loaded: 401, already loaded, load POST
    with patch("app.strata.http_json", new_callable=AsyncMock, return_value=(401, None, "denied")):
        with pytest.raises(RuntimeError, match="rejected API key"):
            await strata.ensure_loaded(_sample_cfg())

    with patch("app.strata.http_json", new_callable=AsyncMock, side_effect=[
        (200, {"loaded": False}, ""),
        (200, {"loaded": True}, ""),
    ]):
        res = await strata.ensure_loaded(_sample_cfg())
        assert res["loaded"] is True

    # unload_model
    with patch("app.strata.http_json", new_callable=AsyncMock, return_value=(200, {"unloaded": True}, "")):
        ul = await strata.unload_model(_sample_cfg())
        assert ul["ok"] is True

    # resolve_proxy_url modes
    assert (await strata.resolve_proxy_url(_sample_cfg("direct")))[1] == "direct"
    with patch("app.strata.tcp_reachable", new_callable=AsyncMock, side_effect=[False, True]):
        assert (await strata.resolve_proxy_url(_sample_cfg("lms-proxy")))[1] == "lms2-proxy"
    with patch("app.strata.tcp_reachable", new_callable=AsyncMock, return_value=False):
        with pytest.raises(RuntimeError, match="Proxies unreachable"):
            await strata.resolve_proxy_url(_sample_cfg("lms2-proxy"))


@pytest.mark.asyncio
async def test_providers_branches_and_gemini_strata():
    assert providers.normalize_v1_base_url("http://localhost:8080/") == "http://localhost:8080"
    assert providers.normalize_v1_base_url("http://localhost:8080/v1/") == "http://localhost:8080/v1"
    assert providers._build_headers("k1", {"X-Custom": "1"})["Authorization"] == "Bearer k1"

    # Gemini list + unified status
    g_list = await providers.list_provider_models(provider_type="gemini", base_url="", api_key="gk")
    assert g_list["ok"] is True and g_list["context_native"] == 1000000
    g_st = await providers.get_unified_status({"provider": {"type": "gemini", "api_key": "gk", "model": "auto"}})
    assert g_st["provider_type"] == "gemini" and g_st["loaded"] is True

    # Strata delegation in get_unified_status
    with patch("app.strata.get_full_status", new_callable=AsyncMock, return_value={"desktop_reachable": True}):
        s_st = await providers.get_unified_status(_sample_cfg())
        assert s_st["provider_type"] == "strata" and s_st["supports_wol"] is True

    # llama_cpp: /models 401 -> auth_error; then /props + /health fallback
    r401 = MagicMock(status_code=401, text="denied")
    mock_c1 = AsyncMock()
    mock_c1.__aenter__.return_value = mock_c1
    mock_c1.__aexit__.return_value = False
    mock_c1.get.return_value = r401
    with patch("app.providers.httpx.AsyncClient", return_value=mock_c1):
        res_auth = await providers.list_provider_models(provider_type="llama_cpp", base_url="http://127.0.0.1:8080/v1")
        assert res_auth["auth_error"] is True

    r_models_500 = MagicMock(status_code=500, text="err")
    r_props = MagicMock(status_code=200)
    r_props.json.return_value = {"default_generation_settings": {"n_ctx": 65536}, "model_alias": "qwen3-coder"}
    r_health = MagicMock(status_code=200)
    mock_c2 = AsyncMock()
    mock_c2.__aenter__.return_value = mock_c2
    mock_c2.__aexit__.return_value = False
    mock_c2.get.side_effect = [r_models_500, r_props, r_health]
    with patch("app.providers.httpx.AsyncClient", return_value=mock_c2):
        res_llama = await providers.list_provider_models(provider_type="llama_cpp", base_url="http://127.0.0.1:8080/v1")
        assert res_llama["context_native"] == 65536 and "qwen3-coder" in res_llama["models"]

    # ollama /api/tags fallback when /v1/models returns 404
    r404 = MagicMock(status_code=404, text="not found")
    r_tags = MagicMock(status_code=200)
    r_tags.json.return_value = {"models": [{"name": "mistral:7b"}]}
    mock_c3 = AsyncMock()
    mock_c3.__aenter__.return_value = mock_c3
    mock_c3.__aexit__.return_value = False
    mock_c3.get.side_effect = [r404, r_tags]
    with patch("app.providers.httpx.AsyncClient", return_value=mock_c3):
        res_oll = await providers.list_provider_models(provider_type="ollama", base_url="http://127.0.0.1:11434/v1")
        assert res_oll["ok"] is True and "mistral:7b" in res_oll["models"]
