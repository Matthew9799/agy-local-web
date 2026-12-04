"""Standardized MCP server registry, directory scanner, and Antigravity SDK config builder."""

from __future__ import annotations

import json
import os
import re
import shutil
from pathlib import Path
from typing import Any

from google.antigravity import types

from . import db
from .config import get_default_workspaces, get_scripts_dir

REGISTRY_KEY = "mcp_registry"
SCAN_DIRS_KEY = "mcp_scan_dirs"


def default_scan_dirs() -> list[str]:
    dirs: list[str] = []
    for w in get_default_workspaces():
        if w and Path(w).is_dir() and w not in dirs:
            dirs.append(w)
    sdir = get_scripts_dir()
    if sdir and str(sdir) not in dirs:
        dirs.append(str(sdir))
    return dirs or ["/workspace"]


def get_scan_dirs() -> list[str]:
    saved = db.get_setting(SCAN_DIRS_KEY)
    if isinstance(saved, list):
        return [str(p).strip() for p in saved if str(p).strip()]
    return default_scan_dirs()


def set_scan_dirs(dirs: list[str]) -> list[str]:
    cleaned: list[str] = []
    for d in dirs:
        s = str(d).strip()
        if s and s not in cleaned:
            cleaned.append(s)
    db.set_setting(SCAN_DIRS_KEY, cleaned)
    return cleaned


def _slugify(val: str) -> str:
    s = re.sub(r"[^a-zA-Z0-9_-]+", "-", val.strip().lower()).strip("-")
    return s[:48] or "mcp-server"


def normalize_server(raw: dict[str, Any]) -> dict[str, Any]:
    transport = str(raw.get("transport") or raw.get("kind") or ("http" if raw.get("url") else "stdio")).strip().lower()
    if transport not in ("stdio", "http"):
        transport = "stdio"
    name = str(raw.get("name") or raw.get("label") or raw.get("id") or "MCP Server").strip()
    sid = _slugify(str(raw.get("id") or name))
    args = raw.get("args")
    if isinstance(args, str):
        args = [a for a in args.split() if a]
    elif not isinstance(args, list):
        args = []
    env = raw.get("env") if isinstance(raw.get("env"), dict) else {}
    return {
        "id": sid,
        "name": name,
        "transport": transport,
        "command": str(raw.get("command") or "").strip(),
        "args": [str(a) for a in args],
        "url": str(raw.get("url") or "").strip(),
        "env": {str(k): str(v) for k, v in env.items() if str(k).strip()},
        "description": str(raw.get("description") or "").strip(),
        "enabled": bool(raw.get("enabled", False)),
        "source": str(raw.get("source") or "manual").strip(),
        "source_path": str(raw.get("source_path") or "").strip(),
    }


