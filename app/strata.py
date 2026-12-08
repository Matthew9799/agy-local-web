"""Strata engine, Wake-on-LAN, and local proxy helpers."""

from __future__ import annotations

import asyncio
import json
import re
import shutil
import socket
import subprocess
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Any


from . import cache


def strata_base_url(cfg: dict[str, Any]) -> str:
    return f"http://{cfg['desktop']['host']}:{cfg['desktop']['port']}"


# Short-lived caches for the engine probes on the chat critical path.
# A cold turn calls get_full_status + resolve_proxy_url (2 TCP probes) +
# ensure_loaded (another /v1/status) sequentially before first token. The
# caches collapse repeat probes within a few seconds to zero I/O while
# staying short enough that a sleeping desktop / proxy failure is noticed
# almost immediately (TTL expires, probe re-runs, WOL path still triggers).
PROBE_CACHE_TTL = 3.0


def _probe_key(cfg: dict[str, Any], kind: str) -> str:
    return f"strata_probe:{kind}|{cfg['desktop']['host']}:{cfg['desktop']['port']}|{cfg['proxy'].get('mode', 'auto')}"


def _probe_clear(cfg: dict[str, Any]) -> None:
    cache.cache_delete("strata_probe:")


async def get_full_status_cached(cfg: dict[str, Any]) -> dict[str, Any]:
    key = _probe_key(cfg, "full")
    hit = cache.cache_get(key)
    if isinstance(hit, dict):
        return dict(hit)
    st = await get_full_status(cfg)
    if st.get("desktop_reachable"):
        cache.cache_set(key, dict(st), ttl_seconds=PROBE_CACHE_TTL)
    return st


async def ensure_loaded_cached(cfg: dict[str, Any]) -> dict[str, Any]:
    key = _probe_key(cfg, "loaded")
    hit = cache.cache_get(key)
    if isinstance(hit, dict) and hit.get("loaded"):
        return dict(hit)
    st = await ensure_loaded(cfg)
    if st.get("loaded"):
        cache.cache_set(key, dict(st), ttl_seconds=PROBE_CACHE_TTL)
    return st


async def resolve_proxy_url_cached(cfg: dict[str, Any], preferred_mode: str | None = None) -> tuple[str, str]:
    key = _probe_key(cfg, f"proxy|{preferred_mode or ''}")
    hit = cache.cache_get(key)
    if isinstance(hit, list) and len(hit) == 2:
        return hit[0], hit[1]
    url, name = await resolve_proxy_url(cfg, preferred_mode)
    cache.cache_set(key, [url, name], ttl_seconds=PROBE_CACHE_TTL)
    return url, name


def _http_json_sync(
    url: str,
    *,
    method: str = "GET",
    api_key: str | None = None,
    payload: dict[str, Any] | None = None,
    timeout: float = 5.0,
) -> tuple[int, dict[str, Any] | None, str]:
    headers = {"Accept": "application/json"}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    data = None
    if payload is not None:
        data = json.dumps(payload).encode("utf-8")
        headers["Content-Type"] = "application/json"

    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            try:
                return resp.status, json.loads(raw), raw
            except ValueError:
                return resp.status, None, raw
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", errors="replace") if e.fp else str(e)
        try:
            parsed = json.loads(raw)
        except ValueError:
            parsed = None
        return e.code, parsed, raw
    except Exception as e:
        return 0, None, str(e)


async def http_json(
    url: str,
    *,
    method: str = "GET",
    api_key: str | None = None,
    payload: dict[str, Any] | None = None,
    timeout: float = 5.0,
) -> tuple[int, dict[str, Any] | None, str]:
    return await asyncio.to_thread(
        _http_json_sync,
        url,
        method=method,
        api_key=api_key,
        payload=payload,
        timeout=timeout,
    )


def _tcp_reachable_sync(url: str, timeout: float = 1.5) -> bool:
    parsed = urllib.parse.urlparse(url)
    host = parsed.hostname or "127.0.0.1"
    port = parsed.port or (443 if parsed.scheme == "https" else 80)
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True
    except OSError:
        return False


async def tcp_reachable(url: str, timeout: float = 1.5) -> bool:
    return await asyncio.to_thread(_tcp_reachable_sync, url, timeout)


