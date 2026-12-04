"""Strata engine, Wake-on-LAN, and local proxy helpers."""

from __future__ import annotations

import asyncio
import json
import shutil
import socket
import subprocess
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Any


def strata_base_url(cfg: dict[str, Any]) -> str:
    return f"http://{cfg['desktop']['host']}:{cfg['desktop']['port']}"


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
    return await asyncio.to_thread(
        send_wol_sync,
        cfg["desktop"]["mac"],
        cfg["desktop"].get("wol_broadcasts", ["255.255.255.255", "192.168.2.255"]),
    )


async def get_full_status(cfg: dict[str, Any]) -> dict[str, Any]:
    base = strata_base_url(cfg)
    code, st, raw = await http_json(f"{base}/v1/status", api_key=cfg["strata"]["api_key"], timeout=3.0)
    lms2_url = cfg["proxy"]["lms2_proxy_url"]
    lms_url = cfg["proxy"]["lms_proxy_url"]
    lms2_ok, lms_ok = await asyncio.gather(tcp_reachable(lms2_url), tcp_reachable(lms_url))

    gpu = ((st or {}).get("machine") or {}).get("gpu") if isinstance(st, dict) else None
    return {
        "desktop_reachable": code == 200 and isinstance(st, dict),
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
        "gpu": gpu,
        "proxies": {
            "lms2-proxy": {"url": lms2_url, "reachable": lms2_ok},
            "lms-proxy": {"url": lms_url, "reachable": lms_ok},
        },
    }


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
