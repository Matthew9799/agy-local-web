from __future__ import annotations

import json
from pathlib import Path
from types import SimpleNamespace

import pytest

from app import config, db, mcp_registry


def test_config_workspace_user_log_scripts_and_disk_paths(monkeypatch, tmp_path: Path):
    ws1 = tmp_path / "ws1"
    ws2 = tmp_path / "ws2"
    ws1.mkdir()
    ws2.mkdir()

    monkeypatch.setenv("AGY_WORKSPACES", f" {ws1} , , {ws2} ")
    assert config.get_default_workspaces() == [str(ws1), str(ws2)]

    monkeypatch.setenv("AGY_DEFAULT_WORKSPACE", str(ws2))
    assert config.get_default_workspace() == str(ws2)

    monkeypatch.delenv("AGY_DEFAULT_WORKSPACE", raising=False)
    assert config.get_default_workspace() == str(ws1)

    monkeypatch.delenv("AGY_WORKSPACES", raising=False)
    assert isinstance(config.get_default_workspaces(), list)
    assert config.get_default_workspace()

    monkeypatch.setenv("AGY_HOST_USER", "alice")
    assert config.get_host_user() == "alice"

    monkeypatch.setenv("AGY_LOG_DIR", str(tmp_path / "logs"))
    assert config.get_log_dir() == tmp_path / "logs"

    scripts_dir = tmp_path / "scripts"
    scripts_dir.mkdir()
    monkeypatch.setenv("AGY_SCRIPTS_DIR", str(scripts_dir))
    assert config.get_scripts_dir() == scripts_dir
    monkeypatch.setenv("AGY_SCRIPTS_DIR", str(tmp_path / "missing"))
    assert config.get_scripts_dir() is None
    monkeypatch.delenv("AGY_SCRIPTS_DIR", raising=False)
    assert config.get_scripts_dir() is None

    monkeypatch.setenv("AGY_DISK_PATHS", "/, /mnt/data ")
    assert config.get_disk_paths() == ["/", "/mnt/data"]
    monkeypatch.delenv("AGY_DISK_PATHS", raising=False)
    assert config.get_disk_paths() == ["/"]


def test_config_host_exec_available_variants(monkeypatch):
    monkeypatch.setattr(config, "_HOST_EXEC_CACHE", None)
    monkeypatch.setenv("AGY_HOST_EXEC", "false")
    assert config.host_exec_available() is False

    monkeypatch.setattr(config, "_HOST_EXEC_CACHE", None)
    monkeypatch.setenv("AGY_HOST_EXEC", "1")
    monkeypatch.setenv("IN_DOCKER", "1")
    monkeypatch.setattr(config.shutil, "which", lambda name: "/usr/bin/nsenter")
    assert config.host_exec_available() is True

    monkeypatch.setattr(config, "_HOST_EXEC_CACHE", None)
    monkeypatch.delenv("AGY_HOST_EXEC", raising=False)
    monkeypatch.setenv("IN_DOCKER", "1")
    monkeypatch.setattr(config.shutil, "which", lambda name: None)
    assert config.host_exec_available() is False

    monkeypatch.setattr(config, "_HOST_EXEC_CACHE", None)
    monkeypatch.setattr(config.shutil, "which", lambda name: "/usr/bin/nsenter")
    monkeypatch.setattr(
        config.subprocess,
        "run",
        lambda *a, **kw: SimpleNamespace(returncode=0),
    )
    assert config.host_exec_available() is True
    # Cached hit
    assert config.host_exec_available() is True

    monkeypatch.setattr(config, "_HOST_EXEC_CACHE", None)
    monkeypatch.setattr(
        config.subprocess,
        "run",
        lambda *a, **kw: (_ for _ in ()).throw(RuntimeError("boom")),
    )
    assert config.host_exec_available() is False