def send_wol_sync(mac: str, broadcasts: list[str]) -> dict[str, Any]:
    clean_mac = mac.replace(":", "").replace("-", "").strip()
    if len(clean_mac) != 12:
        raise ValueError(f"Invalid MAC address: {mac!r}")
    pkt = bytes.fromhex("FF" * 6 + clean_mac * 16)
    sent_to: list[str] = []
    errors: list[str] = []

    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
        for target in broadcasts:
            try:
                sock.sendto(pkt, (target, 9))
                sent_to.append(f"{target}:9")
            except OSError as e:
                errors.append(f"{target}: {e}")

    wol_bin = shutil.which("wakeonlan")
    if wol_bin:
        try:
            subprocess.run(
                [wol_bin, mac],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
                timeout=5,
            )
            sent_to.append("wakeonlan-cli")
        except Exception as e:
            errors.append(f"wakeonlan-cli: {e}")
    return {"mac": mac, "sent_to": sent_to, "errors": errors}


async def send_wol(cfg: dict[str, Any]) -> dict[str, Any]:
    _probe_clear(cfg)
    return await asyncio.to_thread(
        send_wol_sync,
        cfg["desktop"]["mac"],
        cfg["desktop"].get("wol_broadcasts", ["255.255.255.255", "192.168.2.255"]),
    )


_REASONING_ORDER = ["off", "none", "minimal", "low", "medium", "high", "xhigh", "max"]


def parse_reasoning_levels_from_template(chat_template: str) -> tuple[list[str], str]:
    """Extract supported reasoning_effort values and default from a Jinja chat_template."""
    tmpl = chat_template or ""
    if not tmpl:
        return [], ""
    found: list[str] = []

    # 1. Jinja tuple/list membership check: reasoning_effort (not)? in ('xhigh', 'high', 'low', 'off')
    for m in re.finditer(
        r"reasoning_effort\s+(?:not\s+)?in\s*[\(\[]\s*([^\)\]]+)[\)\]]",
        tmpl,
        re.IGNORECASE,
    ):
        for tok in re.findall(r"['\"]([a-zA-Z0-9_-]+)['\"]", m.group(1)):
            low = tok.strip().lower()
            if low and low not in found:
                found.append(low)

    # 2. Fallback: "Supported efforts are xhigh, high, low and off"
    if not found:
        m = re.search(r"supported\s+efforts?\s+(?:are|include)\s+([a-zA-Z0-9_,\s-]+?)(?:\.|'|\")", tmpl, re.IGNORECASE)
        if m:
            raw_list = re.split(r"[,/]|\band\b|\bor\b", m.group(1), flags=re.IGNORECASE)
            for tok in raw_list:
                low = tok.strip().lower()
                if low in _REASONING_ORDER and low not in found:
                    found.append(low)

    # 3. Canonical ascending order (off -> low -> medium -> high -> xhigh -> max)
    order_idx = {name: i for i, name in enumerate(_REASONING_ORDER)}
    ordered = sorted(found, key=lambda x: (order_idx.get(x, 999), found.index(x)))

    # 4. Detect default effort (e.g. "reasoning_effort if reasoning_effort is not none else 'high'")
    default_lvl = ""
    m_def = re.search(
        r"reasoning_effort\s+if\s+reasoning_effort\s+is\s+not\s+none\s+else\s+['\"]([a-zA-Z0-9_-]+)['\"]",
        tmpl,
        re.IGNORECASE,
    )
    if not m_def:
        m_def = re.search(
            r"reasoning_effort\s*\|\s*default\(\s*['\"]([a-zA-Z0-9_-]+)['\"]",
            tmpl,
            re.IGNORECASE,
        )
    if m_def:
        cand = m_def.group(1).strip().lower()
        if cand in ordered or not ordered:
            default_lvl = cand
    if not default_lvl and ordered:
        default_lvl = "medium" if "medium" in ordered else ("high" if "high" in ordered else ordered[0])

    return ordered, default_lvl


