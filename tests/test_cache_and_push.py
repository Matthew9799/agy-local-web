"""Comprehensive tests for app/cache.py and app/push.py (>80% line coverage)."""

from __future__ import annotations

import json
import sys
import types
from unittest.mock import MagicMock, patch

import pytest

from app import cache, db, push


def test_cache_mem_eviction_and_redis_paths(monkeypatch: pytest.MonkeyPatch):
    # Test >512 in-memory entries triggers expired cleanup
    cache.cache_delete("")
    for i in range(515):
        cache.cache_set(f"k:{i}", i, ttl_seconds=-1.0 if i < 10 else 30.0)
    assert cache.cache_get("k:0") is None
    assert cache.cache_get("k:514") == 514

    # Mock Redis module & client
    fake_redis_client = MagicMock()
    fake_redis_client.get.return_value = json.dumps({"hello": "world"})
    fake_redis_client.scan_iter.return_value = ["agy:p:1"]
    fake_redis_mod = types.SimpleNamespace(
        Redis=types.SimpleNamespace(from_url=MagicMock(return_value=fake_redis_client))
    )

    monkeypatch.setenv("REDIS_URL", "redis://localhost:6379/0")
    monkeypatch.setattr(cache, "_REDIS_INIT", False)
    monkeypatch.setattr(cache, "_REDIS_CLIENT", None)
    with patch.dict(sys.modules, {"redis": fake_redis_mod}):
        assert cache.cache_get("foo") == {"hello": "world"}
        cache.cache_set("foo", {"a": 1}, ttl_seconds=10.0)
        fake_redis_client.setex.assert_called_once()
        cache.cache_delete("p:")
        fake_redis_client.delete.assert_called_once_with("agy:p:1")

        # Redis exceptions fall back cleanly to memory
        fake_redis_client.get.side_effect = RuntimeError("down")
        fake_redis_client.setex.side_effect = RuntimeError("down")
        fake_redis_client.scan_iter.side_effect = RuntimeError("down")
        cache.cache_set("mem_fb", 42, ttl_seconds=10.0)
        assert cache.cache_get("mem_fb") == 42
        cache.cache_delete("mem_")

    # Reset Redis globals
    monkeypatch.setattr(cache, "_REDIS_INIT", False)
    monkeypatch.setattr(cache, "_REDIS_CLIENT", None)


@pytest.mark.asyncio
async def test_push_vapid_subscriptions_and_pruning(monkeypatch: pytest.MonkeyPatch):
    # _valid_subject branches
    assert push._valid_subject("mailto:me@test.org") == "mailto:me@test.org"
    assert push._valid_subject("https://localhost:8090") == "mailto:admin@example.com"
    monkeypatch.setenv("AGY_VAPID_SUBJECT", "mailto:ops@example.com")
    assert push._valid_subject("") == "mailto:ops@example.com"
    monkeypatch.delenv("AGY_VAPID_SUBJECT")

    # Generate new VAPID keys and upgrade empty/localhost subject
    keys = push.ensure_vapid_keys(origin_host="localhost:8090")
    assert keys["public_key"] and keys["private_pem"]
    keys["subject"] = ""
    db.set_setting(push.VAPID_KEY_SETTING, keys)
    assert push.get_public_key(origin_host="agy.matt-data.uk") == keys["public_key"]
    upgraded = db.get_setting(push.VAPID_KEY_SETTING)
    assert upgraded["subject"] == "https://agy.matt-data.uk"

    # Subscription validation & CRUD
    with pytest.raises(ValueError, match="endpoint"):
        push.add_subscription({"keys": {"p256dh": "a", "auth": "b"}})
    with pytest.raises(ValueError, match="keys"):
        push.add_subscription({"endpoint": "https://push.test/1", "keys": {}})

    subs = push.add_subscription(
        {"endpoint": "https://push.test/1", "keys": {"p256dh": "pk", "auth": "ak"}},
        user_agent="pytest",
    )
    assert len(subs) == 1
    assert len(push.remove_subscription("https://push.test/1")) == 0

    # Empty subscriptions -> sent=0
    res_empty = await push.send_push("T", "B")
    assert res_empty["sent"] == 0

    # WebPushException 410 prunes stale subscription + generic exception
    push.add_subscription({"endpoint": "https://push.test/stale", "keys": {"p256dh": "pk", "auth": "ak"}})
    push.add_subscription({"endpoint": "https://push.test/err", "keys": {"p256dh": "pk", "auth": "ak"}})

    from pywebpush import WebPushException

    resp_410 = MagicMock(status_code=410, text="Gone")
    exc_410 = WebPushException("Gone", response=resp_410)

    with patch("pywebpush.webpush", side_effect=[exc_410, RuntimeError("boom")]):
        res_err = await push.send_push("Title", "Body")
        assert res_err["failed"] == 2
        assert res_err["pruned"] == 1
        assert len(push.list_subscriptions()) == 1

    # fire_and_forget_push schedules task inside running loop
    with patch("app.push.send_push", return_value=MagicMock()):
        push.fire_and_forget_push("Async", "Msg")
