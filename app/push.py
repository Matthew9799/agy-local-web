"""Web Push (RFC 8291 / VAPID) key management, subscriptions, and delivery."""

from __future__ import annotations

import asyncio
import base64
import json
import os
import time
from typing import Any

from . import db

VAPID_KEY_SETTING = "vapid_keys"
PUSH_SUBS_SETTING = "push_subscriptions"


def _b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def _valid_subject(sub: str | None) -> str:
    s = (sub or "").strip()
    if s and "localhost" not in s.lower() and "127.0.0.1" not in s:
        if s.startswith("mailto:") or s.startswith("https://"):
            return s
    env_sub = os.environ.get("AGY_VAPID_SUBJECT", "").strip()
    if env_sub and "localhost" not in env_sub.lower():
        return env_sub
    return "mailto:admin@example.com"


def ensure_vapid_keys(origin_host: str = "") -> dict[str, str]:
    """Return existing VAPID keypair or generate & persist a new P-256 pair in SQLite."""
    saved = db.get_setting(VAPID_KEY_SETTING)
    if isinstance(saved, dict) and saved.get("public_key") and saved.get("private_pem"):
        # Upgrade legacy localhost subject automatically if a real host is known
        cur_sub = saved.get("subject", "")
        if ("localhost" in cur_sub or not cur_sub) and origin_host and "localhost" not in origin_host and "127.0.0.1" not in origin_host:
            saved["subject"] = f"https://{origin_host.split(':')[0]}"
            db.set_setting(VAPID_KEY_SETTING, saved)
        return saved

    from cryptography.hazmat.primitives import serialization
    from cryptography.hazmat.primitives.asymmetric import ec

    priv = ec.generate_private_key(ec.SECP256R1())
    priv_pem = priv.private_bytes(
        encoding=serialization.Encoding.PEM,
        format=serialization.PrivateFormat.PKCS8,
        encryption_algorithm=serialization.NoEncryption(),
    ).decode("ascii")
    pub_bytes = priv.public_key().public_bytes(
        encoding=serialization.Encoding.X962,
        format=serialization.PublicFormat.UncompressedPoint,
    )
    default_sub = f"https://{origin_host.split(':')[0]}" if (origin_host and "localhost" not in origin_host and "127.0.0.1" not in origin_host) else "mailto:admin@example.com"
    keys = {
        "public_key": _b64url(pub_bytes),
        "private_pem": priv_pem,
        "subject": _valid_subject(os.environ.get("AGY_VAPID_SUBJECT") or default_sub),
    }
    db.set_setting(VAPID_KEY_SETTING, keys)
    return keys


def get_public_key(origin_host: str = "") -> str:
    return ensure_vapid_keys(origin_host=origin_host)["public_key"]


def list_subscriptions() -> list[dict[str, Any]]:
    saved = db.get_setting(PUSH_SUBS_SETTING)
    if isinstance(saved, list):
        return [s for s in saved if isinstance(s, dict) and s.get("endpoint")]
    return []


def add_subscription(sub: dict[str, Any], user_agent: str = "", origin_host: str = "") -> list[dict[str, Any]]:
    endpoint = str(sub.get("endpoint") or "").strip()
    if not endpoint:
        raise ValueError("Missing push subscription endpoint")
    keys = sub.get("keys") or {}
    if not (keys.get("p256dh") and keys.get("auth")):
        raise ValueError("Missing push subscription keys (p256dh / auth)")
    ensure_vapid_keys(origin_host=origin_host)
    subs = [s for s in list_subscriptions() if s.get("endpoint") != endpoint]
    subs.append({
        "endpoint": endpoint,
        "keys": {"p256dh": str(keys["p256dh"]), "auth": str(keys["auth"])},
        "user_agent": user_agent[:120],
        "created_at": time.time(),
    })
    db.set_setting(PUSH_SUBS_SETTING, subs)
    return subs


def remove_subscription(endpoint: str) -> list[dict[str, Any]]:
    subs = [s for s in list_subscriptions() if s.get("endpoint") != endpoint]
    db.set_setting(PUSH_SUBS_SETTING, subs)
    return subs


def _send_all_sync(title: str, body: str, url: str = "/", tag: str = "agy", origin_host: str = "") -> dict[str, Any]:
    subs = list_subscriptions()
    if not subs:
        return {"sent": 0, "failed": 0, "pruned": 0, "error": None}

    from py_vapid import Vapid
    from pywebpush import WebPushException, webpush

    vapid_data = ensure_vapid_keys(origin_host=origin_host)
    vapid_obj = Vapid.from_pem(vapid_data["private_pem"].encode("ascii"))
    sub_claim = _valid_subject(vapid_data.get("subject"))

    payload = json.dumps({
        "title": title[:100],
        "body": body[:240],
        "url": url,
        "tag": tag,
    })
    sent = 0
    failed = 0
    last_err: str | None = None
    stale_endpoints: set[str] = set()

    for s in subs:
        sub_info = {"endpoint": s["endpoint"], "keys": s["keys"]}
        try:
            webpush(
                subscription_info=sub_info,
                data=payload,
                vapid_private_key=vapid_obj,
                vapid_claims={"sub": sub_claim},
                ttl=300,
            )
            sent += 1
        except WebPushException as e:
            failed += 1
            resp = getattr(e, "response", None)
            code = getattr(resp, "status_code", 0) if resp is not None else 0
            last_err = f"HTTP {code}: {getattr(resp, 'text', str(e))[:160]}" if resp is not None else str(e)[:160]
            if code in (404, 410):
                stale_endpoints.add(s["endpoint"])
        except Exception as e:
            failed += 1
            last_err = f"{type(e).__name__}: {str(e)[:160]}"

    if stale_endpoints:
        kept = [s for s in list_subscriptions() if s.get("endpoint") not in stale_endpoints]
        db.set_setting(PUSH_SUBS_SETTING, kept)

    return {"sent": sent, "failed": failed, "pruned": len(stale_endpoints), "error": last_err}


async def send_push(title: str, body: str, url: str = "/", tag: str = "agy", origin_host: str = "") -> dict[str, Any]:
    try:
        return await asyncio.to_thread(_send_all_sync, title, body, url, tag, origin_host)
    except Exception as e:
        return {"sent": 0, "failed": 1, "pruned": 0, "error": str(e)}


def fire_and_forget_push(title: str, body: str, url: str = "/", tag: str = "agy") -> None:
    coro = send_push(title, body, url=url, tag=tag)
    try:
        asyncio.create_task(coro)
    except RuntimeError:
        # No running event loop: close the coroutine so it is not leaked un-awaited.
        coro.close()
