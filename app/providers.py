"""Multi-provider LLM engine discovery, health checks, and upstream resolution."""

from __future__ import annotations

import asyncio
import os
import secrets
import time
import urllib.parse
from typing import Any

import httpx

from . import cache, strata
from .config import PROVIDER_PRESETS

INTERNAL_PROXY_TOKEN = secrets.token_urlsafe(24)


def get_internal_proxy_base_url() -> str:
    port = os.environ.get("PORT", "8090")
    return f"http://127.0.0.1:{port}/internal/llm/{INTERNAL_PROXY_TOKEN}/v1"


def normalize_v1_base_url(url: str) -> str:
    """Normalize an OpenAI-compatible base URL (trim trailing slash, ensure scheme)."""
    u = (url or "").strip().rstrip("/")
    if not u:
        return ""
    if "://" not in u:
        u = "http://" + u
    return u


def _root_from_v1(base_url: str) -> str:
    u = normalize_v1_base_url(base_url)
    if u.endswith("/v1"):
        return u[:-3]
    return u


def _build_headers(api_key: str | None = None, extra_headers: dict[str, str] | None = None) -> dict[str, str]:
    headers: dict[str, str] = {"Accept": "application/json"}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    if extra_headers:
        for k, v in extra_headers.items():
            if k and v is not None:
                headers[str(k)] = str(v)
    return headers


def get_provider_upstream(cfg: dict[str, Any]) -> dict[str, Any]:
    """Return resolved upstream connection details for the active provider."""
    prov = cfg.get("provider") or {}
    ptype = str(prov.get("type") or "llama_cpp").strip().lower()
    if ptype not in PROVIDER_PRESETS:
        ptype = "openai_compat"

    if ptype == "strata":
        base_url = normalize_v1_base_url(
            cfg.get("proxy", {}).get("direct_url")
            or f"http://{cfg['desktop']['host']}:{cfg['desktop']['port']}/v1"
        )
        api_key = str(prov.get("api_key") or cfg.get("strata", {}).get("api_key") or "")
        model = str(prov.get("model") or cfg.get("strata", {}).get("model") or "auto")
    else:
        preset = PROVIDER_PRESETS[ptype]
        base_url = normalize_v1_base_url(prov.get("base_url") or preset["default_base_url"])
        api_key = str(prov.get("api_key") or "")
        model = str(prov.get("model") or preset["default_model"] or "auto")

    extra_headers = prov.get("extra_headers") if isinstance(prov.get("extra_headers"), dict) else {}
    return {
        "type": ptype,
        "label": PROVIDER_PRESETS[ptype]["label"],
        "base_url": base_url,
        "api_key": api_key,
        "model": model,
        "extra_headers": extra_headers,
    }


async def list_provider_models(
    *,
    provider_type: str,
    base_url: str,
    api_key: str = "",
    extra_headers: dict[str, str] | None = None,
    timeout: float = 6.0,
) -> dict[str, Any]:
    """Fetch available models + metadata (e.g., llama.cpp n_ctx) from a provider."""
    t0 = time.monotonic()
    ptype = (provider_type or "openai_compat").strip().lower()
    if ptype == "gemini":
        return {
            "ok": bool(api_key),
            "models": ["gemini-2.5-flash", "gemini-2.5-pro", "gemini-2.0-flash"],
            "context_native": 1000000,
            "latency_ms": int((time.monotonic() - t0) * 1000),
            "error": None if api_key else "GEMINI_API_KEY is not configured.",
        }

    norm_base = normalize_v1_base_url(base_url)
    if not norm_base:
        return {"ok": False, "models": [], "error": "Base URL is required.", "latency_ms": 0}

    root = _root_from_v1(norm_base)
    headers = _build_headers(api_key, extra_headers)
    models: list[str] = []
    context_native: int | None = None
    engine_name: str | None = PROVIDER_PRESETS.get(ptype, {}).get("label", ptype)
    auth_error = False
    last_err: str | None = None
    http_status = 0

    async with httpx.AsyncClient(timeout=timeout, follow_redirects=True) as client:
        # 1. Try OpenAI-compatible GET /models
        models_url = f"{norm_base}/models" if norm_base.endswith("/v1") else f"{norm_base}/v1/models"
        try:
            resp = await client.get(models_url, headers=headers)
            http_status = resp.status_code
            if resp.status_code in (401, 403):
                auth_error = True
                last_err = f"Authentication rejected (HTTP {resp.status_code})"
            elif resp.status_code == 200:
                data = resp.json()
                raw_list = data.get("data") if isinstance(data, dict) else (data if isinstance(data, list) else [])
                for item in raw_list or []:
                    if isinstance(item, dict):
                        mid = item.get("id") or item.get("model") or item.get("name")
                        if mid and str(mid) not in models:
                            models.append(str(mid))
                        if not context_native:
                            meta = item.get("meta") if isinstance(item.get("meta"), dict) else {}
                            ctx = item.get("context_length") or item.get("max_model_len") or meta.get("n_ctx_train")
                            if isinstance(ctx, int) and ctx > 0:
                                context_native = ctx
            else:
                last_err = f"HTTP {resp.status_code}: {resp.text[:160]}"
        except Exception as e:
            last_err = str(e)

        # 2. llama.cpp specific /props (gives exact n_ctx and default model alias)
        if ptype == "llama_cpp" and not auth_error:
            try:
                pr = await client.get(f"{root}/props", headers=headers)
                if pr.status_code == 200:
                    pdata = pr.json()
                    if isinstance(pdata, dict):
                        gen = pdata.get("default_generation_settings") or {}
                        n_ctx = gen.get("n_ctx") or pdata.get("n_ctx")
                        if isinstance(n_ctx, int) and n_ctx > 0:
                            context_native = n_ctx
                        alias = pdata.get("model_alias") or pdata.get("model_path")
                        if alias and str(alias) not in models:
                            models.append(str(alias))
                        if http_status == 0:
                            http_status = 200
            except Exception:
                pass
            # Also check /health if /models failed
            if not models and http_status != 200:
                try:
                    hr = await client.get(f"{root}/health", headers=headers)
                    http_status = hr.status_code
                    if hr.status_code == 200:
                        last_err = None
                except Exception:
                    pass

        # 3. Ollama specific /api/tags fallback
        if ptype == "ollama" and not models and not auth_error:
            try:
                tr = await client.get(f"{root}/api/tags", headers=headers)
                if tr.status_code == 200:
                    http_status = 200
                    last_err = None
                    tdata = tr.json()
                    for item in (tdata.get("models") or []):
                        name = item.get("name") or item.get("model")
                        if name and str(name) not in models:
                            models.append(str(name))
            except Exception:
                pass

    latency_ms = int((time.monotonic() - t0) * 1000)
    ok = (http_status == 200) and not auth_error
    return {
        "ok": ok,
        "auth_error": auth_error,
        "http_status": http_status,
        "engine": engine_name,
        "models": models,
        "context_native": context_native,
        "latency_ms": latency_ms,
        "error": None if ok else (last_err or "Endpoint unreachable"),
    }