def _seed_defaults() -> list[dict[str, Any]]:
    items: list[dict[str, Any]] = []
    audit_path = Path(os.environ.get("AGY_AUDIT_MCP_PATH", "/home/matt/audit_mcp.py"))
    if audit_path.exists():
        items.append(normalize_server({
            "id": "audit",
            "name": "Server Audit MCP",
            "transport": "stdio",
            "command": "python3",
            "args": [str(audit_path)],
            "description": "Docker, systemd, disk & host diagnostics",
            "enabled": False,
            "source": "builtin",
            "source_path": str(audit_path),
        }))
    emailer_path = Path(os.environ.get("AGY_EMAILER_MCP_PATH", "/home/matt/emailer_mcp.py"))
    if emailer_path.exists():
        items.append(normalize_server({
            "id": "emailer",
            "name": "Gmail Emailer",
            "transport": "stdio",
            "command": "python3",
            "args": [str(emailer_path)],
            "description": "Email Matt via Gmail SMTP: send_email, preview_email, mailer_status, mailer_log",
            "enabled": os.environ.get("AGY_ENABLE_EMAILER", "0") in ("1", "true", "yes"),
            "source": "builtin",
            "source_path": str(emailer_path),
        }))
    search_path = Path(os.environ.get("AGY_WEB_SEARCH_MCP_PATH", "/home/matt/web_search_mcp.py"))
    if search_path.exists():
        # Inside the container, "localhost" is the container's own loopback. SearXNG
        # runs as a sibling container on the shared bridge, so use Docker's embedded
        # DNS name. (host.docker.internal does not work here: this container is on a
        # custom bridge whose gateway is not the host's routable interface, and UFW
        # denies that incoming traffic.)
        searx_url = (
            os.environ.get("AGY_SEARXNG_URL")
            or ("http://searxng:8080" if os.environ.get("IN_DOCKER") == "1" else "http://localhost:8080")
        )
        items.append(normalize_server({
            "id": "web_search",
            "name": "Web Search (SearXNG)",
            "transport": "stdio",
            "command": "python3",
            "args": [str(search_path)],
            "env": {"SEARXNG_URL": searx_url},
            "description": "Local SearXNG search + page fetch: web_search, web_fetch, search_engines, search_history",
            "enabled": os.environ.get("AGY_ENABLE_WEB_SEARCH", "0") in ("1", "true", "yes"),
            "source": "builtin",
            "source_path": str(search_path),
        }))
    notes_path = Path(os.environ.get("AGY_AGENT_NOTES_MCP_PATH", "/home/matt/agent_notes_mcp.py"))
    if notes_path.exists():
        items.append(normalize_server({
            "id": "agent_notes",
            "name": "Agent Notes & Secrets",
            "transport": "stdio",
            "command": "python3",
            "args": [str(notes_path)],
            "description": (
                "SQLite-backed durable memory: note_store/note_search/note_recent/note_delete for "
                "learnings, secret_store/secret_list/secret_get/secret_delete for encrypted API keys & "
                "DB credentials (Fernet, key file never exposed)"
            ),
            "enabled": os.environ.get("AGY_ENABLE_AGENT_NOTES", "0") in ("1", "true", "yes"),
            "source": "builtin",
            "source_path": str(notes_path),
        }))
    if shutil.which("npx"):
        items.append(normalize_server({
            "id": "memory",
            "name": "Knowledge Graph Memory",
            "transport": "stdio",
            "command": "npx",
            "args": ["-y", "@modelcontextprotocol/server-memory"],
            "description": "@modelcontextprotocol/server-memory",
            "enabled": False,
            "source": "builtin",
        }))
    if os.environ.get("AGY_ENABLE_OVERSEERR", "0") in ("1", "true", "yes") or os.environ.get("AGY_OVERSEERR_URL"):
        url = os.environ.get("AGY_OVERSEERR_URL", "").strip()
        if not url:
            host = "host.docker.internal" if os.environ.get("IN_DOCKER") == "1" else "127.0.0.1"
            url = f"http://{host}:8085/mcp"
        items.append(normalize_server({
            "id": "overseerr",
            "name": "Overseerr MCP",
            "transport": "http",
            "url": url,
            "description": "Media requests & availability",
            "enabled": False,
            "source": "builtin",
        }))
    return items


def list_servers() -> list[dict[str, Any]]:
    saved = db.get_setting(REGISTRY_KEY)
    if isinstance(saved, list):
        return [normalize_server(x) for x in saved if isinstance(x, dict)]
    seeded = _seed_defaults()
    db.set_setting(REGISTRY_KEY, seeded)
    return seeded


def save_servers(servers: list[dict[str, Any]]) -> list[dict[str, Any]]:
    norm = [normalize_server(x) for x in servers]
    # Deduplicate by id (last write wins)
    by_id: dict[str, dict[str, Any]] = {}
    for s in norm:
        by_id[s["id"]] = s
    out = list(by_id.values())
    db.set_setting(REGISTRY_KEY, out)
    return out


def upsert_server(raw: dict[str, Any]) -> dict[str, Any]:
    item = normalize_server(raw)
    servers = list_servers()
    replaced = False
    for i, s in enumerate(servers):
        if s["id"] == item["id"]:
            servers[i] = item
            replaced = True
            break
    if not replaced:
        servers.append(item)
    save_servers(servers)
    return item


def set_server_enabled(server_id: str, enabled: bool) -> dict[str, Any] | None:
    servers = list_servers()
    target = None
    for s in servers:
        if s["id"] == server_id:
            s["enabled"] = bool(enabled)
            target = s
            break
    if target is not None:
        save_servers(servers)
    return target


def delete_server(server_id: str) -> bool:
    servers = list_servers()
    kept = [s for s in servers if s["id"] != server_id]
    if len(kept) == len(servers):
        return False
    save_servers(kept)
    return True