def test_config_helpers_and_load_config_overrides(monkeypatch, tmp_path: Path):
    merged = config._deep_merge({"a": {"b": 1, "c": 2}, "x": 1}, {"a": {"b": 9}, "y": 2})
    assert merged == {"a": {"b": 9, "c": 2}, "x": 1, "y": 2}

    monkeypatch.setenv("IN_DOCKER", "0")
    assert config._rewrite_loopback_for_docker("http://127.0.0.1:8080/v1") == "http://127.0.0.1:8080/v1"
    monkeypatch.setenv("IN_DOCKER", "1")
    assert config._rewrite_loopback_for_docker("http://127.0.0.1:8080/v1") == "http://host.docker.internal:8080/v1"
    assert config._rewrite_loopback_for_docker("http://localhost:8080/v1") == "http://host.docker.internal:8080/v1"

    cfg_file = tmp_path / "cfg.json"
    cfg_file.write_text(
        json.dumps(
            {
                "strata": {"host": "10.0.0.5", "port": 9100},
                "proxy": {"lms2_proxy_url": "http://127.0.0.1:11435"},
            }
        )
    )
    monkeypatch.setenv("AGY_LOCAL_CONFIG", str(cfg_file))
    monkeypatch.setenv("LLM_PROVIDER", "openai")
    monkeypatch.setenv("LLM_BASE_URL", "https://api.example.com/v1")
    monkeypatch.setenv("LLM_API_KEY", "sk-env")
    monkeypatch.setenv("LLM_MODEL", "gpt-4o")
    monkeypatch.setenv("LLM_COMPACTION_THRESHOLD", "99999")
    monkeypatch.setenv("LLM_EXTRA_HEADERS", '{"X-Test": "1"}')
    monkeypatch.setenv("STRATA_HOST", "10.0.0.9")
    monkeypatch.setenv("STRATA_PORT", "9200")
    monkeypatch.setenv("STRATA_MAC", "aa:bb:cc:dd:ee:ff")
    monkeypatch.setenv("STRATA_API_KEY", "sk-strata")
    monkeypatch.setenv("STRATA_MODEL", "qwen")
    monkeypatch.setenv("LMS2_PROXY_URL", "http://127.0.0.1:1234")
    monkeypatch.setenv("LMS_PROXY_URL", "http://127.0.0.1:5678")
    monkeypatch.setenv("AGY_LOCAL_PROXY_MODE", "direct")

    loaded = config.load_config()
    assert loaded["provider"]["type"] == "openai"
    assert loaded["provider"]["base_url"] == "https://api.example.com/v1"
    assert loaded["provider"]["api_key"] == "sk-env"
    assert loaded["provider"]["model"] == "gpt-4o"
    assert loaded["provider"]["compaction_token_threshold"] == 99999
    assert loaded["provider"]["extra_headers"] == {"X-Test": "1"}
    assert loaded["desktop"]["host"] == "10.0.0.9"
    assert loaded["desktop"]["port"] == 9200
    assert loaded["proxy"]["mode"] == "direct"
    assert loaded["proxy"]["lms2_proxy_url"] == "http://127.0.0.1:1234"

    # DB setting overlay with strata type
    db.set_setting(
        "llm_connection",
        {
            "type": "strata",
            "strata_host": "192.168.1.50",
            "strata_port": 8081,
            "strata_mac": "11:22:33:44:55:66",
            "wol_enabled": False,
            "wol_broadcasts": ["192.168.1.255"],
            "proxy_mode": "proxy",
            "lms2_proxy_url": "http://proxy2:80",
            "lms_proxy_url": "http://proxy1:80",
            "direct_url": "http://192.168.1.50:8081/v1",
            "model": "llama-3",
        },
    )
    loaded2 = config.load_config()
    assert loaded2["provider"]["type"] == "strata"
    assert loaded2["desktop"]["host"] == "192.168.1.50"
    assert loaded2["desktop"]["port"] == 8081
    assert loaded2["desktop"]["wol_enabled"] is False
    assert loaded2["desktop"]["wol_broadcasts"] == ["192.168.1.255"]
    assert loaded2["proxy"]["mode"] == "proxy"
    assert loaded2["proxy"]["direct_url"] == "http://192.168.1.50:8081/v1"


