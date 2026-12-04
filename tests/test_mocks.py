"""Mocked provider, push-notification, and streaming tests (no external network)."""

from __future__ import annotations

from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from app import providers, push


@pytest.mark.asyncio
async def test_mock_provider_list_models_ollama_and_openai_compat():
    async def fake_get(url: str, **_kwargs):
        resp = MagicMock()
        resp.status_code = 200
        if "11434" in url or url.endswith("/api/tags"):
            resp.json.return_value = {"models": [{"name": "qwen2.5-coder:32b"}], "data": [{"id": "qwen2.5-coder:32b"}]}
        else:
            resp.json.return_value = {"data": [{"id": "gpt-4o"}, {"id": "o3-mini"}]}
        return resp

    mock_client = AsyncMock()
    mock_client.__aenter__.return_value = mock_client
    mock_client.__aexit__.return_value = False
    mock_client.get.side_effect = fake_get

    with patch("app.providers.httpx.AsyncClient", return_value=mock_client):
        r1 = await providers.list_provider_models(provider_type="ollama", base_url="http://localhost:11434/v1")
        r2 = await providers.list_provider_models(provider_type="openai_compat", base_url="https://api.openai.com/v1", api_key="sk-test")

    assert r1["ok"] is True and "qwen2.5-coder:32b" in r1["models"]
    assert r2["ok"] is True and "gpt-4o" in r2["models"]


@pytest.mark.asyncio
async def test_mock_provider_unified_status_handles_error_cleanly():
    mock_client = AsyncMock()
    mock_client.__aenter__.return_value = mock_client
    mock_client.__aexit__.return_value = False
    mock_client.get.side_effect = RuntimeError("Connection refused")

    cfg = {"llm": {"provider": "llama_cpp", "base_url": "http://127.0.0.1:8080/v1"}}
    with patch("app.providers.httpx.AsyncClient", return_value=mock_client):
        res = await providers.get_unified_status(cfg)

    assert res["desktop_reachable"] is False
    assert res["loaded"] is False


@pytest.mark.asyncio
async def test_mock_webpush_notification_delivery():
    with (
        patch.object(push, "ensure_vapid_keys", return_value={"public_key": "pub", "private_pem": "-----BEGIN PRIVATE KEY-----\nTEST\n-----END PRIVATE KEY-----", "subject": "mailto:test@local"}),
        patch.object(push, "list_subscriptions", return_value=[{"endpoint": "https://push.test/1", "keys": {"p256dh": "k", "auth": "a"}}]),
        patch("py_vapid.Vapid.from_pem", return_value=MagicMock()),
        patch("pywebpush.webpush") as mock_wp,
    ):
        res = await push.send_push("Done", "Task completed")
        assert res["sent"] == 1
        mock_wp.assert_called_once()