async def get_unified_status(cfg: dict[str, Any]) -> dict[str, Any]:
    """Return a unified status dict compatible with both Strata UI and generic providers.

    Results are cached for STATUS_CACHE_TTL seconds (keyed by provider+endpoint)
    because the chat critical path calls this 2-3x per turn (turn start probe,
    session create, /api/status poll). Each probe is a blocking HTTP round trip
    to the LLM host; collapsing them removes hundreds of ms — and up to the
    full 3.5s probe timeout when the engine is briefly busy — from first token.
    """
    up = get_provider_upstream(cfg)
    cache_key = f"prov_status:{up['type']}|{up['base_url']}|{up['model']}"
    cached = cache.cache_get(cache_key)
    if isinstance(cached, dict):
        return dict(cached)

    st = await _get_unified_status_uncached(cfg, up)
    cache.cache_set(cache_key, dict(st), ttl_seconds=STATUS_CACHE_TTL)
    return st


STATUS_CACHE_TTL = 3.0


async def _get_unified_status_uncached(cfg: dict[str, Any], up: dict[str, Any]) -> dict[str, Any]:
    ptype = up["type"]

    if ptype == "strata":
        st = await strata.get_full_status(cfg)
        st["provider_type"] = "strata"
        st["provider_label"] = PROVIDER_PRESETS["strata"]["label"]
        st["base_url"] = up["base_url"]
        st["supports_wol"] = True
        st["supports_load"] = True
        return st

    if ptype == "gemini":
        from .agent_manager import get_gemini_api_key

        has_key = bool(up["api_key"] or get_gemini_api_key())
        return {
            "provider_type": "gemini",
            "provider_label": PROVIDER_PRESETS["gemini"]["label"],
            "desktop_reachable": has_key,
            "auth_error": False,
            "http_status": 200 if has_key else 0,
            "error": None if has_key else "Gemini API key not configured",
            "host": "generativelanguage.googleapis.com",
            "port": 443,
            "mac": "",
            "engine": "Gemini Cloud",
            "model": up["model"] if up["model"] != "auto" else "gemini-2.5-flash",
            "loaded": has_key,
            "context_native": 1000000,
            "gpu": None,
            "base_url": "",
            "models": ["gemini-2.5-flash", "gemini-2.5-pro", "gemini-2.0-flash"],
            "reasoning_levels": ["off", "low", "medium", "high"],
            "default_reasoning_level": "medium",
            "native_reasoning_effort": True,
            "proxies": {},
            "supports_wol": False,
            "supports_load": False,
        }

    probe = await list_provider_models(
        provider_type=ptype,
        base_url=up["base_url"],
        api_key=up["api_key"],
        extra_headers=up["extra_headers"],
        timeout=3.5,
    )
    parsed = urllib.parse.urlparse(up["base_url"])
    detected_model = up["model"]
    if (not detected_model or detected_model == "auto") and probe["models"]:
        detected_model = probe["models"][0]

    caps = (
        await strata.probe_reasoning_capabilities(up["base_url"], api_key=up["api_key"])
        if probe["ok"] and ptype in ("llama_cpp", "openai_compat", "lm_studio")
        else {"reasoning_levels": [], "default_reasoning_level": "", "native_reasoning_effort": False}
    )

    return {
        "provider_type": ptype,
        "provider_label": up["label"],
        "desktop_reachable": bool(probe["ok"]),
        "auth_error": bool(probe.get("auth_error")),
        "http_status": probe.get("http_status", 0),
        "error": probe.get("error"),
        "host": parsed.hostname or up["base_url"],
        "port": parsed.port or (443 if parsed.scheme == "https" else 80),
        "mac": "",
        "engine": up["label"],
        "model": detected_model or "auto",
        "loaded": bool(probe["ok"]),
        "context_native": probe.get("context_native"),
        "gpu": None,
        "base_url": up["base_url"],
        "models": probe.get("models") or [],
        "reasoning_levels": caps["reasoning_levels"],
        "default_reasoning_level": caps["default_reasoning_level"],
        "native_reasoning_effort": caps["native_reasoning_effort"],
        "latency_ms": probe.get("latency_ms", 0),
        "proxies": {},
        "supports_wol": False,
        "supports_load": False,
    }
