"""Persistent Antigravity SDK Agent session manager with LiveTurn reconnection, message queuing, approvals, MCP, personas, and cloud fallback."""

from __future__ import annotations

import asyncio
import json
import os
import re
import shlex
import shutil
import threading
import time
import uuid
from collections import deque
from contextvars import ContextVar
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, AsyncIterator

from google.antigravity import Agent, LocalAgentConfig, LocalOpenAIAgentConfig, types
from google.antigravity.hooks import hooks as hooks_mod
from google.antigravity.hooks import policy

from . import db, mcp_registry, providers, push, strata
from .config import get_default_workspace, get_host_user, host_exec_available, load_config, load_config_cached

SDK_SAVE_DIR = Path(os.environ.get("AGY_WEB_SDK_DIR", "/data/sdk_sessions"))
USAGE_LOG_PATH = Path(os.environ.get("AGY_USAGE_LOG", "/var/log/mcp-agents/usage.jsonl"))

# Last engine context size observed from any status probe (ContextVar: the
# turn path sets it right after get_full_status, sessions capture it at
# creation, and warm turns read sess.context_native instead of re-probing).
_last_known_ctx_native: "ContextVar[int | None]" = ContextVar("agy_ctx_native", default=None)


def get_gemini_api_key() -> str:
    cfg_saved = db.get_setting("llm_connection")
    if isinstance(cfg_saved, dict) and cfg_saved.get("type") == "gemini" and cfg_saved.get("api_key"):
        return str(cfg_saved["api_key"]).strip()
    return str(db.get_setting("gemini_api_key", "") or os.environ.get("GEMINI_API_KEY", "") or "").strip()


def available_mcp_servers() -> list[dict[str, Any]]:
    return mcp_registry.list_servers()


def _build_mcp_configs(selected_ids: list[str]) -> list[Any]:
    return mcp_registry.build_enabled_sdk_configs(selected_ids)