async def probe_reasoning_capabilities(base_url: str, api_key: str | None = None) -> dict[str, Any]:
    """Probe a llama.cpp / Strata server's /props endpoint for native reasoning_effort support."""
    root = re.sub(r"/v1/?$", "", (base_url or "").strip().rstrip("/"))
    if not root:
        return {"reasoning_levels": [], "default_reasoning_level": "", "native_reasoning_effort": False}
    ckey = f"reasoning_caps|{root}"
    hit = cache.cache_get(ckey)
    if isinstance(hit, dict):
        return dict(hit)
    code, props, _ = await http_json(f"{root}/props", api_key=api_key, timeout=2.5)
    levels: list[str] = []
    default_lvl = ""
    if code == 200 and isinstance(props, dict):
        raw_lvls = props.get("reasoning_levels") or props.get("reasoning_efforts")
        if isinstance(raw_lvls, list) and raw_lvls:
            levels = [str(x).strip().lower() for x in raw_lvls if str(x).strip()]
            default_lvl = str(props.get("default_reasoning_level") or "").strip().lower()
        else:
            levels, default_lvl = parse_reasoning_levels_from_template(str(props.get("chat_template") or ""))
    res = {
        "reasoning_levels": levels,
        "default_reasoning_level": default_lvl,
        "native_reasoning_effort": bool(levels),
    }
    if code == 200:
        cache.cache_set(ckey, dict(res), ttl_seconds=30.0)
    return res


async def get_full_status(cfg: dict[str, Any], *, skip_proxy_probes: bool = False) -> dict[str, Any]:
    base = strata_base_url(cfg)
    lms2_url = cfg["proxy"]["lms2_proxy_url"]
    lms_url = cfg["proxy"]["lms_proxy_url"]
    if skip_proxy_probes:
        code, st, raw = await http_json(f"{base}/v1/status", api_key=cfg["strata"]["api_key"], timeout=3.0)
        lms2_ok, lms_ok = False, False
    else:
        (code, st, raw), lms2_ok, lms_ok = await asyncio.gather(
            http_json(f"{base}/v1/status", api_key=cfg["strata"]["api_key"], timeout=3.0),
            tcp_reachable(lms2_url),
            tcp_reachable(lms_url),
        )

    reachable = code == 200 and isinstance(st, dict)
    caps = (
        await probe_reasoning_capabilities(base, api_key=cfg["strata"].get("api_key"))
        if reachable
        else {"reasoning_levels": [], "default_reasoning_level": "", "native_reasoning_effort": False}
    )
    gpu = ((st or {}).get("machine") or {}).get("gpu") if isinstance(st, dict) else None
    return {
        "desktop_reachable": reachable,
        "auth_error": code in (401, 403),
        "http_status": code,
        "error": None if code == 200 else raw[:200],
        "host": cfg["desktop"]["host"],
        "port": cfg["desktop"]["port"],
        "mac": cfg["desktop"]["mac"],
        "engine": (st or {}).get("engine") if isinstance(st, dict) else None,
        "model": (st or {}).get("model") if isinstance(st, dict) else cfg["strata"].get("fallback_model"),
        "loaded": bool((st or {}).get("loaded")) if isinstance(st, dict) else False,
        "context_native": ((st or {}).get("context") or {}).get("native") if isinstance(st, dict) else None,
        "concurrency_serving": int(((st or {}).get("concurrency") or {}).get("serving") or 1) if isinstance(st, dict) else 1,
        "gpu": gpu,
        "reasoning_levels": caps["reasoning_levels"],
        "default_reasoning_level": caps["default_reasoning_level"],
        "native_reasoning_effort": caps["native_reasoning_effort"],
        "proxies": {
            "lms2-proxy": {"url": lms2_url, "reachable": lms2_ok},
            "lms-proxy": {"url": lms_url, "reachable": lms_ok},
        },
    }


