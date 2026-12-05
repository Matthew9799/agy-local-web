"""Edge-case tests pushing cache, push, providers and strata toward 100% line coverage."""

from __future__ import annotations

import asyncio
import io
import sys
import urllib.error
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from app import cache, providers, push, strata


def _cfg(**proxy) -> dict:
    return {
        "provider": {"type": "strata", "api_key": "", "model": "auto"},
        "desktop": {"host": "10.0.0.5", "port": 9100, "mac": "aa:bb:cc:dd:ee:ff", "wol_broadcasts": ["255.255.255.255"]},
        "strata": {"api_key": "sk", "fallback_model": "fb", "load_timeout_seconds": 0.05},
        "proxy": {"lms2_proxy_url": "http://127.0.0.1:1", "lms_proxy_url": "http://127.0.0.1:2", **proxy},
    }


# ------------------------------------------------------------------ cache
def test_cache_redis_ping_failure_falls_back_to_memory(monkeypatch):
    class BadRedis:
        @staticmethod
        def from_url(*a, **kw):
            client = MagicMock()
            client.ping.side_effect = ConnectionError("no redis")
            return client

    monkeypatch.setitem(sys.modules, "redis", SimpleNamespace(Redis=BadRedis))
    monkeypatch.setenv("REDIS_URL", "redis://127.0.0.1:1/0")
    monkeypatch.setattr(cache, "_REDIS_INIT", False)
    monkeypatch.setattr(cache, "_REDIS_CLIENT", None)
    assert cache._get_redis() is None
    # Second call short-circuits on the init flag
    assert cache._get_redis() is None
    cache.cache_set("edge:key", {"v": 1}, ttl_seconds=30)
    assert cache.cache_get("edge:key") == {"v": 1}


# ------------------------------------------------------------------ push
@pytest.mark.asyncio
async def test_send_push_wraps_unexpected_exceptions(monkeypatch):
    def boom(*a, **kw):
        raise RuntimeError("vapid exploded")

    monkeypatch.setattr(push, "_send_all_sync", boom)
    res = await push.send_push("t", "b")
    assert res == {"sent": 0, "failed": 1, "pruned": 0, "error": "vapid exploded"}


def test_fire_and_forget_push_without_running_loop_is_silent():
    # No running event loop -> asyncio.create_task raises RuntimeError which must be swallowed
    push.fire_and_forget_push("title", "body")


# ------------------------------------------------------------------ providers
def _client_with(*responses):
    c = AsyncMock()
    c.__aenter__.return_value = c
    c.__aexit__.return_value = False
    c.get.side_effect = list(responses)
    return c


def test_providers_url_helpers(monkeypatch):
    monkeypatch.setenv("PORT", "9999")
    assert providers.get_internal_proxy_base_url().startswith("http://127.0.0.1:9999/internal/llm/")
    assert providers.normalize_v1_base_url("") == ""
    assert providers.normalize_v1_base_url("  ") == ""
    assert providers.normalize_v1_base_url("host:8080/v1/") == "http://host:8080/v1"
    assert providers._root_from_v1("http://h:1/v1") == "http://h:1"
    assert providers._root_from_v1("http://h:1/api") == "http://h:1/api"
    hdrs = providers._build_headers(None, {"": "skip", "X-None": None, "X-Ok": 5})
    assert "Authorization" not in hdrs and hdrs["X-Ok"] == "5" and "X-None" not in hdrs


def test_get_provider_upstream_variants():
    up = providers.get_provider_upstream({"provider": {"type": "nonsense", "base_url": "h:1/v1", "extra_headers": "bad"}})
    assert up["type"] == "openai_compat" and up["base_url"] == "http://h:1/v1" and up["extra_headers"] == {}
    up2 = providers.get_provider_upstream({**_cfg(direct_url="http://direct:1/v1"), "provider": {"type": "strata"}})
    assert up2["base_url"] == "http://direct:1/v1" and up2["api_key"] == "sk"
    up3 = providers.get_provider_upstream({})
    assert up3["type"] == "llama_cpp"


@pytest.mark.asyncio
async def test_list_models_requires_base_url_and_gemini_without_key():
    res = await providers.list_provider_models(provider_type="ollama", base_url="")
    assert res["ok"] is False and res["error"] == "Base URL is required."
    g = await providers.list_provider_models(provider_type="gemini", base_url="", api_key="")
    assert g["ok"] is False and "GEMINI_API_KEY" in g["error"]


