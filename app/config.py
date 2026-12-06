"""Portable configuration loader for agy-local-web."""

from __future__ import annotations

import copy
import json
import os
import shutil
import subprocess
from pathlib import Path
from typing import Any

PROVIDER_PRESETS: dict[str, dict[str, Any]] = {
    "llama_cpp": {
        "label": "llama.cpp (llama-server)",
        "default_base_url": "http://host.docker.internal:8080/v1",
        "default_model": "auto",
        "requires_api_key": False,
        "supports_wol": False,
    },
    "ollama": {
        "label": "Ollama",
        "default_base_url": "http://host.docker.internal:11434/v1",
        "default_model": "auto",
        "requires_api_key": False,
        "supports_wol": False,
    },
    "lm_studio": {
        "label": "LM Studio",
        "default_base_url": "http://host.docker.internal:1234/v1",
        "default_model": "auto",
        "requires_api_key": False,
        "supports_wol": False,
    },
    "openai_compat": {
        "label": "OpenAI-Compatible (Local / Remote)",
        "default_base_url": "https://api.openai.com/v1",
        "default_model": "gpt-4o-mini",
        "requires_api_key": True,
        "supports_wol": False,
    },
    "strata": {
        "label": "Strata Engine",
        "default_base_url": "http://host.docker.internal:1234/v1",
        "default_model": "auto",
        "requires_api_key": False,
        "supports_wol": True,
    },
    "gemini": {
        "label": "Google Gemini Cloud",
        "default_base_url": "",
        "default_model": "gemini-2.5-flash",
        "requires_api_key": True,
        "supports_wol": False,
    },
}


def get_default_workspace() -> str:
    env_ws = os.environ.get("AGY_DEFAULT_WORKSPACE", "").strip()
    if env_ws:
        return env_ws
    for cand in get_default_workspaces():
        if Path(cand).is_dir():
            return cand
    return "/workspace" if Path("/workspace").is_dir() else os.path.expanduser("~")


def get_default_workspaces() -> list[str]:
    raw = os.environ.get("AGY_WORKSPACES", "").strip()
    if raw:
        items = [p.strip() for p in raw.split(",") if p.strip()]
        if items:
            return items
    defaults: list[str] = []
    for p in ("/workspace", "/home/matt", os.path.expanduser("~")):
        if p and Path(p).is_dir() and p not in defaults:
            defaults.append(p)
    return defaults or ["/workspace"]


DEFAULT_WORKSPACES = get_default_workspaces()


def get_host_user() -> str:
    return os.environ.get("AGY_HOST_USER", "").strip()


_HOST_EXEC_CACHE: bool | None = None