async def get_live_context(cfg: dict[str, Any]) -> dict[str, Any]:
    """Read the engine's REAL context occupancy for the active conversation.

    Strata exposes the live slot state (tokens currently occupying the KV
    context) via /slots, and per-request prompt/cache sizes via /v1/status
    last_timings. This is ground truth for the context pill — unlike SDK
    cumulative usage counters, which sum prompt tokens across every turn of
    a session and therefore grow unbounded (observed 513k "used" in a 262k
    window while the engine itself reported ~45k).

    Results are cached briefly (per host) because the pill is polled from
    both the frontend and the in-turn usage watcher; each call previously
    cost two sequential HTTP round trips to the LLM host.

    Returns {"context_native", "context_used", "cache_n", "prompt_n",
    "completion_tokens"} with None for anything the engine does not report.
    """
    live_key = f"strata_live_ctx|{cfg['desktop']['host']}:{cfg['desktop']['port']}"
    hit = cache.cache_get(live_key)
    if isinstance(hit, dict):
        return dict(hit)
    base = strata_base_url(cfg)
    key = cfg["strata"].get("api_key") or None
    out: dict[str, Any] = {
        "context_native": None,
        "context_used": None,
        "cache_n": None,
        "prompt_n": None,
        "completion_tokens": None,
    }

    (code_st, status, _), (code_sl, slots, _) = await asyncio.gather(
        http_json(f"{base}/v1/status", api_key=key, timeout=3.0),
        http_json(f"{base}/slots", api_key=key, timeout=3.0),
    )
    if code_st == 200 and isinstance(status, dict):
        out["context_native"] = ((status.get("context") or {}).get("native")
                                 or status.get("cache_max_tokens"))
        timings = status.get("last_timings") if isinstance(status.get("last_timings"), dict) else {}
        out["cache_n"] = timings.get("cache_n")
        out["prompt_n"] = timings.get("prompt_n")
        out["completion_tokens"] = timings.get("predicted_n")

    if code_sl == 200 and isinstance(slots, list) and slots:
        slot = slots[0] if isinstance(slots[0], dict) else {}
        n_prompt = slot.get("n_prompt_tokens")
        if isinstance(n_prompt, (int, float)) and n_prompt > 0:
            out["context_used"] = int(n_prompt)
        if out["context_native"] is None and slot.get("n_ctx"):
            out["context_native"] = int(slot["n_ctx"])

    # Cross-check: last_timings cache+prompt should roughly equal slot occupancy;
    # prefer the slot value when present since it is the actual KV state.
    if out.get("context_native") is not None:
        cache.cache_set(live_key, dict(out), ttl_seconds=2.0)
    return out


async def ensure_loaded(cfg: dict[str, Any]) -> dict[str, Any]:
    base = strata_base_url(cfg)
    key = cfg["strata"]["api_key"]
    code, st, raw = await http_json(f"{base}/v1/status", api_key=key, timeout=4.0)
    if code in (401, 403):
        raise RuntimeError(f"Strata rejected API key (HTTP {code})")
    if code != 200 or not isinstance(st, dict):
        raise RuntimeError(f"Strata at {base} is unreachable (HTTP {code}: {raw[:120]})")
    if st.get("loaded"):
        return st

    t0 = time.monotonic()
    timeout = float(cfg["strata"].get("load_timeout_seconds", 300))
    code, obj, raw = await http_json(
        f"{base}/v1/load",
        method="POST",
        api_key=key,
        payload={},
        timeout=min(timeout, 300.0),
    )
    if code == 200 and isinstance(obj, dict) and obj.get("loaded"):
        return obj

    while time.monotonic() - t0 < timeout:
        code, st2, _ = await http_json(f"{base}/v1/status", api_key=key, timeout=5.0)
        if code == 200 and isinstance(st2, dict) and st2.get("loaded"):
            return st2
        await asyncio.sleep(2.0)

    raise TimeoutError(f"Strata model did not finish loading within {int(timeout)}s")


async def unload_model(cfg: dict[str, Any]) -> dict[str, Any]:
    base = strata_base_url(cfg)
    code, obj, raw = await http_json(
        f"{base}/v1/unload",
        method="POST",
        api_key=cfg["strata"]["api_key"],
        payload={},
        timeout=30.0,
    )
    return {"ok": code == 200, "http_status": code, "response": obj or raw[:200]}


async def resolve_proxy_url(cfg: dict[str, Any], preferred_mode: str | None = None) -> tuple[str, str]:
    mode = preferred_mode or cfg["proxy"].get("mode", "lms2-proxy")
    lms2_url = cfg["proxy"]["lms2_proxy_url"]
    lms_url = cfg["proxy"]["lms_proxy_url"]
    direct_url = cfg["proxy"].get("direct_url") or f"{strata_base_url(cfg)}/v1"

    if mode == "direct":
        return direct_url, "direct"
    if mode == "lms-proxy":
        if await tcp_reachable(lms_url):
            return lms_url, "lms-proxy"
        if await tcp_reachable(lms2_url):
            return lms2_url, "lms2-proxy"
        raise RuntimeError(f"Proxies unreachable ({lms_url}, {lms2_url})")
    if await tcp_reachable(lms2_url):
        return lms2_url, "lms2-proxy"
    if await tcp_reachable(lms_url):
        return lms_url, "lms-proxy"
    raise RuntimeError(f"Proxies unreachable ({lms2_url}, {lms_url})")