@pytest.mark.asyncio
async def test_list_models_openai_list_payload_with_context_meta():
    r = MagicMock(status_code=200)
    r.json.return_value = [
        {"id": "m1", "meta": {"n_ctx_train": 131072}},
        {"model": "m1"},  # duplicate ignored
        {"name": "m2", "context_length": 4096},
        "not-a-dict",
    ]
    with patch("app.providers.httpx.AsyncClient", return_value=_client_with(r)):
        res = await providers.list_provider_models(provider_type="openai_compat", base_url="http://h:1/v1", api_key="k")
    assert res["ok"] is True and res["models"] == ["m1", "m2"] and res["context_native"] == 131072


@pytest.mark.asyncio
async def test_list_models_llama_props_sets_status_when_models_request_raises():
    r_props = MagicMock(status_code=200)
    r_props.json.return_value = {"n_ctx": 8192, "model_path": "/models/q.gguf"}
    c = _client_with(ConnectionError("refused"), r_props)
    with patch("app.providers.httpx.AsyncClient", return_value=c):
        res = await providers.list_provider_models(provider_type="llama_cpp", base_url="http://h:1/v1")
    assert res["ok"] is True and res["context_native"] == 8192 and "/models/q.gguf" in res["models"]


@pytest.mark.asyncio
async def test_list_models_llama_health_fallback_and_exceptions():
    # /models 500, /props raises, /health 200 -> ok with no models
    c = _client_with(MagicMock(status_code=500, text="boom"), RuntimeError("props down"), MagicMock(status_code=200))
    with patch("app.providers.httpx.AsyncClient", return_value=c):
        res = await providers.list_provider_models(provider_type="llama_cpp", base_url="http://h:1/v1")
    assert res["ok"] is True and res["models"] == []

    # /models 500, /props 404, /health raises -> not ok
    c2 = _client_with(MagicMock(status_code=500, text="boom"), MagicMock(status_code=404), RuntimeError("health down"))
    with patch("app.providers.httpx.AsyncClient", return_value=c2):
        res2 = await providers.list_provider_models(provider_type="llama_cpp", base_url="http://h:1/v1")
    assert res2["ok"] is False


@pytest.mark.asyncio
async def test_list_models_ollama_tags_exception_and_non_200():
    c = _client_with(MagicMock(status_code=404, text="nf"), RuntimeError("tags down"))
    with patch("app.providers.httpx.AsyncClient", return_value=c):
        res = await providers.list_provider_models(provider_type="ollama", base_url="http://h:11434/v1")
    assert res["ok"] is False and res["models"] == []

    r_tags = MagicMock(status_code=200)
    r_tags.json.return_value = {"models": [{"model": "llama3"}, {"name": "llama3"}, {}]}
    c2 = _client_with(MagicMock(status_code=404, text="nf"), r_tags)
    with patch("app.providers.httpx.AsyncClient", return_value=c2):
        res2 = await providers.list_provider_models(provider_type="ollama", base_url="http://h:11434/v1")
    assert res2["models"] == ["llama3"]


@pytest.mark.asyncio
async def test_unified_status_detects_model_from_probe():
    with patch(
        "app.providers.list_provider_models",
        new_callable=AsyncMock,
        return_value={"ok": True, "models": ["detected-1"], "context_native": 2048, "latency_ms": 3, "error": None, "auth_error": False, "http_status": 200, "engine": "x"},
    ):
        st = await providers.get_unified_status({"provider": {"type": "ollama", "base_url": "http://h:11434/v1", "model": "auto"}})
    assert st["model"] == "detected-1" and st["desktop_reachable"] is True


# ------------------------------------------------------------------ strata
class _Resp(io.BytesIO):
    def __init__(self, body: bytes, status: int = 200):
        super().__init__(body)
        self.status = status

    def __enter__(self):
        return self

    def __exit__(self, *a):
        return False


