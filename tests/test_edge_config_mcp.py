"""Edge-case tests pushing config and mcp_registry toward 100% line coverage."""

from __future__ import annotations

import json
from pathlib import Path

from app import config, db, mcp_registry


# ------------------------------------------------------------------ config
def test_default_workspace_falls_back_when_no_candidate_dirs(monkeypatch, tmp_path):
    monkeypatch.delenv("AGY_DEFAULT_WORKSPACE", raising=False)
    monkeypatch.setattr(config, "get_default_workspaces", lambda: [str(tmp_path / "missing")])
    real_is_dir = Path.is_dir
    monkeypatch.setattr(Path, "is_dir", lambda self: False if str(self) == "/workspace" else real_is_dir(self))
    monkeypatch.setenv("HOME", str(tmp_path))
    assert config.get_default_workspace() == str(tmp_path)


def test_load_config_tolerates_bad_inputs(monkeypatch, tmp_path):
    bad = tmp_path / "bad.json"
    bad.write_text("{not json")
    monkeypatch.setenv("AGY_LOCAL_CONFIG", str(bad))
    monkeypatch.delenv("LLM_PROVIDER", raising=False)
    monkeypatch.setenv("STRATA_HOST", "10.1.1.1")
    monkeypatch.setenv("LLM_COMPACTION_THRESHOLD", "not-int")
    monkeypatch.setenv("LLM_EXTRA_HEADERS", "{broken")
    monkeypatch.setenv("UPSTREAM_API_KEY", "up-key")
    cfg = config.load_config()
    # Bad JSON file ignored -> STRATA_HOST alone selects strata
    assert cfg["provider"]["type"] == "strata"
    assert cfg["desktop"]["host"] == "10.1.1.1"
    assert cfg["strata"]["api_key"] == "up-key"
    assert cfg["provider"]["compaction_token_threshold"] == config.DEFAULT_CONFIG["provider"].get("compaction_token_threshold")

    # Non-dict JSON headers are ignored too
    monkeypatch.setenv("LLM_EXTRA_HEADERS", '["a", "b"]')
    assert config.load_config()["provider"].get("extra_headers") == config.DEFAULT_CONFIG["provider"].get("extra_headers")


def test_load_config_db_overlay_bad_values_and_strata_key(monkeypatch):
    for k in ("AGY_LOCAL_CONFIG", "LLM_PROVIDER", "STRATA_HOST", "LLM_COMPACTION_THRESHOLD", "LLM_EXTRA_HEADERS"):
        monkeypatch.delenv(k, raising=False)
    db.set_setting(
        "llm_connection",
        {
            "type": "strata",
            "base_url": "http://127.0.0.1:1/v1",
            "api_key": "strata-key",
            "model": "  ",
            "extra_headers": {"X-A": 1},
            "compaction_token_threshold": "abc",
            "strata_host": "1.2.3.4",
            "strata_port": "not-a-port",
            "wol_broadcasts": [" 10.0.0.255 ", " "],
        },
    )
    cfg = config.load_config()
    assert cfg["strata"]["api_key"] == "strata-key"
    assert cfg["provider"]["model"] == "auto"
    assert cfg["provider"]["extra_headers"] == {"X-A": "1"}
    assert cfg["desktop"]["host"] == "1.2.3.4"
    assert cfg["desktop"]["wol_broadcasts"] == ["10.0.0.255"]
    assert cfg["proxy"]["direct_url"] == f"http://1.2.3.4:{cfg['desktop']['port']}/v1"


def test_load_config_survives_db_failure(monkeypatch):
    def boom(*a, **kw):
        raise RuntimeError("db locked")

    monkeypatch.setattr(db, "get_setting", boom)
    cfg = config.load_config()
    assert "provider" in cfg


# ------------------------------------------------------------------ mcp_registry
def test_default_scan_dirs_appends_distinct_scripts_dir(monkeypatch, tmp_path):
    ws = tmp_path / "ws"
    scripts = tmp_path / "scripts"
    ws.mkdir()
    scripts.mkdir()
    monkeypatch.setenv("AGY_WORKSPACES", str(ws))
    monkeypatch.setenv("AGY_SCRIPTS_DIR", str(scripts))
    assert mcp_registry.default_scan_dirs() == [str(ws), str(scripts)]


def test_normalize_invalid_transport_and_non_list_args():
    n = mcp_registry.normalize_server({"transport": "websocket", "args": 42, "env": "bad", "label": "Lbl"})
    assert n["transport"] == "stdio" and n["args"] == [] and n["env"] == {} and n["name"] == "Lbl"
    assert mcp_registry._slugify("!!!") == "mcp-server"