def test_mcp_registry_crud_scan_and_sdk_configs(monkeypatch, tmp_path: Path):
    # Scan dirs CRUD
    monkeypatch.setenv("AGY_WORKSPACES", f"{tmp_path},/nonexistent")
    monkeypatch.setenv("AGY_SCRIPTS_DIR", str(tmp_path))
    assert tmp_path.as_posix() in mcp_registry.default_scan_dirs()
    assert tmp_path.as_posix() in mcp_registry.get_scan_dirs()
    assert mcp_registry.set_scan_dirs([str(tmp_path), str(tmp_path)]) == [str(tmp_path)]
    assert mcp_registry.get_scan_dirs() == [str(tmp_path)]

    # Normalization & slugify
    assert mcp_registry._slugify("My Custom Server!") == "my-custom-server"
    n1 = mcp_registry.normalize_server(
        {
            "name": "Local HTTP",
            "transport": "http",
            "url": "http://127.0.0.1:8080/mcp",
            "headers": {"Authorization": "Bearer x"},
            "enabled": True,
        }
    )
    assert n1["transport"] == "http"
    assert n1["id"] == "local-http"

    n2 = mcp_registry.normalize_server(
        {
            "name": "Stdio Tool",
            "kind": "stdio",
            "command": "python3",
            "args": "-m my_tool --flag",
            "env": {"FOO": "bar"},
            "enabled": True,
        }
    )
    assert n2["args"] == ["-m", "my_tool", "--flag"]
    assert n2["env"] == {"FOO": "bar"}

    # Seed defaults with fake script paths and env toggles
    audit_py = tmp_path / "audit_mcp.py"
    audit_py.write_text("# audit")
    email_py = tmp_path / "emailer_mcp.py"
    email_py.write_text("# email")
    search_py = tmp_path / "web_search_mcp.py"
    search_py.write_text("# search")

    monkeypatch.setenv("AGY_AUDIT_MCP_PATH", str(audit_py))
    monkeypatch.setenv("AGY_EMAILER_MCP_PATH", str(email_py))
    monkeypatch.setenv("AGY_ENABLE_EMAILER", "1")
    monkeypatch.setenv("AGY_WEB_SEARCH_MCP_PATH", str(search_py))
    monkeypatch.setenv("AGY_ENABLE_WEB_SEARCH", "1")
    monkeypatch.setenv("AGY_ENABLE_OVERSEERR", "1")
    monkeypatch.setenv("AGY_OVERSEERR_URL", "http://overseerr:5055")
    monkeypatch.setattr(mcp_registry.shutil, "which", lambda c: "/usr/bin/npx")

    seeded = mcp_registry._seed_defaults()
    ids = {s["id"] for s in seeded}
    assert {"audit", "emailer", "web_search", "memory", "overseerr"}.issubset(ids)

    # List / Upsert / Toggle / Delete
    listed = mcp_registry.list_servers()
    assert len(listed) >= 3
    upserted = mcp_registry.upsert_server(n1)
    assert upserted["id"] == "local-http"
    mcp_registry.upsert_server(n2)
    toggled = mcp_registry.set_server_enabled("local-http", False)
    assert toggled and toggled["enabled"] is False
    assert mcp_registry.set_server_enabled("missing-id", True) is None

    # Build SDK configs (local-http disabled, stdio enabled, extra_ids brings local-http in)
    cfgs_default = mcp_registry.build_enabled_sdk_configs()
    assert any(getattr(c, "command", None) == "python3" for c in cfgs_default)
    cfgs_extra = mcp_registry.build_enabled_sdk_configs(extra_ids=["local-http"])
    assert len(cfgs_extra) == len(cfgs_default) + 1

    assert mcp_registry.delete_server("local-http") is True
    assert mcp_registry.delete_server("local-http") is False

    # import_mcp_json_config
    imported = mcp_registry.import_mcp_json_config(
        {
            "mcpServers": {
                "RemoteOne": {"url": "https://mcp.example.com/sse", "headers": {"X-A": "1"}},
                "CmdOne": {"command": "node", "args": ["srv.js"], "env": {"PORT": "9000"}},
            }
        },
        source_path="/tmp/mcp.json",
        auto_enable=True,
    )
    assert len(imported) == 2
    assert all(s["enabled"] for s in imported)

    # scan_directories (json + python mcp script)
    scan_root = tmp_path / "scan"
    scan_root.mkdir()
    (scan_root / ".mcp.json").write_text(
        json.dumps({"mcpServers": {"ScannedSrv": {"command": "python3", "args": ["run.py"]}}})
    )
    mcp_script = scan_root / "custom_mcp.py"
    mcp_script.write_text("from mcp.server.fastmcp import FastMCP\nmcp = FastMCP('custom')\n")
    non_mcp = scan_root / "helper_mcp.py"
    non_mcp.write_text("print('not mcp')\n")

    assert mcp_registry._looks_like_mcp_script(mcp_script) is True
    assert mcp_registry._looks_like_mcp_script(non_mcp) is False

    res = mcp_registry.scan_directories([str(scan_root)])
    assert res["scanned_dirs"] == [str(scan_root)]
    assert res["found_count"] >= 2
    assert any("custom" in s["name"].lower() or "scanned" in s["name"].lower() for s in res["added"])