def test_http_json_sync_non_json_and_http_errors(monkeypatch):
    monkeypatch.setattr(strata.urllib.request, "urlopen", lambda req, timeout: _Resp(b"plain text"))
    code, obj, raw = strata._http_json_sync("http://h/x", api_key="k", payload={"a": 1}, method="POST")
    assert code == 200 and obj is None and raw == "plain text"

    def raise_http(req, timeout):
        raise urllib.error.HTTPError("http://h/x", 502, "bad gw", {}, io.BytesIO(b"<html>bad</html>"))

    monkeypatch.setattr(strata.urllib.request, "urlopen", raise_http)
    code, obj, raw = strata._http_json_sync("http://h/x")
    assert code == 502 and obj is None and "bad" in raw

    def raise_http_json(req, timeout):
        raise urllib.error.HTTPError("http://h/x", 401, "nope", {}, io.BytesIO(b'{"error": "auth"}'))

    monkeypatch.setattr(strata.urllib.request, "urlopen", raise_http_json)
    code, obj, _ = strata._http_json_sync("http://h/x")
    assert code == 401 and obj == {"error": "auth"}

    def raise_http_nofp(req, timeout):
        raise urllib.error.HTTPError("http://h/x", 500, "nofp", {}, None)

    monkeypatch.setattr(strata.urllib.request, "urlopen", raise_http_nofp)
    code, obj, raw = strata._http_json_sync("http://h/x")
    assert code == 500 and obj is None

    def raise_generic(req, timeout):
        raise OSError("unreachable")

    monkeypatch.setattr(strata.urllib.request, "urlopen", raise_generic)
    assert strata._http_json_sync("http://h/x") == (0, None, "unreachable")


def test_send_wol_sync_errors_and_cli_failure(monkeypatch):
    with pytest.raises(ValueError):
        strata.send_wol_sync("zz:zz", ["255.255.255.255"])

    class FakeSock:
        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

        def setsockopt(self, *a):
            pass

        def sendto(self, pkt, addr):
            if addr[0] == "bad":
                raise OSError("network unreachable")

    monkeypatch.setattr(strata.socket, "socket", lambda *a, **kw: FakeSock())
    monkeypatch.setattr(strata.shutil, "which", lambda name: "/usr/bin/wakeonlan")

    def bad_run(*a, **kw):
        raise strata.subprocess.TimeoutExpired("wakeonlan", 5)

    monkeypatch.setattr(strata.subprocess, "run", bad_run)
    res = strata.send_wol_sync("aa-bb-cc-dd-ee-ff", ["good", "bad"])
    assert res["sent_to"] == ["good:9"]
    assert any("bad:" in e for e in res["errors"]) and any("wakeonlan-cli" in e for e in res["errors"])

    monkeypatch.setattr(strata.subprocess, "run", lambda *a, **kw: None)
    res2 = strata.send_wol_sync("aabbccddeeff", ["good"])
    assert "wakeonlan-cli" in res2["sent_to"]


def test_tcp_reachable_sync_default_ports(monkeypatch):
    seen = []

    class Conn:
        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

    def fake_conn(addr, timeout):
        seen.append(addr)
        if addr[1] == 443:
            raise OSError("closed")
        return Conn()

    monkeypatch.setattr(strata.socket, "create_connection", fake_conn)
    assert strata._tcp_reachable_sync("http://example") is True
    assert strata._tcp_reachable_sync("https://example") is False
    assert seen == [("example", 80), ("example", 443)]


@pytest.mark.asyncio
async def test_get_full_status_non_dict_payload(monkeypatch):
    monkeypatch.setattr(strata, "http_json", AsyncMock(return_value=(500, None, "server error")))
    monkeypatch.setattr(strata, "tcp_reachable", AsyncMock(return_value=False))
    st = await strata.get_full_status(_cfg())
    assert st["desktop_reachable"] is False and st["model"] == "fb" and st["loaded"] is False and st["error"] == "server error"


@pytest.mark.asyncio
async def test_ensure_loaded_branches(monkeypatch):
    cfg = _cfg()
    monkeypatch.setattr(strata, "http_json", AsyncMock(return_value=(503, None, "down")))
    with pytest.raises(RuntimeError, match="unreachable"):
        await strata.ensure_loaded(cfg)

    monkeypatch.setattr(strata, "http_json", AsyncMock(return_value=(403, None, "")))
    with pytest.raises(RuntimeError, match="rejected"):
        await strata.ensure_loaded(cfg)

    monkeypatch.setattr(strata, "http_json", AsyncMock(return_value=(200, {"loaded": True, "model": "q"}, "")))
    assert (await strata.ensure_loaded(cfg))["model"] == "q"

    # Load POST does not confirm -> poll status until loaded
    seq = [(200, {"loaded": False}, ""), (202, None, "accepted"), (200, {"loaded": False}, ""), (200, {"loaded": True, "model": "polled"}, "")]
    monkeypatch.setattr(strata, "http_json", AsyncMock(side_effect=seq))
    monkeypatch.setattr(strata.asyncio, "sleep", AsyncMock())
    cfg_long = _cfg()
    cfg_long["strata"]["load_timeout_seconds"] = 60
    assert (await strata.ensure_loaded(cfg_long))["model"] == "polled"

    # Never loads -> TimeoutError
    cfg_short = _cfg()
    cfg_short["strata"]["load_timeout_seconds"] = 0
    monkeypatch.setattr(strata, "http_json", AsyncMock(side_effect=[(200, {"loaded": False}, ""), (500, None, "fail")]))
    with pytest.raises(TimeoutError):
        await strata.ensure_loaded(cfg_short)