def test_seed_defaults_overseerr_default_urls(monkeypatch, tmp_path):
    for k in ("AGY_AUDIT_MCP_PATH", "AGY_EMAILER_MCP_PATH", "AGY_WEB_SEARCH_MCP_PATH", "AGY_AGENT_NOTES_MCP_PATH"):
        monkeypatch.setenv(k, str(tmp_path / "nope.py"))
    monkeypatch.setattr(mcp_registry.shutil, "which", lambda c: None)
    monkeypatch.delenv("AGY_OVERSEERR_URL", raising=False)
    monkeypatch.setenv("AGY_ENABLE_OVERSEERR", "true")
    monkeypatch.setenv("IN_DOCKER", "1")
    items = mcp_registry._seed_defaults()
    assert [i["id"] for i in items] == ["overseerr"]
    assert items[0]["url"] == "http://host.docker.internal:8085/mcp"
    monkeypatch.setenv("IN_DOCKER", "0")
    assert mcp_registry._seed_defaults()[0]["url"] == "http://127.0.0.1:8085/mcp"

    # web search URL selection inside docker
    sp = tmp_path / "ws_mcp.py"
    sp.write_text("x")
    monkeypatch.setenv("AGY_WEB_SEARCH_MCP_PATH", str(sp))
    monkeypatch.delenv("AGY_SEARXNG_URL", raising=False)
    monkeypatch.setenv("IN_DOCKER", "1")
    ws = next(i for i in mcp_registry._seed_defaults() if i["id"] == "web_search")
    assert ws["env"]["SEARXNG_URL"] == "http://searxng:8080"


def test_seed_defaults_agent_notes_toggle(monkeypatch, tmp_path):
    notes_py = tmp_path / "agent_notes_mcp.py"
    notes_py.write_text("x")
    monkeypatch.setenv("AGY_AGENT_NOTES_MCP_PATH", str(notes_py))
    monkeypatch.setenv("AGY_ENABLE_AGENT_NOTES", "1")
    item = next(i for i in mcp_registry._seed_defaults() if i["id"] == "agent_notes")
    assert item["enabled"] is True
    assert item["args"] == [str(notes_py)]
    assert "secret_store" in item["description"]
    monkeypatch.setenv("AGY_ENABLE_AGENT_NOTES", "0")
    item = next(i for i in mcp_registry._seed_defaults() if i["id"] == "agent_notes")
    assert item["enabled"] is False


def test_upsert_replaces_existing_and_save_dedupes():
    db.set_setting(mcp_registry.REGISTRY_KEY, [])
    mcp_registry.upsert_server({"id": "a", "command": "x"})
    mcp_registry.upsert_server({"id": "a", "command": "y"})
    servers = mcp_registry.list_servers()
    assert len(servers) == 1 and servers[0]["command"] == "y"
    out = mcp_registry.save_servers([{"id": "b", "command": "1"}, {"id": "b", "command": "2"}])
    assert out == [mcp_registry.normalize_server({"id": "b", "command": "2"})]


def test_import_json_skips_invalid_entries():
    class NotDict:
        def get(self, key, default=None):
            return None

    assert mcp_registry.import_mcp_json_config(NotDict()) == []  # type: ignore[arg-type]
    res = mcp_registry.import_mcp_json_config({"bad": "str", "empty": {}, "ok": {"command": "node"}})
    assert [r["id"] for r in res] == ["ok"] and res[0]["description"] == "Imported JSON" and res[0]["source"] == "manual"


def test_looks_like_mcp_script_unreadable(tmp_path):
    d = tmp_path / "dir_mcp.py"
    d.mkdir()
    assert mcp_registry._looks_like_mcp_script(d) is False


def test_scan_directories_edge_cases(monkeypatch, tmp_path):
    db.set_setting(mcp_registry.REGISTRY_KEY, [])
    root = tmp_path / "root"
    (root / "node_modules").mkdir(parents=True)
    (root / "node_modules" / "skip_mcp.js").write_text("McpServer")
    (root / "mcp.json").write_text("{broken")
    (root / "mcp_servers.json").write_text("[1, 2]")
    (root / "server_mcp.mjs").write_text("import { McpServer } from '@modelcontextprotocol/sdk'")
    (root / "notes.txt").write_text("FastMCP")

    res = mcp_registry.scan_directories([str(tmp_path / "missing"), str(root)])
    names = [a["command"] for a in res["added"]]
    assert names == ["node"] and res["found_count"] == 1

    # Re-scan: nothing new added and save is skipped; default dirs path via get_scan_dirs
    monkeypatch.setattr(mcp_registry, "get_scan_dirs", lambda: [str(root)])
    res2 = mcp_registry.scan_directories()
    assert res2["added_count"] == 0


def test_build_sdk_configs_skips_incomplete_servers():
    db.set_setting(
        mcp_registry.REGISTRY_KEY,
        [
            {"id": "h", "transport": "http", "url": "", "enabled": True},
            {"id": "s", "transport": "stdio", "command": "", "enabled": True},
            {"id": "ok", "transport": "stdio", "command": "python3", "enabled": True},
        ],
    )
    cfgs = mcp_registry.build_enabled_sdk_configs()
    assert len(cfgs) == 1 and cfgs[0].name == "ok"