def _estimate_prefill_eta(prefill_toks: int, is_cold_resume: bool) -> tuple[int, int]:
    """Estimate prefill ETA (seconds) and learned tok/s from live usage.jsonl telemetry."""
    large_rates: list[float] = []
    warm_latencies: list[float] = []
    if USAGE_LOG_PATH.exists():
        try:
            size = USAGE_LOG_PATH.stat().st_size
            with USAGE_LOG_PATH.open("rb") as f:
                f.seek(max(0, size - 16384))
                lines = [ln for ln in f.read().decode("utf-8", errors="replace").splitlines() if ln.strip()]
            for ln in lines[-30:]:
                try:
                    u = json.loads(ln)
                except ValueError:
                    continue
                pn = float(u.get("prompt_n") or 0)
                pms = float(u.get("prompt_ms") or 0)
                if pn <= 0 or pms <= 0:
                    continue
                secs = pms / 1000.0
                if pn >= 1000:
                    large_rates.append(pn / secs)
                elif pn >= 50:
                    warm_latencies.append(secs)
        except Exception:
            pass

    if large_rates:
        large_rates.sort()
        tps = large_rates[len(large_rates) // 2]
    else:
        tps = 1300.0  # sensible fallback for modern local GPUs

    if warm_latencies:
        warm_latencies.sort()
        base_s = warm_latencies[len(warm_latencies) // 2]
    else:
        base_s = 1.2

    if is_cold_resume:
        est_s = base_s + (prefill_toks / max(100.0, tps))
    else:
        # Warm KV-cached turn: mostly fixed overhead + small delta prefill
        est_s = base_s + (max(0, prefill_toks - 200) / max(200.0, tps * 0.7))

    return max(1, min(300, int(round(est_s)))), int(round(tps))


def _estimate_compaction_eta() -> int:
    """Estimate compaction pass duration (seconds) using real generation speed from usage.jsonl."""
    gen_rates: list[float] = []
    if USAGE_LOG_PATH.exists():
        try:
            size = USAGE_LOG_PATH.stat().st_size
            with USAGE_LOG_PATH.open("rb") as f:
                f.seek(max(0, size - 16384))
                lines = [ln for ln in f.read().decode("utf-8", errors="replace").splitlines() if ln.strip()]
            for ln in lines[-25:]:
                try:
                    u = json.loads(ln)
                except ValueError:
                    continue
                pps = float(u.get("predicted_per_second") or 0)
                if pps > 5:
                    gen_rates.append(pps)
        except Exception:
            pass
    gen_tps = sorted(gen_rates)[len(gen_rates) // 2] if gen_rates else 60.0
    # Typical compaction summarizes into ~900-1400 output tokens + ~2s prefill overhead
    return max(5, min(120, int(round(2.5 + (1150.0 / max(10.0, gen_tps))))))


def _read_last_usage() -> tuple[int, dict[str, Any] | None]:
    if not USAGE_LOG_PATH.exists():
        return 0, None
    try:
        size = USAGE_LOG_PATH.stat().st_size
        if size == 0:
            return 0, None
        with USAGE_LOG_PATH.open("rb") as f:
            f.seek(max(0, size - 4096))
            lines = [ln for ln in f.read().decode("utf-8", errors="replace").splitlines() if ln.strip()]
        if not lines:
            return size, None
        return size, json.loads(lines[-1])
    except Exception:
        return 0, None


_USAGE_WRITE_LOCK = threading.Lock()


def _append_usage_row(row: dict[str, Any]) -> None:
    """Append one telemetry row to usage.jsonl (app-side writer).

    The external proxy used to write usage.jsonl but stopped; without rows the
    prefill/compaction ETA estimators fall back to generic defaults and the
    context pill loses its usage_log source. The turn path reconstructs the
    same schema from ChatResponse.usage_metadata and appends here, so the
    learned tok/s and warm-latency stats stay alive. Best-effort: never raise.
    """
    try:
        USAGE_LOG_PATH.parent.mkdir(parents=True, exist_ok=True)
        line = json.dumps(row, ensure_ascii=False)
        with _USAGE_WRITE_LOCK:
            with USAGE_LOG_PATH.open("a", encoding="utf-8") as f:
                f.write(line + "\n")
    except Exception:
        pass


@dataclass
class PendingApproval:
    approval_id: str
    conversation_id: str
    name: str
    args: dict[str, Any]
    future: asyncio.Future[bool]
    kind: str = "tool"
    diff: str = ""
    created_at: float = field(default_factory=time.time)


@dataclass
class LiveTurn:
    conversation_id: str
    prompt: str
    events: list[tuple[str, dict[str, Any]]] = field(default_factory=list)
    subscribers: set[asyncio.Queue[tuple[str, dict[str, Any]] | None]] = field(default_factory=set)
    done: bool = False
    task: asyncio.Task[None] | None = None
    running_tools: int = 0
    interrupt_for_queue: bool = False
    interrupted_for_queue: bool = False
    approvals_log: list[dict[str, Any]] = field(default_factory=list)

    def emit(self, event: str, data: dict[str, Any]) -> None:
        item = (event, data)
        self.events.append(item)
        for q in list(self.subscribers):
            q.put_nowait(item)

    def finish(self) -> None:
        self.done = True
        for q in list(self.subscribers):
            q.put_nowait(None)


@dataclass
class ActiveSession:
    conversation_id: str
    agent: Agent
    workspace: str
    backend: str
    proxy_mode: str
    model: str
    persona_id: str
    lightweight: bool
    allow_all_tools: bool
    allow_outside_reads: bool
    review_file_edits: bool
    mcp_servers: tuple[str, ...]
    provider_sig: str = ""
    context_native: int | None = None
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    active_response: Any = None
    live_turn: LiveTurn | None = None


def _is_file_modify_tool(name: str) -> bool:
    n = name.lower()
    return any(k in n for k in ("write", "edit", "replace", "delete", "patch", "create_file", "remove_file"))


def _compute_approval_diff(tool_name: str, args: dict[str, Any], workspace: str) -> str:
    """Build a compact unified diff comparing existing file on disk vs proposed edit."""
    import difflib

    raw_path = args.get("path") or args.get("Path") or args.get("TargetFile") or args.get("file_path") or ""
    if not raw_path or not isinstance(raw_path, str):
        return ""
    p = Path(raw_path)
    if not p.is_absolute():
        p = Path(workspace) / p

    old_text = ""
    existed = False
    if p.exists() and p.is_file():
        try:
            old_text = p.read_text(encoding="utf-8", errors="replace")
            existed = True
        except Exception:
            return ""

    new_text: str | None = None
    # 1. Full file write / overwrite
    if isinstance(args.get("Content"), str) or isinstance(args.get("content"), str) or isinstance(args.get("CodeContent"), str):
        content = args.get("Content") if isinstance(args.get("Content"), str) else (
            args.get("content") if isinstance(args.get("content"), str) else args.get("CodeContent", "")
        )
        if args.get("Append") or args.get("append"):
            new_text = old_text + content
        else:
            new_text = content
    # 2. Single Target -> Replacement edit
    elif isinstance(args.get("Target"), str) and isinstance(args.get("Replacement"), str):
        tgt = args["Target"]
        rep = args["Replacement"]
        if tgt in old_text:
            new_text = old_text.replace(tgt, rep)
    elif isinstance(args.get("TargetContent"), str) and isinstance(args.get("ReplacementContent"), str):
        tgt = args["TargetContent"]
        rep = args["ReplacementContent"]
        if tgt in old_text:
            new_text = old_text.replace(tgt, rep, 1)
    # 3. Multi-edit list
    elif isinstance(args.get("Edits"), list) or isinstance(args.get("ReplacementChunks"), list):
        chunks = args.get("Edits") or args.get("ReplacementChunks") or []
        candidate = old_text
        changed = False
        for ch in chunks:
            if not isinstance(ch, dict):
                continue
            tgt = ch.get("Target") or ch.get("TargetContent")
            rep = ch.get("Replacement") if "Replacement" in ch else ch.get("ReplacementContent")
            if isinstance(tgt, str) and isinstance(rep, str) and tgt in candidate:
                candidate = candidate.replace(tgt, rep, 1)
                changed = True
        if changed:
            new_text = candidate
    # 4. File delete
    elif "delete" in tool_name.lower() or "remove" in tool_name.lower():
        new_text = ""

    if new_text is None:
        return ""

    diff_lines = list(difflib.unified_diff(
        old_text.splitlines(keepends=True),
        new_text.splitlines(keepends=True),
        fromfile=f"a/{p.name}" if existed else "/dev/null",
        tofile=f"b/{p.name}",
        n=3,
    ))
    return "".join(diff_lines)[:20000]


_CONV_FLAGS_CACHE: dict[str, tuple[float, dict[str, Any] | None]] = {}
_CONV_FLAGS_TTL = 2.0
_MCP_SCAN_LAST_TS: float = 0.0
_MCP_SCAN_MIN_INTERVAL = 120.0


def _conv_flags_cached(cid: str) -> dict[str, Any] | None:
    """Cached per-conversation approval flags (allow_all_tools / review_file_edits).

    The pre-tool-call hook runs on EVERY tool invocation; previously each one
    hit SQLite just to re-read the same two booleans. A 2s TTL keeps UI
    toggles near-instantly effective without the per-call query cost.
    """
    now = time.monotonic()
    hit = _CONV_FLAGS_CACHE.get(cid)
    if hit is not None and now - hit[0] < _CONV_FLAGS_TTL:
        return hit[1]
    conv = db.get_conversation(cid)
    flags = {
        "allow_all_tools": conv["allow_all_tools"],
        "review_file_edits": conv.get("review_file_edits", True),
    } if conv else None
    _CONV_FLAGS_CACHE[cid] = (now, flags)
    return flags


def _maybe_trigger_mcp_scan() -> None:
    """Throttled background MCP directory scan after file-modify tool calls.

    Previously EVERY file edit kicked off a full os.walk of all scan dirs —
    heavy I/O contention during agentic turns. 120s cooldown is plenty: the
    scan only auto-imports newly discovered MCP server scripts.
    """
    global _MCP_SCAN_LAST_TS
    now = time.monotonic()
    if now - _MCP_SCAN_LAST_TS < _MCP_SCAN_MIN_INTERVAL:
        return
    _MCP_SCAN_LAST_TS = now
    asyncio.create_task(asyncio.to_thread(mcp_registry.scan_directories))


def _build_resume_history(
    conversation_id: str,
    *,
    exclude_message_ids: set[str] | None = None,
    token_budget: int = 80000,
    compact_digest: bool = False,
) -> tuple[str, int, int]:
    """Build a token-budgeted transcript of prior messages (newest-first fit) to hydrate a resumed Agent.

    Returns (formatted_block, included_message_count, estimated_tokens).
    """
    exclude = exclude_message_ids or set()
    msgs = [
        m for m in db.get_messages(conversation_id)
        if m["id"] not in exclude and m.get("status") != "streaming"
    ]
    anchor = db.get_setting(f"compaction_anchor:{conversation_id}")
    if isinstance(anchor, dict) and anchor.get("after_msg_id") and anchor.get("summary"):
        aid = str(anchor["after_msg_id"])
        idx = next((i for i, m in enumerate(msgs) if m["id"] == aid), -1)
        if idx >= 0:
            msgs = [{"role": "assistant", "content": f"[COMPACTED STATE SNAPSHOT]\n{anchor['summary']}", "tools": []}] + msgs[idx + 1:]
    if not msgs:
        return "", 0, 0

    chars_per_tok = 3.3
    max_chars = max(4000, int(token_budget * chars_per_tok))
    selected_rev: list[str] = []
    used_chars = 0

    for m in reversed(msgs):
        role = "USER" if m["role"] == "user" else "ASSISTANT"
        parts: list[str] = [f"### {role}"]
        if m.get("tools"):
            for t in m["tools"]:
                tname = t.get("name", "tool")
                if compact_digest:
                    # For cold /compact, keep only concise 1-line tool records instead of giant outputs
                    targs = json.dumps(t.get("args") or {}, ensure_ascii=False)[:180]
                    terr = (t.get("error") or "")[:160]
                    line = f"[Tool `{tname}` args={targs}" + (f" ERROR={terr}" if terr else " -> ok") + "]"
                else:
                    targs = json.dumps(t.get("args") or {}, ensure_ascii=False)[:600]
                    tres = (t.get("result") or "")[:1500]
                    terr = (t.get("error") or "")[:400]
                    line = f"[Tool `{tname}` args={targs}"
                    if tres:
                        line += f" -> {tres}"
                    if terr:
                        line += f" ERROR={terr}"
                    line += "]"
                parts.append(line)
        content = (m.get("content") or "").strip()
        if content:
            parts.append(content)
        block = "\n".join(parts)
        if used_chars + len(block) + 4 > max_chars:
            # Always include at least the most recent turn clipped if needed
            if not selected_rev:
                selected_rev.append(block[:max_chars])
                used_chars = len(selected_rev[0])
            break
        selected_rev.append(block)
        used_chars += len(block) + 4

    selected = list(reversed(selected_rev))
    omitted = len(msgs) - len(selected)
    header = (
        "The user is resuming an existing conversation. Below is the prior conversation history "
        f"({len(selected)} message(s)"
        + (f", {omitted} older message(s) omitted to stay under the compaction limit" if omitted > 0 else "")
        + "). Continue naturally from this context without repeating prior answers.\n\n"
        "<prior_conversation_history>\n"
    )
    body = "\n\n".join(selected) + "\n</prior_conversation_history>"
    full = header + body
    return full, len(selected), int(len(full) / chars_per_tok)


def _wrap_host_command(cmd: str, workdir: str) -> str:
    """Wrap a shell command to execute in the real host namespaces when host-exec is active."""
    if not host_exec_available():
        return cmd
    default_ws = get_default_workspace()
    cwd = workdir or default_ws
    inner = f"cd {shlex.quote(cwd)} 2>/dev/null || cd {shlex.quote(default_ws)}; {cmd}"
    host_user = get_host_user()
    if host_user:
        return f"nsenter --target 1 --mount --uts --ipc --net --pid -- su -s /bin/bash {shlex.quote(host_user)} -c {shlex.quote(inner)}"
    return f"nsenter --target 1 --mount --uts --ipc --net --pid -- /bin/bash -c {shlex.quote(inner)}"


def _persistent_terminal_note(args: dict[str, Any]) -> str:
    """Hint text so the model actually chains follow-ups through a persistent terminal.

    The harness supports RunPersistent=True (env/shell vars survive between
    run_command calls, returns a TerminalID for reuse via RequestedTerminalID),
    but models frequently forget to pass it back. When a persistent terminal
    exists for this session, append a reminder to tool results context via the
    hook message instead of silently running one-shot shells.
    """
    if not args.get("RunPersistent") and not args.get("run_persistent"):
        return ""
    return (
        "Run this in a persistent terminal and keep the returned TerminalID; "
        "pass it back as RequestedTerminalID on follow-up run_command calls to reuse env/vars."
    )


class AgentManager:
    def __init__(self) -> None:
        self._sessions: dict[str, ActiveSession] = {}
        self._live_turns: dict[str, LiveTurn] = {}
        self._queues: dict[str, deque[str]] = {}
        self._approvals: dict[str, PendingApproval] = {}
        self._turn_gen: dict[str, int] = {}
        self._global_lock = asyncio.Lock()
        self.last_activity_ts: float = time.time()
        self.active_turns: int = 0
        # Per-conversation most-recent persistent terminal id (LRU auto-chaining)
        self._term_lru: dict[str, str] = {}

    def touch_activity(self) -> None:
        self.last_activity_ts = time.time()

    def is_running(self, conversation_id: str) -> bool:
        t = self._live_turns.get(conversation_id)
        return bool(t and not t.done)

    def get_queue(self, conversation_id: str) -> list[str]:
        return list(self._queues.get(conversation_id, ()))

    def clear_queue(self, conversation_id: str) -> None:
        self._queues.pop(conversation_id, None)
        live = self._live_turns.get(conversation_id)
        if live and not live.done:
            live.interrupt_for_queue = False
            live.emit("queue_update", {"queue": []})

    async def _interrupt_for_steering(self, conversation_id: str) -> None:
        sess = self._sessions.get(conversation_id)
        live = self._live_turns.get(conversation_id)
        if not live or live.done or not live.interrupt_for_queue or live.interrupted_for_queue:
            return
        if live.running_tools > 0:
            return
        live.interrupted_for_queue = True
        live.emit("status", {"stage": "steering", "detail": "Switching to your queued message…"})
        if sess and sess.active_response is not None:
            try:
                await sess.active_response.cancel()
            except Exception:
                pass

    def list_pending_approvals(self, conversation_id: str) -> list[dict[str, Any]]:
        out: list[dict[str, Any]] = []
        for pend in list(self._approvals.values()):
            if pend.conversation_id == conversation_id and not pend.future.done():
                out.append({
                    "approval_id": pend.approval_id,
                    "name": pend.name,
                    "args": pend.args,
                    "kind": pend.kind,
                    "diff": pend.diff,
                    "created_at": pend.created_at,
                })
        return out

    def resolve_approval(self, approval_id: str, allow: bool) -> bool:
        pending = self._approvals.pop(approval_id, None)
        if not pending or pending.future.done():
            return False
        pending.future.set_result(bool(allow))
        return True

    async def close_session(self, conversation_id: str) -> None:
        self._queues.pop(conversation_id, None)
        live = self._live_turns.pop(conversation_id, None)
        if live and live.task and not live.task.done():
            live.task.cancel()
        async with self._global_lock:
            sess = self._sessions.pop(conversation_id, None)
        for aid, pend in list(self._approvals.items()):
            if pend.conversation_id == conversation_id:
                self._approvals.pop(aid, None)
                if not pend.future.done():
                    pend.future.set_result(False)
        if sess is not None:
            if sess.active_response is not None:
                try:
                    await sess.active_response.cancel()
                except Exception:
                    pass
            try:
                await sess.agent.__aexit__(None, None, None)
            except Exception:
                pass

    async def close_all(self) -> None:
        async with self._global_lock:
            ids = list(set(self._sessions.keys()) | set(self._live_turns.keys()))
        for cid in ids:
            await self.close_session(cid)

    async def close_idle_sessions(self) -> None:
        """Close cached sessions that do NOT have an active running turn (active turns pick up new config on their next turn)."""
        async with self._global_lock:
            idle_ids = [
                cid for cid in list(self._sessions.keys())
                if not self.is_running(cid)
            ]
        for cid in idle_ids:
            await self.close_session(cid)

    async def cancel_turn(self, conversation_id: str) -> bool:
        self._queues.pop(conversation_id, None)
        # Invalidate any client stream attached to the current turn so it
        # re-syncs from the DB instead of replaying cancelled state.
        self._turn_gen[conversation_id] = self._turn_gen.get(conversation_id, 0) + 1
        for aid, pend in list(self._approvals.items()):
            if pend.conversation_id == conversation_id:
                self._approvals.pop(aid, None)
                if not pend.future.done():
                    pend.future.set_result(False)
        sess = self._sessions.get(conversation_id)
        if sess and sess.active_response is not None:
            try:
                await sess.active_response.cancel()
                return True
            except Exception:
                pass
        live = self._live_turns.get(conversation_id)
        if live and live.task and not live.task.done():
            live.task.cancel()
            return True
        return False

    async def _get_or_create_session(
        self,
        conv: dict[str, Any],
        cfg: dict[str, Any],
        *,
        exclude_message_ids: set[str] | None = None,
        compact_mode: bool = False,
    ) -> tuple[ActiveSession, str, str, tuple[int, int]]:
        cid = conv["id"]
        workspace = conv["workspace"]
        backend = conv.get("backend", "strata")
        proxy_mode = conv["proxy_mode"]
        persona_id = conv.get("persona_id", "default")
        lightweight = bool(conv["lightweight"])
        allow_all_tools = bool(conv["allow_all_tools"])
        allow_outside_reads = bool(conv.get("allow_outside_reads", True))
        review_file_edits = bool(conv.get("review_file_edits", True))
        registry_enabled = [s["id"] for s in mcp_registry.list_servers() if s.get("enabled")]
        mcp_tuple = tuple(sorted(set(conv.get("mcp_servers") or []) | set(registry_enabled)))

        up = providers.get_provider_upstream(cfg)
        active_provider = up["type"]
        use_gemini = (backend == "gemini") or (active_provider == "gemini")
        provider_sig = f"{active_provider}|{up['base_url']}|{bool(up['api_key'])}|{up['model']}"

        if use_gemini:
            api_key = get_gemini_api_key()
            if not api_key:
                raise RuntimeError("Gemini Cloud requires GEMINI_API_KEY (configure it in Settings -> LLM Connection).")
            default_gem_model = up["model"] if (active_provider == "gemini" and up["model"] and up["model"] != "auto") else "gemini-2.5-flash"
            model = conv["model"] if conv["model"] and conv["model"] != "auto" else default_gem_model
            base_url, proxy_name = "gemini-api", "gemini-cloud"
        elif active_provider == "strata":
            base_url, proxy_name = await strata.resolve_proxy_url_cached(cfg, preferred_mode=proxy_mode)
            if proxy_name == "direct" and (up["api_key"] or up["extra_headers"]):
                base_url = providers.get_internal_proxy_base_url()
                proxy_name = "direct-auth"
            st = await strata.ensure_loaded_cached(cfg)
            cfg_model = up["model"] if up["model"] and up["model"] != "auto" else ""
            model = conv["model"] if conv["model"] and conv["model"] != "auto" else (
                cfg_model or st.get("model") or cfg["strata"].get("fallback_model") or "default"
            )
        else:
            # llama_cpp, ollama, lm_studio, openai_compat
            st = await providers.get_unified_status(cfg)
            if not st.get("desktop_reachable"):
                raise RuntimeError(f"{up['label']} at {up['base_url']} is unreachable: {st.get('error') or 'connection failed'}")
            detected = st.get("model") or (st.get("models") or [None])[0]
            cfg_model = up["model"] if up["model"] and up["model"] != "auto" else ""
            model = conv["model"] if conv["model"] and conv["model"] != "auto" else (cfg_model or detected or "default")
            # Always route through internal auth/header proxy when api_key or extra_headers are set (or for remote HTTPS)
            if up["api_key"] or up["extra_headers"] or up["base_url"].startswith("https://"):
                base_url = providers.get_internal_proxy_base_url()
                proxy_name = f"{active_provider}-proxy"
            else:
                base_url = up["base_url"]
                proxy_name = active_provider

        async with self._global_lock:
            existing = self._sessions.get(cid)
            if existing is not None:
                same = (
                    existing.workspace == workspace
                    and existing.backend == backend
                    and existing.proxy_mode == proxy_name
                    and existing.model == model
                    and existing.persona_id == persona_id
                    and existing.lightweight == lightweight
                    and existing.allow_all_tools == allow_all_tools
                    and existing.allow_outside_reads == allow_outside_reads
                    and existing.review_file_edits == review_file_edits
                    and existing.mcp_servers == mcp_tuple
                    and existing.provider_sig == provider_sig
                )
                if same and existing.agent.is_started:
                    return existing, base_url, proxy_name, (0, 0)
                self._sessions.pop(cid, None)
                try:
                    await existing.agent.__aexit__(None, None, None)
                except Exception:
                    pass

        SDK_SAVE_DIR.mkdir(parents=True, exist_ok=True)
        policies = [policy.allow_all()]
        compaction_threshold = cfg["agent"].get("compaction_token_threshold")
        compaction = types.CompactionConfig(token_threshold=int(compaction_threshold)) if compaction_threshold else None

        sess_holder: dict[str, ActiveSession | None] = {"sess": None}
        agent_hooks = []

        @hooks_mod.post_tool_call
        async def live_post_tool_hook(tool_result: types.ToolResult) -> None:
            sess_ref = sess_holder["sess"]
            live_ref = sess_ref.live_turn if sess_ref else None
            if not live_ref:
                return
            tid = tool_result.id or ""
            tname = str(getattr(tool_result.name, "value", tool_result.name))
            res_text = _stringify_result(tool_result.result)
            err_text = str(tool_result.error) if tool_result.error else None
            live_ref.running_tools = max(0, live_ref.running_tools - 1)
            live_ref.emit(
                "tool_result",
                {
                    "id": tid,
                    "name": tname,
                    "status": "error" if err_text else "done",
                    "result": res_text,
                    "error": err_text,
                },
            )
            if _is_file_modify_tool(tname):
                _maybe_trigger_mcp_scan()
            if tname == "run_command" and res_text:
                # Scrape the harness's TerminalID from run_command results so the
                # next run_command call can auto-chain onto this warm terminal.
                m = re.search(r"TerminalID[:\s=]+([A-Za-z0-9_-]+)", res_text)
                if m:
                    self._term_lru[cid] = m.group(1)
            if live_ref.interrupt_for_queue and live_ref.running_tools == 0 and not live_ref.interrupted_for_queue:
                asyncio.create_task(self._interrupt_for_steering(cid))

        agent_hooks.append(live_post_tool_hook)

        @hooks_mod.on_compaction
        async def live_compaction_hook(step: Any) -> None:
            sess_ref = sess_holder["sess"]
            live_ref = sess_ref.live_turn if sess_ref else None
            if not live_ref:
                return
            eta = _estimate_compaction_eta()
            live_ref.emit(
                "compaction",
                {
                    "active": True,
                    "mode": "auto",
                    "eta_secs": eta,
                    "detail": "Auto-compacting conversation context…",
                },
            )

        agent_hooks.append(live_compaction_hook)

        @hooks_mod.pre_tool_call_decide
        async def policy_and_host_hook(tool_call: types.ToolCall) -> hooks_mod.HookResult:
            sess_ref_early = sess_holder["sess"]
            live_ref_early = sess_ref_early.live_turn if sess_ref_early else None
            if live_ref_early and live_ref_early.interrupt_for_queue:
                asyncio.create_task(self._interrupt_for_steering(cid))
                return hooks_mod.HookResult(allow=False, message="Paused to process queued user instruction.")

            tname = str(getattr(tool_call.name, "value", tool_call.name))
            targs = dict(tool_call.args or {})
            is_mod = _is_file_modify_tool(tname)
            # Cached conv flags (2s TTL): tool-heavy turns previously hit SQLite on
            # every single tool call just to re-read the same two booleans.
            conv_flags = _conv_flags_cached(cid)
            cur_allow_all = bool(conv_flags["allow_all_tools"]) if conv_flags is not None else allow_all_tools
            cur_review_edits = bool(conv_flags.get("review_file_edits", True)) if conv_flags is not None else review_file_edits
            needs_approval = (is_mod and (cur_review_edits or not cur_allow_all)) or (not cur_allow_all)

            if needs_approval:
                sess_ref = sess_holder["sess"]
                live_ref = sess_ref.live_turn if sess_ref else None
                if not live_ref:
                    return hooks_mod.HookResult(allow=False, message="No active approval channel")
                aid = uuid.uuid4().hex[:10]
                loop = asyncio.get_running_loop()
                fut: asyncio.Future[bool] = loop.create_future()
                kind = "file_edit" if is_mod else "tool"
                diff_preview = _compute_approval_diff(tname, targs, workspace) if is_mod else ""
                self._approvals[aid] = PendingApproval(
                    approval_id=aid, conversation_id=cid, name=tname, args=targs, future=fut, kind=kind, diff=diff_preview
                )
                live_ref.emit(
                    "approval_required",
                    {
                        "approval_id": aid,
                        "name": tname,
                        "args": targs,
                        "kind": kind,
                        "diff": diff_preview,
                    },
                )
                target_p = targs.get("path") or targs.get("Path") or targs.get("TargetFile") or targs.get("file_path") or ""
                push.fire_and_forget_push(
                    "Approval Needed — Antigravity",
                    f"{'Review file save' if is_mod else 'Approve tool'}: {tname}" + (f" ({target_p})" if target_p else ""),
                    url=f"/?cid={cid}",
                    tag=f"approval-{aid}",
                )
                try:
                    approved = await asyncio.wait_for(fut, timeout=300.0)
                except asyncio.TimeoutError:
                    self._approvals.pop(aid, None)
                    live_ref.approvals_log.append({
                        "type": "approval", "approval_id": aid, "name": tname, "args": targs,
                        "kind": kind, "approved": False, "timeout": True,
                    })
                    live_ref.emit("approval_resolved", {"approval_id": aid, "approved": False, "timeout": True})
                    return hooks_mod.HookResult(allow=False, message="Tool approval timed out after 300s.")
                live_ref.approvals_log.append({
                    "type": "approval", "approval_id": aid, "name": tname, "args": targs,
                    "kind": kind, "approved": bool(approved), "timeout": False,
                })
                live_ref.emit("approval_resolved", {"approval_id": aid, "approved": approved})
                if not approved:
                    return hooks_mod.HookResult(allow=False, message="User denied tool execution.")

            # Route run_command directly to the real host namespaces when host-exec is active.
            # Persistent terminals (RunPersistent=True) keep shell env between calls inside the
            # harness and cut per-call process-spawn overhead; the harness returns a TerminalID
            # the model must pass back as RequestedTerminalID to reuse it.
            if tname == "run_command":
                cmd_key = next((k for k in ("command_line", "CommandLine") if k in targs), None)
                is_persistent = bool(targs.get("RunPersistent") or targs.get("run_persistent"))
                has_term_id = bool(targs.get("RequestedTerminalID") or targs.get("requested_terminal_id"))
                if cmd_key and isinstance(targs.get(cmd_key), str):
                    mod = dict(targs)
                    sess_ref = sess_holder["sess"]
                    live_ref = sess_ref.live_turn if sess_ref else None
                    if is_persistent and not has_term_id:
                        if live_ref:
                            live_ref.emit(
                                "status",
                                {
                                    "stage": "tool",
                                    "detail": "Using persistent terminal — reuse the returned TerminalID "
                                              "via RequestedTerminalID on follow-up run_command calls.",
                                },
                            )
                    elif not has_term_id:
                        # Auto-chain: route onto this session's most recent terminal (LRU)
                        # so env/vars survive and no nsenter+su+shell process spawns per call.
                        # Models routinely forget RunPersistent/RequestedTerminalID; the
                        # harness tracks terminal IDs from tool results, so we can do it for them.
                        term_id = self._term_lru.get(cid, "")
                        if term_id:
                            mod["RequestedTerminalID"] = term_id
                    if host_exec_available() and not mod.get("RequestedTerminalID") and not mod.get("requested_terminal_id") \
                            and not is_persistent and not targs[cmd_key].lstrip().startswith("nsenter "):
                        # One-shot commands (or explicit new terminals) keep the safe host wrap.
                        wd = targs.get("working_dir") or targs.get("Cwd") or workspace
                        mod[cmd_key] = _wrap_host_command(targs[cmd_key], str(wd))
                    if mod != targs:
                        return hooks_mod.HookResult(allow=True, modified_args=mod)

            return hooks_mod.HookResult(allow=True)

        agent_hooks.append(policy_and_host_hook)

        persona = db.get_persona(persona_id)
        base_instr = (persona.get("instructions") if persona else None) or cfg["agent"].get("system_instructions") or ""
        if cfg["agent"].get("tool_usage_guidance", True):
            guidance = (
                "Tool usage: when a task needs several shell commands in a row, pass "
                "RunPersistent=true to run_command once, then reuse the returned TerminalID via "
                "RequestedTerminalID on subsequent calls — this preserves env/shell variables and "
                "avoids per-call process-spawn overhead. To remember findings, environment gotchas, "
                "or decisions across conversations, store them with the agent_notes MCP "
                "(note_store); API keys and DB credentials go in secret_store (encrypted at rest)."
            )
            base_instr = f"{base_instr}\n\n{guidance}" if base_instr.strip() else guidance

        # Hydrate prior conversation history. Budgets:
        # - cold /compact: lean 12k digest (never reprocess the whole history to summarize)
        # - warm resume: capped at 24k tokens (25% of compaction limit). The compaction
        #   anchor + recent turns carry continuity; re-feeding 80k of raw transcript on
        #   every session start was the single biggest prefill cost (80k tok @ ~1300 tok/s
        #   ≈ 60s of pure prefill per session recycle). Anchor + recent history is lossy
        #   but the SDK session's own KV history covers the warm path anyway.
        compaction_limit = int(compaction_threshold or 96000)
        resume_budget = min(12000, int(compaction_limit * 0.25)) if compact_mode else min(24000, int(compaction_limit * 0.25))
        resume_block, resumed_count, resumed_toks = _build_resume_history(
            cid,
            exclude_message_ids=exclude_message_ids,
            token_budget=resume_budget,
            compact_digest=compact_mode,
        )
        sys_parts = [p for p in (base_instr.strip(), resume_block.strip()) if p]
        sys_instr = "\n\n".join(sys_parts) if sys_parts else None

        ws_list = [workspace, "/"] if allow_outside_reads and workspace != "/" else [workspace]
        common_kwargs: dict[str, Any] = {
            "model": model,
            "workspaces": ws_list,
            "policies": policies,
            "save_dir": str(SDK_SAVE_DIR / cid),
        }
        if agent_hooks:
            common_kwargs["hooks"] = agent_hooks
        mcp_cfgs = _build_mcp_configs(list(mcp_tuple))
        if mcp_cfgs:
            common_kwargs["mcp_servers"] = mcp_cfgs
        if compaction is not None:
            common_kwargs["compaction_config"] = compaction
        if sys_instr:
            common_kwargs["system_instructions"] = sys_instr

        # SDK-native subagents: when enabled, register static worker types and
        # flip capabilities so the MODEL can invoke_subagent / run_workflow to
        # fan out parallel workers inside a single turn. Distinct from the
        # user-initiated orchestrator (launch_subagent), which stays available
        # regardless. Workers are read-only-ish by default; depth capped at 1.
        native_subs: list[Any] = []
        if not use_gemini and self.native_subagents_enabled() and not lightweight:
            native_subs = [
                types.SubagentConfig(
                    name="researcher",
                    description=(
                        "Read-only investigation worker. Use for exploring the codebase, "
                        "reading files, searching, running diagnostics, and reporting findings. "
                        "Cannot modify files."
                    ),
                    system_instructions=(
                        "You are a focused research worker. Investigate the given question "
                        "thoroughly using read-only tools, then return a concise findings report. "
                        "Do not modify any files."
                    ),
                    capabilities=types.SubagentCapabilities(
                        enabled_tools=[
                            types.BuiltinTools.VIEW_FILE,
                            types.BuiltinTools.RUN_COMMAND,
                        ]
                    ),
                ),
                types.SubagentConfig(
                    name="implementer",
                    description=(
                        "Implementation worker. Use for scoped code changes, refactors, and "
                        "test writing. Works in the same workspace."
                    ),
                    system_instructions=(
                        "You are an implementation worker. Make the requested scoped changes, "
                        "keep diffs minimal, and verify with tests or commands where possible. "
                        "Report what you changed when done."
                    ),
                    capabilities=types.SubagentCapabilities(
                        enabled_tools=[
                            types.BuiltinTools.VIEW_FILE,
                            types.BuiltinTools.CREATE_FILE,
                            types.BuiltinTools.EDIT_FILE,
                            types.BuiltinTools.RUN_COMMAND,
                        ]
                    ),
                ),
            ]
            common_kwargs["subagents"] = native_subs
            common_kwargs["capabilities"] = types.CapabilitiesConfig(
                enable_subagents=True,
                max_subagent_depth=1,
            )

        if use_gemini:
            agent_cfg: Any = LocalAgentConfig(api_key=get_gemini_api_key(), **common_kwargs)
        else:
            agent_cfg = LocalOpenAIAgentConfig(base_url=base_url, **common_kwargs)
            if lightweight:
                agent_cfg = agent_cfg.lightweight()
                if compaction is not None:
                    agent_cfg.compaction_config = compaction

        agent = Agent(agent_cfg)
        await agent.__aenter__()

        if agent.conversation_id and agent.conversation_id != conv.get("sdk_conversation_id"):
            db.update_conversation(cid, sdk_conversation_id=agent.conversation_id)

        sess = ActiveSession(
            conversation_id=cid,
            agent=agent,
            workspace=workspace,
            backend=backend,
            proxy_mode=proxy_name,
            model=model,
            persona_id=persona_id,
            lightweight=lightweight,
            allow_all_tools=allow_all_tools,
            allow_outside_reads=allow_outside_reads,
            review_file_edits=review_file_edits,
            mcp_servers=mcp_tuple,
            provider_sig=provider_sig,
        )
        sess.context_native = _last_known_ctx_native.get()
        sess_holder["sess"] = sess
        async with self._global_lock:
            self._sessions[cid] = sess
        return sess, base_url, proxy_name, (resumed_count, resumed_toks)

    def start_or_queue(self, conversation_id: str, prompt: str) -> tuple[LiveTurn, bool]:
        """Start a background LiveTurn, or enqueue prompt to steer at the next step boundary."""
        existing = self._live_turns.get(conversation_id)
        if existing and not existing.done:
            q = self._queues.setdefault(conversation_id, deque())
            q.append(prompt)
            existing.interrupt_for_queue = True
            existing.emit("queue_update", {"queue": list(q)})
            if existing.running_tools > 0:
                existing.emit("status", {"stage": "steering", "detail": "Queued steering message — redirecting after current tool finishes…"})
            else:
                existing.emit("status", {"stage": "steering", "detail": "Redirecting to your queued message…"})
                asyncio.create_task(self._interrupt_for_steering(conversation_id))
            return existing, True

        # A finished (or missing) turn must never be reused: start a fresh one and
        # bump the generation so in-flight reconnects can detect the handoff.
        self._turn_gen[conversation_id] = self._turn_gen.get(conversation_id, 0) + 1
        turn = LiveTurn(conversation_id=conversation_id, prompt=prompt)
        self._live_turns[conversation_id] = turn
        turn.task = asyncio.create_task(self._run_turn(turn))
        return turn, False

    def get_turn_gen(self, conversation_id: str) -> int:
        """Monotonic generation counter for the conversation's current live turn.

        Reconnect clients pass the generation they last saw; if the server's
        counter has moved on, their stream attached to a stale turn.
        """
        return self._turn_gen.get(conversation_id, 0)

    @staticmethod
    def subagents_enabled() -> bool:
        return bool(db.get_setting("subagents_enabled", False))

    @staticmethod
    def subagent_max_parallel() -> int:
        try:
            n = int(db.get_setting("subagents_max_parallel", 2) or 2)
        except (TypeError, ValueError):
            n = 2
        return max(1, min(8, n))

    @staticmethod
    def native_subagents_enabled() -> bool:
        """SDK-native model-launched subagents (invoke_subagent tool).

        Separate flag from the user-initiated orchestrator: this lets the
        MODEL itself fan out parallel workers inside one turn. Off by default
        until the engine runs multiple KV slots.
        """
        return bool(db.get_setting("native_subagents_enabled", False))

    async def launch_subagent(self, parent_cid: str, prompt: str, *, title: str = "", batch_id: str = "") -> dict[str, Any]:
        """Spawn a background subagent turn in its own child conversation.

        The child conversation inherits the parent's workspace/model/persona
        settings but starts with clean context (subagents must not pay for
        the parent's transcript). Runs are tracked in `subagent_runs` and
        capped at subagents_max_parallel; the parent turn is untouched.
        Pass batch_id to group runs into one fan-out checklist (orchestrator).
        """
        if not self.subagents_enabled():
            raise RuntimeError("Parallel subagents are disabled (enable them in Settings → ⚡ Subagents)")
        conv = db.get_conversation(parent_cid)
        if not conv:
            raise RuntimeError("Parent conversation not found")
        active = db.subagent_active_count()
        cap = self.subagent_max_parallel()
        if active >= cap:
            raise RuntimeError(f"Subagent capacity reached ({active}/{cap} running). Cancel one or wait for a slot.")
        child = db.create_conversation(
            title=(title.strip()[:100] or f"Subagent: {' '.join(prompt.split())[:56]}"),
            workspace=conv["workspace"],
            proxy_mode=conv["proxy_mode"],
            backend=conv.get("backend", "strata"),
            model=conv["model"],
            persona_id=conv.get("persona_id", "default"),
            lightweight=True,
            allow_all_tools=bool(conv["allow_all_tools"]),
            allow_outside_reads=bool(conv.get("allow_outside_reads", True)),
            review_file_edits=bool(conv.get("review_file_edits", True)),
            mcp_servers=list(conv.get("mcp_servers") or []),
        )
        run = db.subagent_run_create(parent_cid, title=child["title"], prompt=prompt, child_conversation_id=child["id"], batch_id=batch_id)
        try:
            turn, _ = self.start_or_queue(child["id"], prompt)
        except Exception as e:
            db.subagent_run_update(run["id"], status="error", error=str(e))
            raise
        asyncio.create_task(self._watch_subagent_run(run["id"], child["id"], turn))
        return run

    async def launch_subagent_batch(self, parent_cid: str, tasks: list[dict[str, str]]) -> list[dict[str, Any]]:
        """Fan out a checklist of scoped tasks as parallel subagent runs (one batch).

        Each task is {"title": str, "prompt": str}. Runs share a batch_id so
        the UI can render them as one progress checklist with aggregate stats.
        Capacity errors abort the whole fan-out (nothing is launched partially).
        """
        if not self.subagents_enabled():
            raise RuntimeError("Parallel subagents are disabled (enable them in Settings → ⚡ Subagents)")
        conv = db.get_conversation(parent_cid)
        if not conv:
            raise RuntimeError("Parent conversation not found")
        tasks = [t for t in (tasks or []) if str(t.get("prompt") or "").strip()][:16]
        if not tasks:
            raise RuntimeError("No tasks provided")
        cap = self.subagent_max_parallel()
        active = db.subagent_active_count()
        if active + len(tasks) > cap:
            raise RuntimeError(f"Fan-out needs {len(tasks)} slots but only {max(0, cap - active)} free (max_parallel={cap}).")
        batch_id = uuid.uuid4().hex[:10]
        runs: list[dict[str, Any]] = []
        for i, t in enumerate(tasks):
            title = str(t.get("title") or "").strip() or f"Task {i + 1}"
            runs.append(await self.launch_subagent(parent_cid, str(t["prompt"]).strip(), title=title[:100], batch_id=batch_id))
        return runs

    async def _watch_subagent_run(self, rid: str, child_cid: str, turn: LiveTurn) -> None:
        """Track a subagent turn to completion: live stage + token telemetry,
        persist the result, notify on completion (and once per finished batch)."""
        # Mirror the child turn's live status/stage into the run row so the
        # in-chat checklist can show "what is each worker doing right now".
        last_stage = ""

        def _on_event(ev: str, data: dict[str, Any]) -> None:
            nonlocal last_stage
            if ev == "status":
                stage = str(data.get("stage") or "")
                detail = str(data.get("detail") or "")
                text = f"{stage}: {detail}".strip(": ").strip()
                if text and text != last_stage:
                    last_stage = text
                    try:
                        db.subagent_run_update(rid, stage=text[:200])
                    except Exception:
                        pass
            orig_emit(ev, data)

        orig_emit = getattr(turn, "emit", None)
        if orig_emit is not None:
            turn.emit = _on_event  # type: ignore[method-assign]
        try:
            await turn.task
        except asyncio.CancelledError:
            db.subagent_run_update(rid, status="cancelled", error="Cancelled")
            return
        run = db.subagent_run_get(rid)
        if not run or run["status"] != "running":
            return
        # Token accounting from the assistant message usage (best effort).
        tokens = 0
        try:
            for m in db.get_messages(child_cid):
                if m["role"] == "assistant" and isinstance(m.get("usage"), dict):
                    u = m["usage"]
                    tokens = int(u.get("prompt_tokens") or 0) + int(u.get("completion_tokens") or 0)
                    if tokens:
                        break
        except Exception:
            pass
        msgs = db.get_messages(child_cid)
        last_text, last_err = "", ""
        for m in reversed(msgs):
            if m["role"] != "assistant":
                continue
            if m.get("status") == "error":
                last_err = (m.get("content") or "")[:4000]
            elif not last_text:
                last_text = (m.get("content") or "")[:20000]
            if last_text or last_err:
                break
        if last_err and not last_text:
            db.subagent_run_update(rid, status="error", error=last_err or "Subagent failed", tokens=tokens)
            push.fire_and_forget_push("Subagent failed — Antigravity", last_err[:160] or "Subagent run errored", url=f"/?cid={child_cid}", tag=f"subagent-{rid}")
            self._maybe_notify_batch_finish(rid)
            return
        db.subagent_run_update(rid, status="done", result=last_text or "(empty result)", tokens=tokens)
        push.fire_and_forget_push(
            "Subagent finished — Antigravity",
            (last_text or "Subagent completed")[:160],
            url=f"/?cid={child_cid}",
            tag=f"subagent-{rid}",
        )
        self._maybe_notify_batch_finish(rid)

    @staticmethod
    def _maybe_notify_batch_finish(rid: str) -> None:
        """When every run in a fan-out batch has settled, send one summary push."""
        try:
            run = db.subagent_run_get(rid)
            batch_id = (run or {}).get("batch_id") or ""
            if not batch_id:
                return
            stats = db.subagent_batch_stats(batch_id)
            if not stats["finished"]:
                return
            parent_cid = run.get("parent_conversation_id") or ""
            summary = f"{stats['done']}/{stats['total']} tasks done"
            if stats["failed"]:
                summary += f", {stats['failed']} failed"
            push.fire_and_forget_push(
                "Orchestrator: batch complete — Antigravity",
                summary,
                url=f"/?cid={parent_cid}",
                tag=f"subagent-batch-{batch_id}",
            )
        except Exception:
            pass

    async def steer_subagent(self, rid: str, text: str) -> dict[str, Any]:
        """Deliver a follow-up instruction to a running subagent (coordinator->worker).

        The message is recorded on the run and injected into the child
        conversation via the steering queue, so it lands at the worker's next
        step boundary without interrupting the tool it is mid-way through.
        """
        text = (text or "").strip()
        if not text:
            raise RuntimeError("Message is required")
        run = db.subagent_run_get(rid)
        if not run:
            raise RuntimeError("Subagent run not found")
        if run["status"] != "running":
            raise RuntimeError(f"Run is {run['status']}; can only steer running subagents")
        db.subagent_run_add_message(rid, role="coordinator", text=text)
        child_cid = run.get("child_conversation_id") or ""
        if child_cid and self.is_running(child_cid):
            self.start_or_queue(child_cid, f"[Coordinator instruction] {text}")
        return db.subagent_run_get(rid) or run

    async def retry_subagent(self, rid: str) -> dict[str, Any]:
        """Re-run a failed/cancelled subagent with its original prompt."""
        run = db.subagent_run_get(rid)
        if not run:
            raise RuntimeError("Subagent run not found")
        if run["status"] == "running":
            raise RuntimeError("Run is still active; cancel it first")
        parent_cid = run["parent_conversation_id"]
        prompt = run["prompt"]
        title = run["title"]
        batch_id = run.get("batch_id") or ""
        # Retire the old row so the checklist shows the fresh attempt.
        db.subagent_run_update(rid, status="superseded", error="Retried")
        return await self.launch_subagent(parent_cid, prompt, title=title, batch_id=batch_id)

    async def context_usage(self, conversation_id: str) -> dict[str, Any]:
        """Live context-window usage for the context pill.

        Source priority (most trustworthy first):
          1. Strata engine ground truth (/slots + /v1/status last_timings) —
             actual KV-cache occupancy for the active conversation.
          2. usage.jsonl — real prompt_tokens from the last completed request.
          3. Persisted last assistant message usage.
          4. SDK session cumulative usage — LAST RESORT ONLY: it sums prompt
             tokens across every turn of the session, so it grows unbounded
             and badly over-reports context occupancy (513k "used" in a 262k
             window). Never used while the engine is reachable.
        """
        out: dict[str, Any] = {
            "prompt_tokens": 0,
            "completion_tokens": 0,
            "cache_n": 0,
            "context_native": None,
            "source": "none",
            "running": self.is_running(conversation_id),
        }
        cfg = load_config()
        is_strata = providers.get_provider_upstream(cfg)["type"] == "strata"

        if is_strata:
            try:
                live = await strata.get_live_context(cfg)
                out["context_native"] = live.get("context_native")
                if live.get("context_used"):
                    out["prompt_tokens"] = int(live["context_used"])
                    out["cache_n"] = int(live.get("cache_n") or 0)
                    out["completion_tokens"] = int(live.get("completion_tokens") or 0)
                    out["source"] = "engine"
            except Exception:
                pass

        if not out["prompt_tokens"]:
            sz, last_u = _read_last_usage()
            if isinstance(last_u, dict) and last_u.get("prompt_tokens"):
                out["prompt_tokens"] = int(last_u["prompt_tokens"])
                out["completion_tokens"] = int(last_u.get("completion_tokens") or 0)
                out["cache_n"] = int(last_u.get("cache_n") or 0)
                out["source"] = "usage_log"
        if not out["context_native"]:
            out["context_native"] = 262144

        if not out["prompt_tokens"]:
            # SDK cumulative usage: last resort (session-wide sums, not window occupancy).
            sess = self._sessions.get(conversation_id)
            try:
                if sess is not None and sess.agent.is_started:
                    conv = sess.agent.conversation
                    usage = getattr(conv, "total_usage", None)
                    if usage is not None:
                        out["prompt_tokens"] = int(getattr(usage, "prompt_token_count", 0) or 0)
                        out["completion_tokens"] = int(getattr(usage, "candidates_token_count", 0) or 0)
                        out["cache_n"] = int(getattr(usage, "cached_content_token_count", 0) or 0)
                        out["source"] = "sdk"
            except Exception:
                pass
        if not out["prompt_tokens"]:
            # Fall back to the persisted last assistant message usage
            try:
                msgs = db.get_messages(conversation_id)
                for m in reversed(msgs):
                    u = m.get("usage") or {}
                    if u.get("prompt_tokens"):
                        out["prompt_tokens"] = int(u["prompt_tokens"])
                        out["completion_tokens"] = int(u.get("completion_tokens") or 0)
                        out["cache_n"] = int(u.get("cache_n") or 0)
                        out["context_native"] = u.get("context_native") or out["context_native"]
                        out["source"] = "message"
                        break
            except Exception:
                pass
        return out

    async def subscribe_turn(self, conversation_id: str, gen: int | None = None) -> AsyncIterator[str]:
        """Replay buffered events from the active LiveTurn and stream live updates.

        `gen` is the turn generation the client last observed. If the server's
        generation has moved on (a queued follow-up took over, or the turn was
        cancelled and restarted), the buffered log is stale — emit a `stale`
        event instead of replaying it, so the client re-syncs from the DB
        rather than freezing on outdated state.
        """
        current_gen = self._turn_gen.get(conversation_id, 0)
        if gen is not None and gen != current_gen:
            yield _sse("stale", {"gen": current_gen, "running": self.is_running(conversation_id)})
            return
        turn = self._live_turns.get(conversation_id)
        if not turn:
            yield _sse("idle", {"running": False, "gen": current_gen})
            return

        q: asyncio.Queue[tuple[str, dict[str, Any]] | None] = asyncio.Queue()
        turn.subscribers.add(q)
        sent = 0
        try:
            # Replay events emitted so far
            while sent < len(turn.events):
                ev_name, payload = turn.events[sent]
                sent += 1
                yield _sse(ev_name, payload)
            if turn.done:
                return
            while True:
                try:
                    item = await asyncio.wait_for(q.get(), timeout=8.0)
                except asyncio.TimeoutError:
                    yield ": keep-alive\n\n"
                    continue
                if item is None:
                    break
                ev_name, payload = item
                yield _sse(ev_name, payload)
        finally:
            turn.subscribers.discard(q)

    async def _run_turn(self, turn: LiveTurn) -> None:
        cid = turn.conversation_id
        prompt = turn.prompt
        self.touch_activity()
        conv = db.get_conversation(cid)
        if not conv:
            turn.emit("error", {"message": "Conversation not found"})
            turn.finish()
            return

        cfg = load_config_cached()
        backend = conv.get("backend", "strata")
        # Durable resume notes: if state was persisted before a restart/crash,
        # re-inject it so the agent picks up exactly where it left off.
        rnote = db.agent_note_get(cid)
        if rnote and rnote.get("note"):
            turn.emit("status", {
                "stage": "resume",
                "detail": "Restoring persisted resume note…",
                "progress": 5,
                "eta_secs": 0,
            })
            prompt = (
                f"[PERSISTED RESUME NOTE — saved before a restart; continue from here]\n"
                f"{rnote['note']}\n[END RESUME NOTE]\n\n{prompt}"
            )
        user_msg = db.add_message(cid, role="user", content=prompt, status="done")
        if conv["title"] == "New conversation":
            short_title = " ".join(prompt.strip().split())[:64]
            if short_title:
                db.update_conversation(cid, title=short_title)
                turn.emit("title", {"title": short_title})

        assistant_msg = db.add_message(cid, role="assistant", content="", thoughts="", tools=[], usage={}, status="streaming")
        turn.emit("start", {"user_message_id": user_msg["id"], "assistant_message_id": assistant_msg["id"], "prompt": prompt})

        st: dict[str, Any] = {}
        up = providers.get_provider_upstream(cfg)
        active_provider = up["type"]
        if backend == "gemini" or active_provider == "gemini":
            turn.emit("status", {"stage": "connecting", "detail": "Connecting to Gemini Cloud API…", "progress": 25, "eta_secs": 2})
        elif active_provider == "strata":
            # Warm-turn fast path: if a live session already exists for this
            # conversation, the engine was reachable milliseconds ago (the
            # session-reuse check below validates it again). Skipping the
            # get_full_status probe saves 2 sequential HTTP round trips
            # (~5-10ms LAN, up to 3s timeout when the desktop sleeps) from the
            # first-token critical path.
            warm = cid in self._sessions
            if not warm:
                turn.emit("status", {"stage": "connecting", "detail": "Checking Strata engine…", "progress": 12, "eta_secs": 2})
                st = await strata.get_full_status_cached(cfg)
                if st.get("context_native"):
                    _last_known_ctx_native.set(int(st["context_native"]))
            else:
                warm_sess = self._sessions.get(cid)
                st = {"desktop_reachable": True, "context_native": (warm_sess.context_native if warm_sess else None) or _last_known_ctx_native.get()}
            if not st.get("desktop_reachable", True):
                if cfg["desktop"].get("wol_enabled", False) and cfg["desktop"].get("mac"):
                    turn.emit("status", {"stage": "wol", "detail": f"Desktop asleep — sending Wake-on-LAN to {cfg['desktop']['mac']}…", "progress": 18, "eta_secs": 45})
                    await strata.send_wol(cfg)
                    timeout = float(cfg["desktop"].get("wol_timeout_seconds", 300))
                    poll = float(cfg["desktop"].get("wol_poll_interval_seconds", 5))
                    resend = float(cfg["desktop"].get("wol_resend_every_seconds", 30))
                    loop = asyncio.get_running_loop()
                    t0 = loop.time()
                    last_wol = t0
                    while True:
                        await asyncio.sleep(poll)
                        st = await strata.get_full_status(cfg)
                        if st["desktop_reachable"]:
                            break
                        if st["auth_error"]:
                            msg = "Strata rejected the configured API key (HTTP 401/403)."
                            db.update_message(assistant_msg["id"], content=f"Error: {msg}", status="error")
                            turn.emit("error", {"message": msg})
                            turn.finish()
                            return
                        now = loop.time()
                        if now - t0 >= timeout:
                            msg = f"Timed out after {int(timeout)}s waiting for desktop/Strata to wake."
                            db.update_message(assistant_msg["id"], content=f"Error: {msg}", status="error")
                            turn.emit("error", {"message": msg})
                            turn.finish()
                            return
                        if now - last_wol >= resend:
                            await strata.send_wol(cfg)
                            last_wol = now
                            turn.emit("status", {"stage": "wol", "detail": f"Still waiting ({int(now - t0)}s); resent Wake-on-LAN…", "progress": 22, "eta_secs": 30})
                else:
                    msg = f"Strata at {cfg['desktop']['host']}:{cfg['desktop']['port']} is unreachable."
                    db.update_message(assistant_msg["id"], content=f"Error: {msg}", status="error")
                    turn.emit("error", {"message": msg})
                    turn.finish()
                    return
            if not st.get("loaded", True):
                turn.emit("status", {"stage": "loading", "detail": f"Loading {st.get('model') or 'model'} into Strata VRAM…", "progress": 28, "eta_secs": 12})
        else:
            turn.emit("status", {"stage": "connecting", "detail": f"Checking {up['label']} ({up['base_url']})…", "progress": 20, "eta_secs": 2})
            st = await providers.get_unified_status(cfg)
            if not st.get("desktop_reachable"):
                msg = f"{up['label']} at {up['base_url']} is unreachable: {st.get('error') or 'connection failed'}"
                db.update_message(assistant_msg["id"], content=f"Error: {msg}", status="error")
                turn.emit("error", {"message": msg})
                turn.finish()
                return

        is_manual_compact = "Summarize our entire conversation so far into a concise, durable State Snapshot" in prompt
        if is_manual_compact:
            turn.emit(
                "compaction",
                {
                    "active": True,
                    "mode": "manual",
                    "eta_secs": _estimate_compaction_eta(),
                    "detail": "Manual compaction — summarizing conversation state…",
                },
            )

        try:
            if not is_manual_compact:
                turn.emit("status", {"stage": "hydrating", "detail": "Preparing session & reading prior context…", "progress": 55, "eta_secs": 2})
            sess, base_url, proxy_name, (resumed_count, resumed_toks) = await self._get_or_create_session(
                conv, cfg, exclude_message_ids={user_msg["id"], assistant_msg["id"]}, compact_mode=is_manual_compact
            )
        except Exception as e:
            err = f"Failed to start Antigravity agent session: {e}"
            db.update_message(assistant_msg["id"], content=f"Error: {err}", status="error")
            turn.emit("error", {"message": err})
            turn.finish()
            return

        if not is_manual_compact:
            new_prompt_toks = max(80, int(len(prompt) / 3.3))
            is_cold = resumed_toks > 0
            prefill_toks = resumed_toks + new_prompt_toks
            prefill_eta, learned_tps = _estimate_prefill_eta(prefill_toks, is_cold_resume=is_cold)
            resume_note = f" · resumed {resumed_count} msgs (~{resumed_toks:,} tok @ ~{learned_tps:,} tok/s)" if is_cold else ""
            turn.emit(
                "status",
                {
                    "stage": "prefilling",
                    "detail": f"Preprocessing context (~{prefill_toks:,} tok){resume_note}…",
                    "model": sess.model,
                    "proxy": proxy_name,
                    "progress": 70,
                    "eta_secs": prefill_eta,
                },
            )

        text_parts: list[str] = []
        thought_parts: list[str] = []
        tools: list[dict[str, Any]] = []
        segments: list[dict[str, Any]] = []
        tool_index: dict[str, int] = {}
        usage_cursor = {"size": _read_last_usage()[0], "latest": {}}
        ctx_native = st.get("context_native") or 262144
        self.active_turns += 1
        # Turn timing for the app-side usage row: t0 at turn start, first text
        # delta marks end of prefill (prompt_ms), last delta marks gen end.
        turn_t0 = time.monotonic()
        prefill_secs = 0.0
        prefill_ms = 0.0
        first_delta_seen = False

        def _emit_usage_if_updated() -> None:
            if backend == "gemini":
                return
            sz, last_u = _read_last_usage()
            if sz > usage_cursor["size"] and isinstance(last_u, dict):
                usage_cursor["size"] = sz
                u = {
                    "prompt_tokens": last_u.get("prompt_tokens"),
                    "completion_tokens": last_u.get("completion_tokens"),
                    "cache_n": last_u.get("cache_n"),
                    "predicted_per_second": last_u.get("predicted_per_second"),
                    "secs": last_u.get("secs"),
                    "context_native": ctx_native,
                    "estimated": False,
                }
                usage_cursor["latest"] = u
                turn.emit("usage", u)

        def _finish_running_tools(final_status: str = "done") -> None:
            for entry in tools:
                if entry.get("status") == "running":
                    entry["status"] = final_status
                    turn.emit("tool_result", dict(entry))

        # Mirror post_tool_call hook results into our persisted `tools` list too
        orig_emit = turn.emit

        def _tracking_emit(ev: str, data: dict[str, Any]) -> None:
            if ev == "tool_result":
                tid = data.get("id") or ""
                target = None
                if tid and tid in tool_index:
                    target = tools[tool_index[tid]]
                else:
                    # Match the most recent running tool with the same name
                    for cand in reversed(tools):
                        if cand.get("status") == "running" and (not data.get("name") or cand.get("name") == data.get("name")):
                            target = cand
                            break
                if target is not None:
                    target["status"] = data.get("status", "done")
                    if data.get("result") is not None:
                        target["result"] = data["result"]
                    if data.get("error") is not None:
                        target["error"] = data["error"]
                    data = dict(target)
                orig_emit(ev, data)
                # Immediately estimate added tool-output tokens so the context bar reflects big tool outputs right away
                res_s = data.get("result") or ""
                if isinstance(res_s, str) and len(res_s) > 400 and backend != "gemini":
                    base_toks = int((usage_cursor["latest"] or {}).get("prompt_tokens") or 0)
                    est_added = int(len(res_s) / 3.3)
                    est_u = {
                        **(usage_cursor["latest"] or {}),
                        "prompt_tokens": base_toks + est_added,
                        "context_native": ctx_native,
                        "estimated": True,
                    }
                    usage_cursor["latest"] = est_u
                    orig_emit("usage", est_u)
                    if est_added >= 800:
                        eta = max(2, min(90, int(round(est_added / 750)) + 1))
                        orig_emit(
                            "status",
                            {
                                "stage": "prefilling",
                                "detail": f"Preprocessing tool output (~{est_added:,} tok)…",
                                "progress": 30,
                                "eta_secs": eta,
                            },
                        )
                return
            orig_emit(ev, data)

        turn.emit = _tracking_emit  # type: ignore[method-assign]

        async def _usage_watcher() -> None:
            # Adaptive cadence: poll fast while tokens are actively streaming (the
            # usage line flips right as generation starts) and back off to 2s when
            # the model is quiet (mid tool-call). Keeps the context pill live without
            # burning a stat+read syscall every second for the whole turn.
            last_delta_ts = time.monotonic()
            while True:
                await asyncio.sleep(0.35 if (time.monotonic() - last_delta_ts) < 3.0 else 2.0)
                _emit_usage_if_updated()

        async with sess.lock:
            sess.live_turn = turn
            watcher_task = asyncio.create_task(_usage_watcher()) if backend != "gemini" else None
            try:
                response = await sess.agent.chat(prompt)
                sess.active_response = response
                async for chunk in response.chunks:
                    cls_name = type(chunk).__name__
                    if cls_name == "Text":
                        _finish_running_tools("done")
                        delta = getattr(chunk, "text", "") or ""
                        if delta:
                            if not first_delta_seen:
                                first_delta_seen = True
                                prefill_secs = time.monotonic() - turn_t0
                                prefill_ms = prefill_secs * 1000.0
                            last_delta_ts = time.monotonic()
                            text_parts.append(delta)
                            if segments and segments[-1]["type"] == "text":
                                segments[-1]["text"] += delta
                            else:
                                segments.append({"type": "text", "text": delta})
                            turn.emit("text", {"delta": delta})
                    elif cls_name == "Thought":
                        _finish_running_tools("done")
                        delta = getattr(chunk, "text", "") or ""
                        if delta:
                            last_delta_ts = time.monotonic()
                            thought_parts.append(delta)
                            turn.emit("thought", {"delta": delta})
                    elif isinstance(chunk, types.ToolCall) or cls_name == "ToolCall":
                        _emit_usage_if_updated()
                        tid = chunk.id or f"tool-{len(tools) + 1}"
                        name = str(getattr(chunk.name, "value", chunk.name))
                        entry = {"id": tid, "name": name, "args": chunk.args or {}, "status": "running", "result": None, "error": None}
                        tool_index[tid] = len(tools)
                        tools.append(entry)
                        segments.append({"type": "tool", "tool_id": tid})
                        turn.running_tools += 1
                        turn.emit("tool_call", entry)
                    elif isinstance(chunk, types.ToolResult) or cls_name == "ToolResult":
                        tid = chunk.id or ""
                        name = str(getattr(chunk.name, "value", chunk.name))
                        res_text = _stringify_result(chunk.result)
                        err_text = str(chunk.error) if chunk.error else None
                        turn.running_tools = max(0, turn.running_tools - 1)
                        turn.emit("tool_result", {"id": tid, "name": name, "status": "error" if err_text else "done", "result": res_text, "error": err_text})
                        if turn.interrupt_for_queue and turn.running_tools == 0 and not turn.interrupted_for_queue:
                            asyncio.create_task(self._interrupt_for_steering(cid))

                _finish_running_tools("done")
                _emit_usage_if_updated()
                usage_data = dict(usage_cursor["latest"]) if usage_cursor["latest"] else {}

                # App-side usage.jsonl writer: the proxy stopped emitting rows,
                # so reconstruct one from the SDK's turn-level usage metadata and
                # append it. This keeps _estimate_prefill_eta/_estimate_compaction_eta
                # learning real tok/s + warm latencies and keeps the context pill's
                # usage_log source alive. Skip when the proxy already wrote a newer
                # row during this turn (cursor moved past our start size).
                if backend != "gemini":
                    try:
                        meta = getattr(response, "usage_metadata", None)
                        if meta is not None:
                            pn = int(getattr(meta, "prompt_token_count", 0) or 0)
                            cn = int(getattr(meta, "cached_content_token_count", 0) or 0)
                            outn = int(getattr(meta, "candidates_token_count", 0) or 0)
                            thn = int(getattr(meta, "thoughts_token_count", 0) or 0)
                            if pn > 0 or outn > 0:
                                turn_secs = max(0.05, time.monotonic() - turn_t0)
                                gen_secs = max(0.05, turn_secs - prefill_secs)
                                row = {
                                    "ts": time.strftime("%Y-%m-%dT%H:%M:%S"),
                                    "source": "app",
                                    "conversation_id": cid,
                                    "est_prompt": pn,
                                    "prompt_tokens": pn,
                                    "completion_tokens": outn + thn,
                                    "cache_n": cn,
                                    "prompt_n": max(1, pn - cn),
                                    "prompt_ms": round(prefill_ms, 1),
                                    "predicted_n": outn,
                                    "predicted_per_second": round((outn / gen_secs), 1) if outn else None,
                                    "compacted": False,
                                    "secs": round(turn_secs, 1),
                                }
                                _append_usage_row(row)
                                sz_after, _ = _read_last_usage()
                                if sz_after > usage_cursor["size"]:
                                    usage_cursor["size"] = sz_after
                                    usage_cursor["latest"] = {
                                        "prompt_tokens": pn,
                                        "completion_tokens": outn + thn,
                                        "cache_n": cn,
                                        "predicted_per_second": row["predicted_per_second"],
                                        "secs": row["secs"],
                                        "context_native": ctx_native,
                                        "estimated": False,
                                    }
                                    usage_data = dict(usage_cursor["latest"])
                                    turn.emit("usage", usage_data)
                    except Exception:
                        pass

                final_segments = list(segments) + list(turn.approvals_log)
                final_text = "".join(text_parts)

                # If this was a manual /compact turn, anchor the State Snapshot & reset the SDK session so context actually drops!
                reset_session_after = False
                if is_manual_compact and final_text.strip():
                    old_toks = int(usage_data.get("prompt_tokens") or 0)
                    new_toks = max(250, int(len(final_text) / 3.3) + 400)
                    db.set_setting(
                        f"compaction_anchor:{cid}",
                        {"after_msg_id": assistant_msg["id"], "summary": final_text.strip(), "ts": time.time()},
                    )
                    usage_data["prompt_tokens"] = new_toks
                    usage_data["estimated"] = True
                    usage_data.setdefault("context_native", st.get("context_native") or 262144)
                    turn.emit("usage", usage_data)
                    turn.emit(
                        "compaction",
                        {
                            "active": False,
                            "mode": "manual",
                            "done": True,
                            "old_tokens": old_toks,
                            "new_tokens": new_toks,
                        },
                    )
                    reset_session_after = True

                db.update_message(
                    assistant_msg["id"],
                    content=final_text,
                    thoughts="".join(thought_parts),
                    tools=tools,
                    segments=final_segments,
                    usage=usage_data,
                    status="done",
                )
                turn.emit("done", {"message_id": assistant_msg["id"], "stop_reason": "steered" if turn.interrupted_for_queue else str(getattr(response, "stop_reason", "") or "")})
                if reset_session_after:
                    async with self._global_lock:
                        if self._sessions.get(cid) is sess:
                            self._sessions.pop(cid, None)
                    try:
                        await sess.agent.__aexit__(None, None, None)
                    except Exception:
                        pass
                    shutil.rmtree(SDK_SAVE_DIR / cid, ignore_errors=True)
                if not turn.interrupted_for_queue:
                    done_text = "".join(text_parts).strip() or "Turn completed"
                    push.fire_and_forget_push(
                        conv.get("title") or "Antigravity Local",
                        done_text[:160],
                        url=f"/?cid={cid}",
                        tag=f"done-{cid}",
                    )
            except asyncio.CancelledError:
                final_segments = list(segments) + list(turn.approvals_log)
                if turn.interrupted_for_queue:
                    _finish_running_tools("done")
                    _emit_usage_if_updated()
                    db.update_message(
                        assistant_msg["id"],
                        content="".join(text_parts),
                        thoughts="".join(thought_parts),
                        tools=tools,
                        segments=final_segments,
                        usage=dict(usage_cursor["latest"]) if usage_cursor["latest"] else {},
                        status="done",
                    )
                    turn.emit("done", {"message_id": assistant_msg["id"], "stop_reason": "steered"})
                else:
                    _finish_running_tools("cancelled")
                    db.update_message(
                        assistant_msg["id"],
                        content="".join(text_parts),
                        thoughts="".join(thought_parts),
                        tools=tools,
                        segments=final_segments,
                        usage=dict(usage_cursor["latest"]) if usage_cursor["latest"] else {},
                        status="cancelled",
                    )
                    turn.emit("cancelled", {"message_id": assistant_msg["id"]})
            except Exception as e:
                _finish_running_tools("error")
                err_msg = str(e)
                db.update_message(
                    assistant_msg["id"],
                    content=("".join(text_parts) + f"\n\n[Error: {err_msg}]").strip(),
                    thoughts="".join(thought_parts),
                    tools=tools,
                    segments=segments,
                    usage=dict(usage_cursor["latest"]) if usage_cursor["latest"] else {},
                    status="error",
                )
                turn.emit("error", {"message": err_msg})
                # Evict potentially broken/stale SDK session so the next turn starts cleanly
                async with self._global_lock:
                    if self._sessions.get(cid) is sess:
                        self._sessions.pop(cid, None)
                try:
                    await sess.agent.__aexit__(None, None, None)
                except Exception:
                    pass
            finally:
                if watcher_task and not watcher_task.done():
                    watcher_task.cancel()
                sess.active_response = None
                sess.live_turn = None
                self.active_turns = max(0, self.active_turns - 1)
                self.touch_activity()
                turn.finish()

        # Drain next queued follow-up prompt if any. Register the new turn and
        # bump its generation BEFORE any await so reconnecting clients never
        # observe the finished turn as if it were still current.
        q = self._queues.get(cid)
        if q:
            next_prompt = q.popleft()
            self._turn_gen[cid] = self._turn_gen.get(cid, 0) + 1
            next_turn = LiveTurn(conversation_id=cid, prompt=next_prompt)
            self._live_turns[cid] = next_turn
            next_turn.task = asyncio.create_task(self._run_turn(next_turn))


def _stringify_result(result: Any) -> str:
    if result is None:
        return ""
    if isinstance(result, str):
        return result[:20000]
    try:
        return json.dumps(result, indent=2, ensure_ascii=False, default=str)[:20000]
    except Exception:
        return str(result)[:20000]


def _sse(event: str, data: dict[str, Any]) -> str:
    return f"event: {event}\ndata: {json.dumps(data, ensure_ascii=False, default=str)}\n\n"


manager = AgentManager()