def import_mcp_json_config(data: dict[str, Any], source_path: str = "", auto_enable: bool = False) -> list[dict[str, Any]]:
    """Import standard {"mcpServers": { name: { command, args, env } | { url } }} JSON."""
    imported: list[dict[str, Any]] = []
    block = data.get("mcpServers") if isinstance(data.get("mcpServers"), dict) else data
    if not isinstance(block, dict):
        return imported
    for key, val in block.items():
        if not isinstance(val, dict):
            continue
        if not (val.get("command") or val.get("url")):
            continue
        entry = normalize_server({
            "id": key,
            "name": val.get("name") or key,
            "transport": "http" if val.get("url") else "stdio",
            "command": val.get("command", ""),
            "args": val.get("args", []),
            "url": val.get("url", ""),
            "env": val.get("env", {}),
            "description": val.get("description") or (f"Imported from {Path(source_path).name}" if source_path else "Imported JSON"),
            "enabled": auto_enable,
            "source": "scanned" if source_path else "manual",
            "source_path": source_path,
        })
        imported.append(entry)
    return imported


def _looks_like_mcp_script(fp: Path) -> bool:
    try:
        head = fp.read_text(encoding="utf-8", errors="ignore")[:4096]
    except Exception:
        return False
    markers = ("FastMCP", "from mcp", "import mcp", "@modelcontextprotocol/sdk", "McpServer", "mcp.server")
    return any(m in head for m in markers)


def scan_directories(dirs: list[str] | None = None, *, max_depth: int = 3) -> dict[str, Any]:
    """Scan selected directories for mcp.json configs and MCP server scripts, importing new ones."""
    scan_list = dirs if dirs is not None else get_scan_dirs()
    existing = list_servers()
    existing_ids = {s["id"] for s in existing}
    existing_paths = {s.get("source_path") for s in existing if s.get("source_path")}
    discovered: list[dict[str, Any]] = []
    added: list[dict[str, Any]] = []
    skip_dirs = {".git", "node_modules", "__pycache__", ".venv", "venv", "dist", "build", ".cache"}

    for d_str in scan_list:
        root = Path(d_str)
        if not root.is_dir():
            continue
        root_depth = len(root.parts)
        for dirpath, dirnames, filenames in os.walk(root):
            cur = Path(dirpath)
            depth = len(cur.parts) - root_depth
            dirnames[:] = [dn for dn in dirnames if dn not in skip_dirs and not dn.startswith(".") and depth < max_depth]
            for fn in filenames:
                fp = cur / fn
                low = fn.lower()
                # 1. Standard MCP JSON configs
                if low in ("mcp.json", ".mcp.json", "mcp_servers.json", "mcp-config.json"):
                    try:
                        parsed = json.loads(fp.read_text(encoding="utf-8"))
                        if isinstance(parsed, dict):
                            for entry in import_mcp_json_config(parsed, source_path=str(fp)):
                                discovered.append(entry)
                    except Exception:
                        pass
                # 2. Python / Node MCP server scripts
                elif ("mcp" in low) and low.endswith((".py", ".js", ".mjs")):
                    if _looks_like_mcp_script(fp):
                        cmd = "python3" if low.endswith(".py") else "node"
                        stem = fp.stem
                        entry = normalize_server({
                            "id": stem,
                            "name": stem.replace("_", " ").replace("-", " ").title(),
                            "transport": "stdio",
                            "command": cmd,
                            "args": [str(fp)],
                            "description": f"Auto-discovered MCP script ({fp})",
                            "enabled": False,
                            "source": "scanned",
                            "source_path": str(fp),
                        })
                        discovered.append(entry)

    for item in discovered:
        if item["id"] not in existing_ids and (not item["source_path"] or item["source_path"] not in existing_paths):
            existing.append(item)
            existing_ids.add(item["id"])
            if item["source_path"]:
                existing_paths.add(item["source_path"])
            added.append(item)

    if added:
        save_servers(existing)

    return {
        "scanned_dirs": scan_list,
        "found_count": len(discovered),
        "added_count": len(added),
        "added": added,
        "servers": existing,
    }


def build_enabled_sdk_configs(extra_ids: list[str] | None = None) -> list[Any]:
    """Build Antigravity SDK MCP configs for all enabled servers in the registry."""
    servers = list_servers()
    extra_set = set(extra_ids or [])
    out: list[Any] = []
    for s in servers:
        if not (s.get("enabled") or s["id"] in extra_set):
            continue
        if s["transport"] == "http" and s.get("url"):
            out.append(types.McpStreamableHttpServer(name=s["id"], url=s["url"]))
        elif s["transport"] == "stdio" and s.get("command"):
            kwargs: dict[str, Any] = {"name": s["id"], "command": s["command"], "args": s.get("args") or []}
            if s.get("env"):
                kwargs["env"] = s["env"]
            out.append(types.McpStdioServer(**kwargs))
    return out