def host_exec_available() -> bool:
    """Return True if nsenter into host PID 1 is both enabled and permitted."""
    global _HOST_EXEC_CACHE
    mode = os.environ.get("AGY_HOST_EXEC", "auto").strip().lower()
    if mode in ("0", "false", "no", "off", "disabled"):
        return False
    if os.environ.get("IN_DOCKER", "0") != "1" or not shutil.which("nsenter"):
        return False
    if mode in ("1", "true", "yes", "on", "enabled"):
        return True
    if _HOST_EXEC_CACHE is not None:
        return _HOST_EXEC_CACHE
    try:
        res = subprocess.run(
            ["nsenter", "--target", "1", "--mount", "--uts", "--ipc", "--net", "--pid", "--", "true"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=2,
            check=False,
        )
        _HOST_EXEC_CACHE = res.returncode == 0
    except Exception:
        _HOST_EXEC_CACHE = False
    return _HOST_EXEC_CACHE


def get_log_dir() -> Path:
    return Path(os.environ.get("AGY_LOG_DIR", "/var/log/agy"))


def get_scripts_dir() -> Path | None:
    raw = os.environ.get("AGY_SCRIPTS_DIR", "").strip()
    if not raw:
        return None
    p = Path(raw)
    return p if p.is_dir() else None


def get_disk_paths() -> list[str]:
    raw = os.environ.get("AGY_DISK_PATHS", "/").strip()
    return [p.strip() for p in raw.split(",") if p.strip()] or ["/"]


DEFAULT_CONFIG: dict[str, Any] = {
    "provider": {
        "type": "llama_cpp",
        "base_url": "http://host.docker.internal:8080/v1",
        "api_key": "",
        "model": "auto",
        "extra_headers": {},
        "compaction_token_threshold": 96000,
    },
    "desktop": {
        "host": "host.docker.internal",
        "port": 1234,
        "mac": "",
        "wol_broadcasts": ["255.255.255.255"],
        "wol_enabled": False,
        "wol_timeout_seconds": 300,
        "wol_poll_interval_seconds": 5,
        "wol_resend_every_seconds": 30,
    },
    "strata": {
        "api_key": "",
        "model": "auto",
        "fallback_model": "",
        "auto_load": True,
        "load_timeout_seconds": 300,
        "unload_on_exit": False,
    },
    "proxy": {
        "mode": "direct",
        "lms2_proxy_url": "http://host.docker.internal:1236/v1",
        "lms_proxy_url": "http://host.docker.internal:1235/v1",
        "direct_url": "http://host.docker.internal:1234/v1",
    },
    "agent": {
        "lightweight": True,
        "allow_all_tools": True,
        "compaction_token_threshold": 96000,
        "system_instructions": None,
        "tool_usage_guidance": True,
    },
}


def _deep_merge(base: dict[str, Any], override: dict[str, Any]) -> dict[str, Any]:
    out = copy.deepcopy(base)
    for k, v in override.items():
        if isinstance(v, dict) and isinstance(out.get(k), dict):
            out[k] = _deep_merge(out[k], v)
        else:
            out[k] = v
    return out


def _rewrite_loopback_for_docker(url: str) -> str:
    if os.environ.get("IN_DOCKER", "0") != "1" or not url:
        return url
    for needle in ("http://127.0.0.1", "http://localhost", "https://127.0.0.1", "https://localhost"):
        if url.startswith(needle):
            return url.replace("127.0.0.1", "host.docker.internal", 1).replace("localhost", "host.docker.internal", 1)
    return url


_CFG_CACHE: dict[str, Any] | None = None
_CFG_CACHE_TS: float = 0.0
_CFG_CACHE_TTL = 2.0  # seconds — short enough that UI edits are instantly visible


def load_config_cached() -> dict[str, Any]:
    """TTL-cached load_config for hot paths (turn start, status, proxy).

    Returns a deep copy so callers can mutate freely; the cache itself is only
    refreshed every _CFG_CACHE_TTL seconds or after invalidate_config_cache().
    """
    global _CFG_CACHE, _CFG_CACHE_TS
    import time as _time

    now = _time.monotonic()
    if _CFG_CACHE is None or (now - _CFG_CACHE_TS) > _CFG_CACHE_TTL:
        _CFG_CACHE = load_config()
        _CFG_CACHE_TS = now
    return copy.deepcopy(_CFG_CACHE)


def invalidate_config_cache() -> None:
    global _CFG_CACHE_TS
    _CFG_CACHE_TS = 0.0


def load_config() -> dict[str, Any]:
    cfg = copy.deepcopy(DEFAULT_CONFIG)
    cfg_path_str = os.environ.get("AGY_LOCAL_CONFIG", "").strip()
    has_legacy_file = False
    if cfg_path_str:
        cfg_path = Path(cfg_path_str)
        if cfg_path.exists():
            try:
                with cfg_path.open("r", encoding="utf-8") as f:
                    user_cfg = json.load(f)
                cfg = _deep_merge(cfg, user_cfg)
                has_legacy_file = True
                # Legacy agy-local config.json files are Strata configs unless provider.type is set
                if "provider" not in user_cfg and ("strata" in user_cfg or "desktop" in user_cfg):
                    cfg["provider"]["type"] = "strata"
                    cfg["provider"]["base_url"] = cfg["proxy"].get("direct_url") or f"http://{cfg['desktop']['host']}:{cfg['desktop']['port']}/v1"
                    cfg["provider"]["api_key"] = cfg["strata"].get("api_key", "")
                    cfg["provider"]["model"] = cfg["strata"].get("model", "auto")
            except Exception:
                pass

    # Inside Docker, rewrite 127.0.0.1 proxy URLs to host.docker.internal
    if os.environ.get("IN_DOCKER", "0") == "1":
        for key in ("lms2_proxy_url", "lms_proxy_url", "direct_url"):
            cfg["proxy"][key] = _rewrite_loopback_for_docker(cfg["proxy"].get(key, ""))

    # Explicit environment variable overrides (portable + legacy Strata env vars)
    if os.environ.get("LLM_PROVIDER"):
        cfg["provider"]["type"] = os.environ["LLM_PROVIDER"].strip().lower()
    elif os.environ.get("STRATA_HOST") and not has_legacy_file:
        cfg["provider"]["type"] = "strata"

    if os.environ.get("LLM_BASE_URL"):
        cfg["provider"]["base_url"] = _rewrite_loopback_for_docker(os.environ["LLM_BASE_URL"].strip())
    if os.environ.get("LLM_API_KEY"):
        cfg["provider"]["api_key"] = os.environ["LLM_API_KEY"].strip()
    if os.environ.get("LLM_MODEL"):
        cfg["provider"]["model"] = os.environ["LLM_MODEL"].strip()
    if os.environ.get("LLM_COMPACTION_THRESHOLD"):
        try:
            thr = int(os.environ["LLM_COMPACTION_THRESHOLD"])
            cfg["provider"]["compaction_token_threshold"] = thr
            cfg["agent"]["compaction_token_threshold"] = thr
        except ValueError:
            pass
    if os.environ.get("LLM_EXTRA_HEADERS"):
        try:
            parsed = json.loads(os.environ["LLM_EXTRA_HEADERS"])
            if isinstance(parsed, dict):
                cfg["provider"]["extra_headers"] = {str(k): str(v) for k, v in parsed.items()}
        except Exception:
            pass

    if os.environ.get("STRATA_HOST"):
        cfg["desktop"]["host"] = os.environ["STRATA_HOST"]
    if os.environ.get("STRATA_PORT"):
        try:
            cfg["desktop"]["port"] = int(os.environ["STRATA_PORT"])
        except ValueError:
            pass
    if os.environ.get("STRATA_MAC"):
        cfg["desktop"]["mac"] = os.environ["STRATA_MAC"]
    api_key = os.environ.get("STRATA_API_KEY") or os.environ.get("UPSTREAM_API_KEY")
    if api_key:
        cfg["strata"]["api_key"] = api_key
    if os.environ.get("STRATA_MODEL"):
        cfg["strata"]["model"] = os.environ["STRATA_MODEL"]
    if os.environ.get("LMS2_PROXY_URL"):
        cfg["proxy"]["lms2_proxy_url"] = os.environ["LMS2_PROXY_URL"]
    if os.environ.get("LMS_PROXY_URL"):
        cfg["proxy"]["lms_proxy_url"] = os.environ["LMS_PROXY_URL"]
    if os.environ.get("AGY_LOCAL_PROXY_MODE"):
        cfg["proxy"]["mode"] = os.environ["AGY_LOCAL_PROXY_MODE"]

    # Overlay UI-saved LLM connection settings from SQLite (takes highest precedence)
    try:
        from . import db

        saved = db.get_setting("llm_connection")
        if isinstance(saved, dict) and saved:
            ptype = str(saved.get("type") or cfg["provider"]["type"]).strip().lower()
            cfg["provider"]["type"] = ptype
            if "base_url" in saved and saved["base_url"] is not None:
                cfg["provider"]["base_url"] = _rewrite_loopback_for_docker(str(saved["base_url"]).strip())
            if "api_key" in saved and saved["api_key"] is not None:
                cfg["provider"]["api_key"] = str(saved["api_key"])
            if "model" in saved and saved["model"] is not None:
                cfg["provider"]["model"] = str(saved["model"]).strip() or "auto"
            if isinstance(saved.get("extra_headers"), dict):
                cfg["provider"]["extra_headers"] = {str(k): str(v) for k, v in saved["extra_headers"].items()}
            if saved.get("compaction_token_threshold"):
                try:
                    thr = int(saved["compaction_token_threshold"])
                    cfg["provider"]["compaction_token_threshold"] = thr
                    cfg["agent"]["compaction_token_threshold"] = thr
                except (TypeError, ValueError):
                    pass

            # Strata-specific persisted fields
            if saved.get("strata_host"):
                cfg["desktop"]["host"] = str(saved["strata_host"]).strip()
            if saved.get("strata_port"):
                try:
                    cfg["desktop"]["port"] = int(saved["strata_port"])
                except (TypeError, ValueError):
                    pass
            if "strata_mac" in saved and saved["strata_mac"] is not None:
                cfg["desktop"]["mac"] = str(saved["strata_mac"]).strip()
            if "wol_enabled" in saved and saved["wol_enabled"] is not None:
                cfg["desktop"]["wol_enabled"] = bool(saved["wol_enabled"])
            if isinstance(saved.get("wol_broadcasts"), list) and saved["wol_broadcasts"]:
                cfg["desktop"]["wol_broadcasts"] = [str(x).strip() for x in saved["wol_broadcasts"] if str(x).strip()]
            if saved.get("proxy_mode"):
                cfg["proxy"]["mode"] = str(saved["proxy_mode"]).strip()
            if saved.get("lms2_proxy_url"):
                cfg["proxy"]["lms2_proxy_url"] = _rewrite_loopback_for_docker(str(saved["lms2_proxy_url"]).strip())
            if saved.get("lms_proxy_url"):
                cfg["proxy"]["lms_proxy_url"] = _rewrite_loopback_for_docker(str(saved["lms_proxy_url"]).strip())
            if ptype == "strata":
                if "api_key" in saved and saved["api_key"] is not None:
                    cfg["strata"]["api_key"] = str(saved["api_key"])
                cfg["proxy"]["direct_url"] = f"http://{cfg['desktop']['host']}:{cfg['desktop']['port']}/v1"
    except Exception:
        pass

    return cfg
