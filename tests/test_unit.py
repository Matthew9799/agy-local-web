"""Pure unit tests for auth, config, cache, and agent_manager helpers."""

from __future__ import annotations

import json
import time
from pathlib import Path

import pytest
from fastapi import HTTPException

from app import agent_manager, auth, cache, config


def test_password_hash_and_verify():
    h = auth.hash_password("MySecretPass1!")
    assert h.startswith("pbkdf2_sha256:")
    auth.set_new_password("MySecretPass1!")
    assert auth.verify_password("testadmin", "MySecretPass1!") is True
    assert auth.verify_password("testadmin", "WrongPass") is False
    assert auth.verify_password("otheruser", "MySecretPass1!") is False


def test_session_token_roundtrip_and_tamper():
    tok, sid = auth.create_session_token("testadmin", ip="127.0.0.1", user_agent="pytest")
    assert sid
    claims = auth.verify_session_token(tok)
    assert claims is not None
    assert claims["u"] == "testadmin"
    assert claims["sid"] == sid

    assert auth.verify_session_token(tok + "tampered") is None
    assert auth.verify_session_token(None) is None


def test_totp_generation_verification_and_qr():
    secret = auth.generate_totp_secret()
    code = auth._totp_at(secret, int(time.time() // 30))
    assert len(code) == 6 and code.isdigit()
    assert auth.verify_totp_code(secret, code) is True
    assert auth.verify_totp_code(secret, "000000") is False

    uri = auth.build_totp_uri("testadmin", secret)
    assert uri.startswith("otpauth://totp/")
    svg = auth.render_qr_svg(uri)
    assert "<svg" in svg


def test_login_rate_limiting():
    ip = "198.51.100.77"
    auth.check_login_rate_limit(ip)
    for _ in range(10):
        auth.record_login_failure(ip)
    with pytest.raises(HTTPException) as exc:
        auth.check_login_rate_limit(ip)
    assert exc.value.status_code == 429

    auth.clear_login_failures(ip)
    auth.check_login_rate_limit(ip)


def test_config_deep_merge_and_docker_loopback(monkeypatch):
    base = {"a": {"x": 1, "y": 2}, "b": 3}
    merged = config._deep_merge(base, {"a": {"y": 99}, "c": 4})
    assert merged == {"a": {"x": 1, "y": 99}, "b": 3, "c": 4}

    monkeypatch.setenv("IN_DOCKER", "0")
    assert config._rewrite_loopback_for_docker("http://localhost:8080/v1") == "http://localhost:8080/v1"
    monkeypatch.setenv("IN_DOCKER", "1")
    assert config._rewrite_loopback_for_docker("http://localhost:8080/v1") == "http://host.docker.internal:8080/v1"


def test_cache_set_get_ttl_and_prefix_delete():
    cache.cache_set("conv:1", {"ok": True}, ttl_seconds=10.0)
    assert cache.cache_get("conv:1") == {"ok": True}
    cache.cache_delete("conv:")
    assert cache.cache_get("conv:1") is None

    cache.cache_set("expired:1", "val", ttl_seconds=-1.0)
    assert cache.cache_get("expired:1") is None


def test_eta_estimators_with_usage_telemetry(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    usage = tmp_path / "usage.jsonl"
    samples = [
        {"prompt_n": 2000, "prompt_ms": 1000.0, "predicted_per_second": 80.0},
        {"prompt_n": 4000, "prompt_ms": 2000.0, "predicted_per_second": 100.0},
        {"prompt_n": 100, "prompt_ms": 500.0, "predicted_per_second": 90.0},
    ]
    usage.write_text("\n".join(json.dumps(s) for s in samples) + "\n")
    monkeypatch.setattr(agent_manager, "USAGE_LOG_PATH", usage)

    eta_cold, tps = agent_manager._estimate_prefill_eta(20000, is_cold_resume=True)
    eta_warm, _ = agent_manager._estimate_prefill_eta(20000, is_cold_resume=False)
    assert tps == 2000
    assert eta_cold >= 5
    assert eta_warm >= 1

    comp_eta = agent_manager._estimate_compaction_eta()
    assert 5 <= comp_eta <= 120


def test_compute_approval_diff(tmp_path: Path):
    target = tmp_path / "sample.py"
    target.write_text("line1\nline2\nline3\n")
    diff = agent_manager._compute_approval_diff(
        "write_file",
        {"Path": str(target), "Content": "line1\nline2_edited\nline3\n"},
        str(tmp_path),
    )
    assert "-line2" in diff
    assert "+line2_edited" in diff
