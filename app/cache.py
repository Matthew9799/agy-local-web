"""Fast in-process TTL cache with optional external Redis support via REDIS_URL."""

from __future__ import annotations

import json
import os
import threading
import time
from typing import Any

_LOCK = threading.Lock()
_MEM: dict[str, tuple[float, Any]] = {}
_REDIS_CLIENT: Any = None
_REDIS_INIT = False
_REDIS_LAST_FAIL = 0.0
_REDIS_RETRY_COOLDOWN = 60.0


def _get_redis() -> Any:
    global _REDIS_CLIENT, _REDIS_INIT, _REDIS_LAST_FAIL
    if _REDIS_INIT and _REDIS_CLIENT is not None:
        return _REDIS_CLIENT
    url = os.environ.get("REDIS_URL", "").strip()
    if not url:
        _REDIS_INIT = True
        return None
    now = time.monotonic()
    if _REDIS_INIT and (now - _REDIS_LAST_FAIL) < _REDIS_RETRY_COOLDOWN:
        return None
    with _LOCK:
        if _REDIS_INIT and _REDIS_CLIENT is not None:
            return _REDIS_CLIENT
        _REDIS_INIT = True
        try:
            import redis  # type: ignore

            client = redis.Redis.from_url(url, decode_responses=True, socket_connect_timeout=1.5, socket_timeout=1.5)
            client.ping()
            _REDIS_CLIENT = client
        except Exception:
            _REDIS_CLIENT = None
            _REDIS_LAST_FAIL = time.monotonic()
    return _REDIS_CLIENT


def cache_get(key: str) -> Any | None:
    r = _get_redis()
    if r is not None:
        try:
            raw = r.get(f"agy:{key}")
            return json.loads(raw) if raw is not None else None
        except Exception:
            pass
    now = time.monotonic()
    with _LOCK:
        item = _MEM.get(key)
        if not item:
            return None
        exp, val = item
        if exp < now:
            _MEM.pop(key, None)
            return None
        return val


def cache_set(key: str, value: Any, ttl_seconds: float = 5.0) -> None:
    r = _get_redis()
    if r is not None:
        try:
            r.setex(f"agy:{key}", max(1, int(ttl_seconds)), json.dumps(value, default=str))
            return
        except Exception:
            pass
    with _LOCK:
        if len(_MEM) > 512:
            now = time.monotonic()
            for k in [k for k, (e, _) in _MEM.items() if e < now]:
                _MEM.pop(k, None)
        _MEM[key] = (time.monotonic() + ttl_seconds, value)


def cache_delete(prefix: str) -> None:
    r = _get_redis()
    if r is not None:
        try:
            for k in r.scan_iter(f"agy:{prefix}*"):
                r.delete(k)
        except Exception:
            pass
    with _LOCK:
        for k in [k for k in _MEM if k.startswith(prefix)]:
            _MEM.pop(k, None)