@pytest.mark.asyncio
async def test_resolve_proxy_url_all_modes(monkeypatch):
    cfg = _cfg()

    async def reach(results):
        it = iter(results)

        async def _r(url, timeout=1.5):
            return next(it)

        return _r

    monkeypatch.setattr(strata, "tcp_reachable", await reach([True]))
    assert await strata.resolve_proxy_url(cfg, "lms-proxy") == (cfg["proxy"]["lms_proxy_url"], "lms-proxy")
    monkeypatch.setattr(strata, "tcp_reachable", await reach([False, True]))
    assert await strata.resolve_proxy_url(cfg, "lms-proxy") == (cfg["proxy"]["lms2_proxy_url"], "lms2-proxy")
    monkeypatch.setattr(strata, "tcp_reachable", await reach([False, False]))
    with pytest.raises(RuntimeError):
        await strata.resolve_proxy_url(cfg, "lms-proxy")
    monkeypatch.setattr(strata, "tcp_reachable", await reach([True]))
    assert (await strata.resolve_proxy_url(cfg))[1] == "lms2-proxy"
    monkeypatch.setattr(strata, "tcp_reachable", await reach([False, True]))
    assert (await strata.resolve_proxy_url(cfg))[1] == "lms-proxy"
    monkeypatch.setattr(strata, "tcp_reachable", await reach([False, False]))
    with pytest.raises(RuntimeError):
        await strata.resolve_proxy_url(cfg)
    assert await strata.resolve_proxy_url(cfg, "direct") == ("http://10.0.0.5:9100/v1", "direct")


@pytest.mark.asyncio
async def test_probe_caches_hit_and_wol_clears(monkeypatch):
    """Cached strata probes must serve repeats from cache and WOL must clear."""
    from app import cache as _cache

    _cache.cache_delete("strata_probe:")
    _cache.cache_delete("strata_live_ctx|")
    cfg = _cfg()
    calls = {"full": 0, "loaded": 0, "proxy": 0, "live": 0}

    async def fake_full(c):
        calls["full"] += 1
        return {"desktop_reachable": True, "loaded": True, "model": "q", "context_native": 32768}

    async def fake_loaded(c):
        calls["loaded"] += 1
        return {"loaded": True, "model": "q"}

    async def fake_proxy(c, preferred_mode=None):
        calls["proxy"] += 1
        return ("http://10.0.0.5:9100/v1", "direct")

    async def fake_http(url, **kw):
        calls["live"] += 1
        if url.endswith("/v1/status"):
            return (200, {"context": {"native": 32768}, "last_timings": {"cache_n": 10}}, "")
        return (200, [{"n_prompt_tokens": 123, "n_ctx": 32768}], "")

    monkeypatch.setattr(strata, "get_full_status", fake_full)
    monkeypatch.setattr(strata, "ensure_loaded", fake_loaded)
    monkeypatch.setattr(strata, "resolve_proxy_url", fake_proxy)
    monkeypatch.setattr(strata, "http_json", fake_http)
    monkeypatch.setattr(strata.asyncio, "to_thread", lambda fn, *a, **kw: asyncio.sleep(0, result=fn(*a, **kw)))

    for _ in range(3):
        assert (await strata.get_full_status_cached(cfg))["model"] == "q"
        assert (await strata.ensure_loaded_cached(cfg))["model"] == "q"
        assert (await strata.resolve_proxy_url_cached(cfg))[1] == "direct"
    assert calls == {"full": 1, "loaded": 1, "proxy": 1, "live": 0}

    live1 = await strata.get_live_context(cfg)
    live2 = await strata.get_live_context(cfg)
    assert live1["context_used"] == 123 and live2["context_used"] == 123
    assert calls["live"] == 2  # one probe + one cached (2 http calls first time)

    # WOL clears probe caches -> next cached call re-probes
    monkeypatch.setattr(strata, "send_wol_sync", lambda mac, bc: {"sent_to": [], "errors": []})
    await strata.send_wol(cfg)
    await strata.get_full_status_cached(cfg)
    assert calls["full"] == 2
