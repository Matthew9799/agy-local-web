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

import httpx
from google.antigravity import Agent, LocalAgentConfig, LocalOpenAIAgentConfig, types
from google.antigravity.hooks import hooks as hooks_mod
from google.antigravity.hooks import policy

from . import db, mcp_registry, providers, push, strata
from .config import get_default_workspace, get_host_user, host_exec_available, load_config, load_config_cached

SDK_SAVE_DIR = Path(os.environ.get("AGY_WEB_SDK_DIR", "/data/sdk_sessions"))
USAGE_LOG_PATH = Path(os.environ.get("AGY_USAGE_LOG", "/var/log/mcp-agents/usage.jsonl"))

# M2: explicit /compact signal. The frontend stamps this marker at the very
# start of its rewritten /compact prompt; start_or_queue strips it into the
# LiveTurn.force_compact flag. Detection is anchored at position 0, so the
# phrase can never trigger a compact from appearing mid-conversation.
COMPACT_MARKER = "[AGY_COMPACT]"

# v5.2.1: anti-loop detection for streaming thinking output. The detector keeps
# a rolling WINDOW of the most recent thought characters (the classic
# "repetition trap" signature is a period-N cycle that stays inside the last
# few hundred characters). When a suffix of the window is an exact repeat of an
# earlier substring — the shortest such cycle wins — confidence is built from
# how much of the recent window the cycle covers, how many whole cycles fit,
# and how many independent phases agree. Past the threshold a `loop_detected`
# SSE event fires ONCE per episode so the UI can raise the alert banner and
# the hidden restart notice can be injected into the next prompt.
LOOP_DETECTION_WINDOW = 500
LOOP_DETECTION_MIN_CYCLE = 3
LOOP_DETECTION_MAX_CYCLE = 200
LOOP_DETECTION_THRESHOLD = 0.75
LOOP_DETECTION_COOLDOWN_SECS = 20.0
# System notice injected into the model on the NEXT request when thinking was
# detected looping mid-turn (hidden bookkeeping — never rendered in the UI).
LOOP_RESTART_NOTICE = (
    "[LOOP-RECOVERY NOTICE] Your previous response detected that your thinking "
    "output had entered a repetition loop (the same phrase/cycle repeated many "
    "times within the last few hundred characters). Do NOT resume that line of "
    "thought: restate the current task state in one or two fresh sentences, "
    "then proceed directly with a concrete next step (a tool call or a concise "
    "answer). Never repeat text you already produced."
)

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


def _estimate_prefill_eta(prefill_toks: int, is_cold_resume: bool, conversation_id: str = "") -> tuple[int, int]:
    """Estimate prefill ETA (seconds) and learned tok/s from live usage.jsonl telemetry.

    When conversation_id is given, rows from other conversations (e.g. parallel
    subagent turns writing to the same shared usage.jsonl) are ignored so their
    bursty traffic doesn't skew the learned tok/s — same discipline as the M4
    fix in _emit_usage_if_updated.
    """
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
                if conversation_id and u.get("conversation_id") not in (None, "", conversation_id):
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


def _estimate_compaction_eta(conversation_id: str = "") -> int:
    """Estimate compaction pass duration (seconds) using real generation speed from usage.jsonl.

    See _estimate_prefill_eta: foreign-conversation rows are ignored when a
    conversation_id is provided.
    """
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
                if conversation_id and u.get("conversation_id") not in (None, "", conversation_id):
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


class ThinkingLoopDetector:
    """v5.2.1: client-side dynamic-programming repetition detector for thinking deltas.

    Keeps a rolling window of the last LOOP_DETECTION_WINDOW thought characters
    and, after each feed, runs an O(n*max_cycle) scan that answers the classic
    "is the tail a repeated substring?" question with a confidence score:

      * find the SHORTEST cycle length p (3..min(max_cycle, n//3)) whose last
        p characters also occur earlier in the window with the same period
        (window[n-p-k*p : n-(k+1)*p] == window[n-p-(k+1)*p : n-p-k*p] for at
        least one full earlier period k), i.e. the tail is an exact repeat of
        an earlier block with period p;
      * coverage  = (k+1)*p / n        — how much of the recent window the
                                        repetition explains;
      * phases    = number of independent start offsets (0..p-1) whose periodic
                    phase also matches across the covered span — guards against
                    false positives on legitimately repetitive text (tables,
                    code lists) where only one alignment happens to line up;
      * confidence = coverage * phase_bonus, capped at 1.0, where phase_bonus
                    grows with the number of agreeing phases (1 phase -> 0.8,
                    2 -> 0.9, 3+ -> 1.0).

    Confidence >= LOOP_DETECTION_THRESHOLD reports a loop episode. The detector
    is per-LiveTurn, one-shot per episode with a cooldown so a still-looping
    stream re-alerts at most every LOOP_DETECTION_COOLDOWN_SECS.
    """

    def __init__(
        self,
        window: int = LOOP_DETECTION_WINDOW,
        threshold: float = LOOP_DETECTION_THRESHOLD,
        cooldown: float = LOOP_DETECTION_COOLDOWN_SECS,
        min_cycle: int = LOOP_DETECTION_MIN_CYCLE,
        max_cycle: int = LOOP_DETECTION_MAX_CYCLE,
    ) -> None:
        self.window = max(60, int(window))
        self.threshold = threshold
        self.cooldown = cooldown
        self.min_cycle = max(2, int(min_cycle))
        self.max_cycle = max(self.min_cycle + 1, int(max_cycle))
        self.buf: deque[str] = deque()
        self.buf_len = 0
        self._snapshot: str | None = None
        self._last_report = 0.0
        self.episodes = 0

    def _text(self) -> str:
        if self._snapshot is None:
            self._snapshot = "".join(self.buf)
        return self._snapshot

    def feed(self, delta: str) -> None:
        """Append a thought delta, trimming the rolling window to `window` chars."""
        if not delta:
            return
        self._snapshot = None
        self.buf.append(delta)
        self.buf_len += len(delta)
        while self.buf_len > self.window:
            head = self.buf[0]
            if self.buf_len - len(head) <= self.window:
                self.buf.popleft()
                self.buf_len -= len(head)
            else:
                # One oversized delta: clip its head so the tail stays intact.
                excess = self.buf_len - self.window
                self.buf[0] = head[excess:]
                self.buf_len -= excess

    def reset(self) -> None:
        self.buf.clear()
        self.buf_len = 0
        self._snapshot = None
        self._last_report = 0.0
        self.episodes = 0

    def scan(self, now: float | None = None) -> dict[str, Any] | None:
        """Return loop info {cycle, repeats, coverage, confidence, sample} when
        the tail of the window is confidently repeating, else None.

        One report per episode: after firing, further alerts for the SAME
        ongoing loop are cooldown-gated (LOOP_DETECTION_COOLDOWN_SECS) so a
        still-looping stream re-alerts at most every cooldown window.
        """
        text = self._text()
        n = len(text)
        max_p = min(self.max_cycle, n // 3)
        if n < self.min_cycle * 3 or max_p < self.min_cycle:
            return None
        best: dict[str, Any] | None = None
        # Search periods shortest-first: the classic repetition trap is a small
        # cycle ("ok ok ok", "I need to I need to"). For each period p, walk the
        # window backwards in p-sized blocks from the tail and count how many
        # consecutive blocks are byte-identical to the final block — the period
        # with the longest run wins (a 2x-repeated 3-char cycle beats a 1x
        # 200-char cycle, matching how repetition traps actually look).
        for p in range(self.min_cycle, max_p + 1):
            tail = text[n - p :]
            run = 0
            i = n - 2 * p
            while i >= 0 and text[i : i + p] == tail:
                run += 1
                i -= p
            if run < 1:
                continue
            covered = (run + 1) * p
            coverage = covered / n
            # Independent phase agreement: split the covered span into p phase
            # streams; a phase whose characters are ALL identical means the
            # repetition is a true periodic cycle rather than accidental
            # substring coincidence (tables/code lists usually agree on one
            # phase at most). phase_bonus scales confidence accordingly.
            span_start = i + p
            body = text[span_start : span_start + covered]
            phases = 0
            for o in range(p):
                seg = body[o::p]
                if len(seg) >= 2 and all(c == seg[0] for c in seg):
                    phases += 1
            phase_bonus = 0.8 if phases <= 1 else (0.9 if phases == 2 else 1.0)
            confidence = min(1.0, coverage * phase_bonus)
            cand = {
                "cycle": p,
                "repeats": run + 1,
                "coverage": round(coverage, 3),
                "phases": phases,
                "confidence": round(confidence, 3),
                "sample": tail[:80],
            }
            if best is None or cand["confidence"] > best["confidence"]:
                best = cand
        if best is None or best["confidence"] < self.threshold:
            return None
        ts = time.monotonic() if now is None else now
        if self.episodes and (ts - self._last_report) < self.cooldown:
            return None
        self.episodes += 1
        self._last_report = ts
        return best

    def check(self, now: float | None = None) -> dict[str, Any] | None:
        """Convenience: scan after the current window contents (no feed)."""
        return self.scan(now=now)


@dataclass
class LiveTurn:
    conversation_id: str
    prompt: str
    events: list[tuple[str, dict[str, Any]]] = field(default_factory=list)
    subscribers: set[asyncio.Queue[tuple[int, str, dict[str, Any]] | None]] = field(default_factory=set)
    done: bool = False
    finished_at: float | None = None
    task: asyncio.Task[None] | None = None
    running_tools: int = 0
    completed_tool_ids: set[str] = field(default_factory=set)
    interrupt_for_queue: bool = False
    interrupted_for_queue: bool = False
    cancelled: bool = False
    approvals_log: list[dict[str, Any]] = field(default_factory=list)
    steps: list[dict[str, str]] = field(default_factory=list)
    file_snapshots: dict[str, str | None] = field(default_factory=dict)
    edited_file_order: list[str] = field(default_factory=list)
    file_changes: list[dict[str, Any]] = field(default_factory=list)
    # M2: explicit /compact signal from the client (chat API force_compact or the
    # COMPACT_MARKER stamped by the frontend). Never inferred from message text.
    force_compact: bool = False
    # v5.2.1: anti-loop detection state for streaming thinking output.
    loop_detector: ThinkingLoopDetector = field(default_factory=ThinkingLoopDetector)
    loop_notice_pending: bool = False
    # v5.2.2: mid-turn persistence snapshot state. The Rust backend persists a
    # live snapshot after every tool result; the Python backend now mirrors that
    # so a page reload / crash mid-turn never shows an empty streaming message.
    assistant_msg_id: str = ""
    snap_content: str = ""
    snap_thinking: str = ""
    snap_tools: list = field(default_factory=list)
    snap_segments: list = field(default_factory=list)

    def emit(self, event: str, data: dict[str, Any]) -> None:
        seq = len(self.events)
        self.events.append((event, data))
        q_item = (seq, event, data)
        for q in list(self.subscribers):
            q.put_nowait(q_item)

    def finish(self) -> None:
        if self.done:
            return
        self.done = True
        self.finished_at = time.monotonic()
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
    base_url: str = ""
    native_subagents_enabled: bool = False
    orchestrator_only: bool = False
    context_native: int | None = None
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    active_response: Any = None
    live_turn: LiveTurn | None = None


_LEAKED_TOOL_CALL_RE = re.compile(
    r"<tool_call>\s*(?:<function=([^>\s]+)>)?[\s\S]*?(?:</tool_call>|$)",
    re.IGNORECASE,
)


def _detect_leaked_tool_call(text: str) -> str | None:
    """Return the leaked function name if `text` ends with/contains raw <tool_call> XML."""
    if not text or "<tool_call>" not in text.lower():
        return None
    m = None
    for match in _LEAKED_TOOL_CALL_RE.finditer(text):
        m = match
    if not m:
        return None
    # Only treat as a stopped/leaked call if it appears near the end of the output
    if len(text) - m.end() > 160:
        return None
    return (m.group(1) or "tool").strip()


def _normalize_steps(raw: Any, *, max_in_progress: int = 1) -> list[dict[str, str]]:
    """Normalize a model-supplied update_steps payload into [{title, status}, ...].

    Enforces at most `max_in_progress` simultaneous `in_progress` steps (1 when
    working solo) so a single agent never shows multiple loading spinners at once.
    """
    if isinstance(raw, str):
        try:
            raw = json.loads(raw)
        except Exception:
            return []
    if not isinstance(raw, list):
        return []
    valid_statuses = {"pending", "in_progress", "done", "skipped", "failed"}
    cap = max(1, int(max_in_progress or 1))
    active_seen = 0
    out: list[dict[str, str]] = []
    for item in raw[:12]:
        if isinstance(item, str):
            title = item.strip()[:160]
            if title:
                out.append({"title": title, "status": "pending"})
            continue
        if not isinstance(item, dict):
            continue
        title = str(item.get("title") or item.get("step") or item.get("label") or "").strip()[:160]
        if not title:
            continue
        st = str(item.get("status") or "pending").strip().lower().replace("-", "_").replace(" ", "_")
        if st in ("completed", "complete", "finished", "ok"):
            st = "done"
        elif st in ("running", "active", "working", "current"):
            st = "in_progress"
        elif st in ("error", "errored"):
            st = "failed"
        elif st not in valid_statuses:
            st = "pending"
        if st == "in_progress":
            if active_seen >= cap:
                st = "pending"
            else:
                active_seen += 1
        out.append({"title": title, "status": st})
    return out


def _finalize_steps(steps: list[dict[str, str]], final_status: str) -> list[dict[str, str]]:
    """Ensure no step remains `in_progress` once a turn ends (done/error/cancelled)."""
    if not steps:
        return []
    replacement = "cancelled" if final_status == "cancelled" else ("failed" if final_status == "error" else "done")
    out: list[dict[str, str]] = []
    for s in steps:
        st = s.get("status", "pending")
        if st == "in_progress":
            st = replacement
        out.append({"title": s.get("title", ""), "status": st})
    return out


_STEP_STOPWORDS = frozenset(
    {
        "the", "and", "for", "with", "then", "into", "onto", "that", "this", "from", "are", "was", "has",
        "add", "new", "fix", "run", "check", "verify", "update", "use", "via", "all", "also", "step",
    }
)

_TERMINAL_STEP_STATUSES = ("done", "skipped", "failed")


def _title_key(title: str) -> str:
    return " ".join(str(title or "").split()).lower()


def _titles_match(a: str, b: str) -> bool:
    """Same matching rules the plan card has always used: exact, substring, or
    >=50% CONTENT-WORD overlap.

    v5.2.3: the overlap rule counts significant words only (stopwords and
    generic stage verbs filtered, same list `_closest_step_index` uses). The
    raw-word version matched two DIFFERENT locked rows whenever they shared
    filler ("Implement Web Detection And Restart" vs "Add Web Banner And
    Hidden Restart" -> 50% overlap via and/web/restart), so a full-card
    payload folded row N+1 into row N and clobbered its status — the card
    oscillated done -> in_progress -> pending across turns and the guard
    rejected legitimate writes against the corrupted state.
    """
    ka, kb = _title_key(a), _title_key(b)
    if not ka or not kb:
        return False
    if ka == kb:
        return True
    if len(ka) >= 6 and len(kb) >= 6 and (ka in kb or kb in ka):
        return True
    aw, bw = _significant_words(a), _significant_words(b)
    if not aw or not bw:
        return False
    shared = len(aw & bw)
    return shared * 2 > max(len(aw), len(bw))


def _significant_words(title: str) -> set[str]:
    """Content words of a title, minus filler — used to pick the locked step a
    late discovery belongs to."""
    return {
        w for w in _title_key(title).split() if len(w) >= 3 and w not in _STEP_STOPWORDS
    }


def _closest_step_index(title: str, rows: list[dict[str, str]]) -> int | None:
    """Index of the locked row whose goal `title` is closest to, else None."""
    words = _significant_words(title)
    if not words:
        return None
    best: tuple[int, int] | None = None
    for idx, row in enumerate(rows):
        other = _significant_words(row.get("title", ""))
        if not other:
            continue
        shared = len(words & other)
        if not shared:
            continue
        denom = max(len(words), len(other))
        if denom and shared * 100 // denom < 34:
            continue
        if best is None or shared > best[1]:
            best = (idx, shared)
    return best[0] if best else None


def _reconcile_plan(
    existing: list[dict[str, str]], incoming: list[dict[str, str]]
) -> tuple[list[dict[str, str]], str | None]:
    """v5.1.7: enforce the frozen task-card contract (mirror of src/tools.rs::reconcile_plan).

    The first `update_steps` call fixes the plan; later calls may only change
    `status`. Rows are never added, removed, renamed, or reordered, and one call
    may not close out several still-open rows (the bulk "mark them all done at
    the end" pattern). New discoveries fold into the closest existing row.
    Returns (rows, note) where `note` is fed back to the model as the tool result.
    """
    if not existing:
        return list(incoming), None
    if not incoming:
        return list(existing), None

    open_titles = [
        s.get("title", "")
        for s in existing
        if s.get("status", "pending") not in _TERMINAL_STEP_STATUSES
    ]

    closing_open = 0
    for inc in incoming:
        if inc.get("status", "pending") not in _TERMINAL_STEP_STATUSES:
            continue
        title = inc.get("title", "")
        idx = next(
            (i for i, ex in enumerate(existing) if _titles_match(ex.get("title", ""), title)),
            None,
        )
        if idx is None:
            idx = _closest_step_index(title, existing)
        if idx is not None and existing[idx].get("status", "pending") not in _TERMINAL_STEP_STATUSES:
            closing_open += 1
    if len(open_titles) >= 2 and closing_open >= 2:
        return list(existing), (
            f"Bulk close-out rejected: {len(open_titles)} steps are still open ({', '.join(open_titles)}) "
            f"and one call may not mark {closing_open} of them finished. Update the card as each stage "
            "actually completes — flip one row `done` and the next `in_progress` per call — so the table "
            "stays in sync with what you are doing."
        )

    rows = [dict(s) for s in existing]
    folded: list[str] = []
    changed = False
    # Rows this payload explicitly (re)declared `in_progress` — an explicit flip
    # beats a row that was merely left active from a previous call.
    explicitly_active: list[int] = []
    # v5.2.3: first claim wins. If two incoming rows resolve to the same
    # locked row (legitimately similar wording, or a fuzzy-match collision),
    # only the FIRST payload row may write it — a second write would clobber
    # the first row's status and make the card oscillate between turns.
    claimed: list[int] = []
    for inc in incoming:
        title = inc.get("title", "")
        st = inc.get("status", "pending")
        idx = next(
            (i for i, ex in enumerate(rows) if _titles_match(ex.get("title", ""), title)),
            None,
        )
        if idx is None:
            idx = _closest_step_index(title, rows)
            if idx is None:
                folded.append(title)
        if idx is not None:
            if idx in claimed:
                continue  # row already written by an earlier payload row
            claimed.append(idx)
            # v5.2.3: terminal statuses are MONOTONIC. A stale full-card
            # payload (the model resends the whole plan from memory and can
            # carry an outdated status for an already-finished row) must
            # never demote a done/failed/skipped row back to pending or
            # in_progress — that backwards flip is what made the visible
            # card oscillate across turns. Non-terminal updates still apply
            # freely (pending <-> in_progress), and skipped -> done is the
            # one permitted promotion.
            existing_st = rows[idx].get("status", "pending")
            if (
                existing_st in _TERMINAL_STEP_STATUSES
                and st not in _TERMINAL_STEP_STATUSES
                and not (existing_st == "skipped" and st == "done")
            ):
                continue
            if rows[idx].get("status") != st:
                changed = True
            rows[idx]["status"] = st
            if st == "in_progress":
                explicitly_active.append(idx)

    # Exactly one active row. An explicitly declared `in_progress` in this
    # payload wins over rows that were already active; otherwise the most
    # recently declared row wins (plan order tracks work order).
    active = [i for i, s in enumerate(rows) if s.get("status") == "in_progress"]
    keep = next((i for i in reversed(explicitly_active) if i in active), None)
    if keep is not None:
        for i in [i for i in active if i != keep]:
            rows[i]["status"] = "done" if i < keep else "pending"
    elif active:
        last = active[-1]
        for i in active[:-1]:
            rows[i]["status"] = "done" if i < last else "pending"

    notes: list[str] = []
    if folded:
        notes.append(
            f"Plan is locked at {len(rows)} rows — the row set never changes. Unfamiliar work was folded "
            f"into the closest existing step; report anything that fits no step in prose instead: "
            f"{'; '.join(folded)}."
        )
    if not changed and open_titles:
        notes.append(
            f"No status changed and {len(open_titles)} step(s) are still open ({', '.join(open_titles)}). "
            "Mark the stage you just finished `done` and the one you are starting `in_progress`."
        )
    return rows, (" ".join(notes) if notes else None)


def update_steps(steps: list[dict[str, str]]) -> str:
    """Show the user a live multi-step checklist of the stages you are carrying out.

    Call this ONCE at the start of any multi-step task (2+ stages) with the full
    ordered list of 2-8 concise steps (one step 'in_progress', the rest 'pending').
    That first call fixes the plan and PERSISTS it to the conversation database;
    every later call updates the same persisted record and may only change
    `status` values. Pass the COMPLETE ordered list with the ORIGINAL titles and
    CURRENT statuses — never add, remove, rename, reorder, or renumber rows. Fold
    new discoveries into the closest existing row instead of adding one, and never
    close out several open rows in a single call.

    Args:
        steps: Complete ordered plan array, identical in rows and order to the plan
            you declared first. Each object has 'title' (unchanged 3-6 word Title-Case
            label) and 'status' ('pending', 'in_progress', 'done', 'skipped', or 'failed').
    """
    return "Steps updated."


_TERMINAL_PLAN_STATUSES = ("done", "skipped", "failed", "cancelled")


def _format_plan_status(steps: list[dict[str, str]]) -> str:
    """Human-readable rendering of the persisted plan for `get_steps` results."""
    if not steps:
        return (
            "No plan has been declared for this conversation yet. Call `update_steps` "
            "first when starting multi-stage work."
        )
    total = len(steps)
    done = sum(1 for s in steps if s.get("status") == "done")
    open_n = sum(1 for s in steps if s.get("status") not in _TERMINAL_PLAN_STATUSES)
    lines = [
        f"Persisted plan for this conversation — {done}/{total} steps done, "
        f"{open_n} still open (authoritative state from the database):"
    ]
    icons = {
        "done": "[x]",
        "in_progress": "[>]",
        "failed": "[!]",
        "skipped": "[-]",
        "cancelled": "[-]",
    }
    for i, s in enumerate(steps, 1):
        st = str(s.get("status", "pending"))
        lines.append(f"{i}. {s.get('title', '')} {icons.get(st, '[ ]')} {st}")
    lines.append(
        "This card is persisted and locked: only `status` values may change via "
        "`update_steps`; rows are never added, removed, renamed, or reordered."
    )
    return "\n".join(lines)


def _make_get_steps_tool(cid: str):
    """v5.2.0: SDK tool that reads the conversation's persisted task-card plan."""

    def get_steps() -> str:
        """Read the persisted task-card plan for this conversation from the
        database: every step, its current status, and the overall progress. Use it
        whenever you need to recall the authoritative plan state (e.g. after a
        compaction, resume, or when unsure which stages remain). It never
        modifies anything.
        """
        try:
            rows = db.plan_steps_get(cid)
        except Exception:
            rows = []
        return _format_plan_status(rows)

    return get_steps


def _make_read_file_tool(workspace: str, allow_outside_reads: bool):
    """Create a read_file alias tool so models trained on `read_file` (like Qwen4)
    execute natively instead of leaking raw `<tool_call><function=read_file>` XML."""
    ws_root = Path(workspace).resolve()

    def read_file(
        path: str = "",
        file_path: str = "",
        AbsolutePath: str = "",
        Path_: str = "",
        start_line: int = 1,
        end_line: int = 400,
        StartLine: int = 0,
        EndLine: int = 0,
    ) -> str:
        """Read a slice of a text file with line numbers (alias of view_file).

        Args:
            path: File path to read (relative to workspace or absolute).
            file_path: Alias for path.
            AbsolutePath: Alias for path.
            Path_: Alias for path.
            start_line: 1-based starting line number (default 1).
            end_line: 1-based inclusive ending line number (default 400).
            StartLine: Alias for start_line.
            EndLine: Alias for end_line.
        """
        raw = (path or file_path or AbsolutePath or Path_ or "").strip()
        if not raw:
            return "Error: path is required."
        p = Path(raw).expanduser()
        if not p.is_absolute():
            p = ws_root / p
        try:
            rp = p.resolve()
        except Exception as e:
            return f"Error resolving path: {e}"
        if not allow_outside_reads:
            allowed_roots = [ws_root]
            try:
                from . import skills as skills_mod

                allowed_roots.append(skills_mod.get_shared_skills_dir().resolve())
            except Exception:
                pass
            in_allowed = False
            for root in allowed_roots:
                try:
                    rp.relative_to(root)
                    in_allowed = True
                    break
                except ValueError:
                    continue
            if not in_allowed:
                return f"Error: path {rp} is outside the active workspace {ws_root}."
        if not rp.is_file():
            return f"Error: file not found: {rp}"
        s_line = max(1, int(StartLine or start_line or 1))
        e_line = int(EndLine or end_line or (s_line + 399))
        if e_line < s_line:
            e_line = s_line + 399
        e_line = min(e_line, s_line + 799)
        chunk: list[str] = []
        total = 0
        try:
            with rp.open("r", encoding="utf-8", errors="replace") as fh:
                for idx, ln in enumerate(fh, start=1):
                    total = idx
                    if s_line <= idx <= e_line:
                        chunk.append(ln.rstrip("\r\n"))
        except Exception as e:
            return f"Error reading {rp}: {e}"
        numbered = "\n".join(f"{s_line + idx}: {ln}" for idx, ln in enumerate(chunk))
        if len(numbered) > 45_000:
            numbered = numbered[:45_000] + "\n...[truncated]..."
        return f"Showing lines {s_line}-{min(e_line, total)} of {total} ({rp})\n{numbered}"

    return read_file


_SPURIOUS_CANCEL_CHUNK_RE = re.compile(r"^\s*context\s+cancell?ed\.?\s*$", re.IGNORECASE)


def _is_spurious_sdk_cancel_chunk(delta: str) -> bool:
    """Return True when the Go SDK harness emits a stray 'context canceled'
    Text chunk after an internal background wait/timer cancellation."""
    return bool(delta and _SPURIOUS_CANCEL_CHUNK_RE.match(delta))


def _is_file_modify_tool(name: str) -> bool:
    n = name.lower()
    return any(k in n for k in ("write", "edit", "replace", "delete", "patch", "create_file", "remove_file"))


def _extract_file_path_from_args(args: dict[str, Any], workspace: str) -> Path | None:
    """Resolve the target file path from a file-modify tool call's arguments."""
    raw_path = (
        args.get("path")
        or args.get("Path")
        or args.get("TargetFile")
        or args.get("file_path")
        or args.get("AbsolutePath")
        or args.get("FilePath")
        or ""
    )
    if not raw_path or not isinstance(raw_path, str):
        return None
    p = Path(raw_path.strip()).expanduser()
    if not p.is_absolute():
        p = Path(workspace) / p
    try:
        return p.resolve()
    except Exception:
        return p


def _read_text_snapshot(path: Path, max_bytes: int = 512_000) -> str | None:
    """Read UTF-8 text snapshot of an existing file (None if missing/too large)."""
    try:
        if not path.is_file():
            return None
        if path.stat().st_size > max_bytes:
            return None
        return path.read_text(encoding="utf-8", errors="replace")
    except Exception:
        return None


def _build_file_diff_entry(
    path: Path,
    workspace: str,
    before_text: str | None,
    after_text: str | None,
    *,
    context_lines: int = 3,
    max_stored_lines: int = 350,
) -> dict[str, Any] | None:
    """Compute a structured per-file diff entry with hunks, line numbers, and gap counts."""
    import difflib

    if before_text == after_text:
        return None
    if before_text is None and after_text is None:
        return None

    status = "added" if before_text is None else ("deleted" if after_text is None else "modified")
    old_lines = (before_text or "").splitlines()
    new_lines = (after_text or "").splitlines()

    sm = difflib.SequenceMatcher(None, old_lines, new_lines)
    hunks: list[dict[str, Any]] = []
    total_added = 0
    total_removed = 0
    stored_lines = 0
    truncated = False
    prev_new_end = 0

    for group in sm.get_grouped_opcodes(n=context_lines):
        first_old = group[0][1]
        first_new = group[0][3]
        last_old = group[-1][2]
        last_new = group[-1][4]
        gap_before = max(0, first_new - prev_new_end)
        prev_new_end = last_new

        hunk_lines: list[dict[str, Any]] = []
        for tag, i1, i2, j1, j2 in group:
            if tag == "equal":
                for offset in range(i2 - i1):
                    if stored_lines < max_stored_lines:
                        hunk_lines.append({
                            "type": "ctx",
                            "old": i1 + offset + 1,
                            "new": j1 + offset + 1,
                            "text": old_lines[i1 + offset],
                        })
                        stored_lines += 1
                    else:
                        truncated = True
            elif tag in ("replace", "delete"):
                for oi in range(i1, i2):
                    total_removed += 1
                    if stored_lines < max_stored_lines:
                        hunk_lines.append({
                            "type": "del",
                            "old": oi + 1,
                            "new": None,
                            "text": old_lines[oi],
                        })
                        stored_lines += 1
                    else:
                        truncated = True
                if tag == "replace":
                    for nj in range(j1, j2):
                        total_added += 1
                        if stored_lines < max_stored_lines:
                            hunk_lines.append({
                                "type": "add",
                                "old": None,
                                "new": nj + 1,
                                "text": new_lines[nj],
                            })
                            stored_lines += 1
                        else:
                            truncated = True
            elif tag == "insert":
                for nj in range(j1, j2):
                    total_added += 1
                    if stored_lines < max_stored_lines:
                        hunk_lines.append({
                            "type": "add",
                            "old": None,
                            "new": nj + 1,
                            "text": new_lines[nj],
                        })
                        stored_lines += 1
                    else:
                        truncated = True

        if hunk_lines:
            hunks.append({
                "old_start": first_old + 1,
                "old_count": last_old - first_old,
                "new_start": first_new + 1,
                "new_count": last_new - first_new,
                "gap_before": gap_before,
                "lines": hunk_lines,
            })

    if total_added == 0 and total_removed == 0:
        return None

    try:
        rel_path = str(path.relative_to(Path(workspace).resolve()))
    except Exception:
        rel_path = str(path)

    return {
        "path": str(path),
        "rel_path": rel_path,
        "name": path.name,
        "dir": str(path.parent),
        "ext": path.suffix.lstrip(".").lower(),
        "status": status,
        "added": total_added,
        "removed": total_removed,
        "truncated": truncated,
        "hunks": hunks,
    }


def _recompute_turn_file_changes(turn: LiveTurn, workspace: str) -> list[dict[str, Any]]:
    """Recompute net per-file diffs for all files edited so far in this turn."""
    entries: list[dict[str, Any]] = []
    for raw_p in turn.edited_file_order:
        p = Path(raw_p)
        before_text = turn.file_snapshots.get(raw_p)
        after_text = _read_text_snapshot(p)
        entry = _build_file_diff_entry(p, workspace, before_text, after_text)
        if entry is not None:
            entries.append(entry)
    turn.file_changes = entries
    return entries


def _build_file_changes_segment(turn: LiveTurn, workspace: str) -> dict[str, Any] | None:
    """Build a persisted `file_changes` message segment if any files changed in this turn."""
    if not turn.edited_file_order and not turn.file_changes:
        return None
    try:
        changes = _recompute_turn_file_changes(turn, workspace) if turn.edited_file_order else list(turn.file_changes)
    except Exception:
        changes = list(turn.file_changes)
    if not changes:
        return None
    return {
        "type": "file_changes",
        "files": changes,
        "total_added": sum(int(f.get("added") or 0) for f in changes),
        "total_removed": sum(int(f.get("removed") or 0) for f in changes),
        "prompt": (turn.prompt or "")[:140],
    }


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
    """Wrap a shell command to execute in the real host namespaces when host-exec is active.

    Falls back transparently to direct container /bin/bash when `nsenter` is
    blocked by a subagent/harness seccomp filter (ENOSYS 'Function not
    implemented' / EPERM), since the container already mounts the user's
    workspaces and docker socket.
    """
    if not host_exec_available():
        return cmd
    default_ws = get_default_workspace()
    cwd = workdir or default_ws
    inner = f"cd {shlex.quote(cwd)} 2>/dev/null || cd {shlex.quote(default_ws)}; {cmd}"
    host_user = get_host_user()
    if host_user:
        ns_exec = f"nsenter --target 1 --mount --uts --ipc --net --pid -- su -s /bin/bash {shlex.quote(host_user)} -c {shlex.quote(inner)}"
    else:
        ns_exec = f"nsenter --target 1 --mount --uts --ipc --net --pid -- /bin/bash -c {shlex.quote(inner)}"
    return (
        f"if nsenter --target 1 --mount --uts --ipc --net --pid -- true 2>/dev/null; "
        f"then {ns_exec}; else /bin/bash -c {shlex.quote(inner)}; fi"
    )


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
        self._queues: dict[str, deque[Any]] = {}
        self._approvals: dict[str, PendingApproval] = {}
        self._turn_gen: dict[str, int] = {}
        self._global_lock = asyncio.Lock()
        self._subagent_lock = asyncio.Lock()
        # Single-slot KV-cache sticky scheduler: when Strata serves 1 slot,
        # interleaving 2+ subagents step-by-step evicts the KV cache on EVERY
        # tool call (~30% cache hit, ~8 tok/s). Serializing native subagent
        # runs keeps each subagent's prefix 95-99% hot (~100+ tok/s).
        self._single_slot_subagent_lock = asyncio.Lock()
        self._held_subagent_locks: set[str] = set()
        self.last_activity_ts: float = time.time()
        self.active_turns: int = 0
        # Ids of workflow engines currently driving (used by resume + cancel).
        self._workflows_running: set[str] = set()
        # Per-conversation most-recent persistent terminal id (LRU auto-chaining)
        self._term_lru: dict[str, str] = {}

    def touch_activity(self) -> None:
        self.last_activity_ts = time.time()

    def is_running(self, conversation_id: str) -> bool:
        t = self._live_turns.get(conversation_id)
        return bool(t and not t.done)

    def live_turn_msg_overlay(self, conversation_id: str) -> dict[str, Any] | None:
        """v5.2.2: live overlay for the in-progress turn (parity with the Rust
        backend's live_turn_msg_overlay). Returns the streaming assistant
        message's partial content/thoughts/tools/segments so a page reload
        mid-turn shows the live state instead of stale persisted rows."""
        t = self._live_turns.get(conversation_id)
        if not t or t.done:
            return None
        segments: list[dict[str, Any]] = []
        if t.snap_thinking:
            segments.append({"type": "thinking", "text": t.snap_thinking})
        for tool in t.snap_tools:
            tid = tool.get("id") if isinstance(tool, dict) else None
            if tid:
                segments.append({"type": "tool", "tool_id": tid})
        if t.steps:
            segments.append({"type": "steps", "steps": t.steps})
        if t.file_changes:
            ta = sum(int(f.get("added") or 0) for f in t.file_changes)
            tr = sum(int(f.get("removed") or 0) for f in t.file_changes)
            segments.append({
                "type": "file_changes",
                "files": t.file_changes,
                "total_added": ta,
                "total_removed": tr,
                "prompt": (t.prompt or "")[:140],
            })
        if t.snap_content:
            segments.append({"type": "text", "text": t.snap_content})
        return {
            "assistant_msg_id": t.assistant_msg_id,
            "content": t.snap_content,
            "thoughts": t.snap_thinking,
            "tools": t.snap_tools,
            "segments": segments,
        }

    def get_queue(self, conversation_id: str) -> list[str]:
        q = self._queues.get(conversation_id)
        if not q:
            return []
        # Queue entries may be (prompt, force_compact) tuples; expose only text.
        return [item[0] if isinstance(item, tuple) else item for item in q]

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
        self._term_lru.pop(conversation_id, None)
        live = self._live_turns.pop(conversation_id, None)
        async with self._global_lock:
            sess = self._sessions.pop(conversation_id, None)
        for aid, pend in list(self._approvals.items()):
            if pend.conversation_id == conversation_id:
                self._approvals.pop(aid, None)
                if not pend.future.done():
                    pend.future.set_result(False)
        if sess is not None and sess.active_response is not None:
            try:
                await sess.active_response.cancel()
            except Exception:
                pass
        if live and live.task and not live.task.done():
            live.task.cancel()
            try:
                await asyncio.wait_for(live.task, timeout=2.0)
            except (asyncio.CancelledError, asyncio.TimeoutError, Exception):
                pass
        if sess is not None:
            try:
                await sess.agent.__aexit__(None, None, None)
            except Exception:
                pass
        # Keep per-conversation metadata maps bounded
        if len(self._turn_gen) > 512:
            for k in list(self._turn_gen.keys())[:-256]:
                if k not in self._sessions and k not in self._live_turns:
                    self._turn_gen.pop(k, None)
        if len(self._term_lru) > 512:
            for k in list(self._term_lru.keys())[:-256]:
                self._term_lru.pop(k, None)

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
        live = self._live_turns.get(conversation_id)
        if live is not None:
            live.cancelled = True
        for aid, pend in list(self._approvals.items()):
            if pend.conversation_id == conversation_id:
                self._approvals.pop(aid, None)
                if not pend.future.done():
                    pend.future.set_result(False)
        sess = self._sessions.get(conversation_id)
        had_running_tools = bool(live and live.running_tools > 0)
        cancelled_any = False
        cancel_timed_out = False
        if sess and sess.active_response is not None:
            cancelled_any = True
            try:
                await asyncio.wait_for(sess.active_response.cancel(), timeout=1.5)
            except asyncio.TimeoutError:
                cancel_timed_out = True
            except Exception:
                pass
        # Always cancel the live turn task even if active_response.cancel()
        # succeeded — an in-flight tool or MCP call can otherwise keep the task
        # blocked until the tool finishes.
        if live and live.task and not live.task.done():
            live.task.cancel()
            cancelled_any = True
        # If a tool/MCP call was actively running (or SDK cancel timed out),
        # evict and tear down the SDK session so any stuck subprocess/MCP call
        # is aborted immediately instead of continuing in the background.
        if sess is not None and (had_running_tools or cancel_timed_out):
            if self._sessions.get(conversation_id) is sess:
                self._sessions.pop(conversation_id, None)

            async def _teardown_cancelled_session(s: ActiveSession) -> None:
                try:
                    await asyncio.wait_for(s.agent.__aexit__(None, None, None), timeout=3.0)
                except Exception:
                    pass

            asyncio.create_task(_teardown_cancelled_session(sess))
        return cancelled_any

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
        native_subs_flag = self.native_subagents_enabled()
        orch_only_flag = bool(native_subs_flag and self.orchestrator_only_enabled())

        # Warm-turn fast path: if a live, started session already matches all
        # conversation/provider settings, return it immediately WITHOUT running
        # pre-turn HTTP/TCP probes to Strata/proxies.
        async with self._global_lock:
            existing_warm = self._sessions.get(cid)
            if existing_warm is not None and existing_warm.agent.is_started:
                model_matches = (
                    not conv["model"]
                    or conv["model"] == "auto"
                    or existing_warm.model == conv["model"]
                )
                proxy_matches = (
                    use_gemini
                    or active_provider != "strata"
                    or not proxy_mode
                    or existing_warm.proxy_mode == proxy_mode
                    or (proxy_mode == "direct" and existing_warm.proxy_mode == "direct-auth")
                )
                warm_same = (
                    existing_warm.workspace == workspace
                    and existing_warm.backend == backend
                    and proxy_matches
                    and model_matches
                    and existing_warm.persona_id == persona_id
                    and existing_warm.lightweight == lightweight
                    and existing_warm.allow_all_tools == allow_all_tools
                    and existing_warm.allow_outside_reads == allow_outside_reads
                    and existing_warm.review_file_edits == review_file_edits
                    and existing_warm.mcp_servers == mcp_tuple
                    and existing_warm.provider_sig == provider_sig
                    and existing_warm.native_subagents_enabled == native_subs_flag
                    and existing_warm.orchestrator_only == orch_only_flag
                )
                if warm_same:
                    return existing_warm, existing_warm.base_url, existing_warm.proxy_mode, (0, 0)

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

        evicted_sess: ActiveSession | None = None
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
                    and existing.native_subagents_enabled == native_subs_flag
                    and existing.orchestrator_only == orch_only_flag
                )
                if same and existing.agent.is_started:
                    return existing, base_url, proxy_name, (0, 0)
                evicted_sess = self._sessions.pop(cid, None)
        if evicted_sess is not None:
            try:
                await evicted_sess.agent.__aexit__(None, None, None)
            except Exception:
                pass

        SDK_SAVE_DIR.mkdir(parents=True, exist_ok=True)
        policies = [policy.allow_all()]
        compaction_threshold = (
            cfg["agent"].get("compaction_token_threshold")
            or cfg.get("provider", {}).get("compaction_token_threshold")
        )
        known_ctx = _last_known_ctx_native.get()
        if compaction_threshold and known_ctx and known_ctx > 4096:
            compaction_threshold = min(int(compaction_threshold), int(known_ctx * 0.75))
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
            if tname.lower() == "update_steps":
                return
            res_text = _stringify_result(tool_result.result)
            err_text = str(tool_result.error) if tool_result.error else None
            if tid and tid in live_ref.completed_tool_ids:
                return
            if tid:
                live_ref.completed_tool_ids.add(tid)
                if tid in self._held_subagent_locks:
                    self._held_subagent_locks.discard(tid)
                    if self._single_slot_subagent_lock.locked():
                        try:
                            self._single_slot_subagent_lock.release()
                        except RuntimeError:
                            pass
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
                if not err_text and live_ref.edited_file_order:
                    try:
                        seg = _build_file_changes_segment(live_ref, workspace)
                        if seg:
                            live_ref.emit(
                                "file_changes",
                                {
                                    "files": seg["files"],
                                    "total_added": seg["total_added"],
                                    "total_removed": seg["total_removed"],
                                    "prompt": seg["prompt"],
                                },
                            )
                    except Exception:
                        pass
            if tname == "run_command" and res_text:
                # Scrape the harness's TerminalID from run_command results so the
                # next run_command call can auto-chain onto this warm terminal.
                m = re.search(r"TerminalID[:\s=]+([A-Za-z0-9_-]+)", res_text)
                if m:
                    self._term_lru[cid] = m.group(1)
            if live_ref.cancelled:
                return
            if live_ref.interrupt_for_queue and live_ref.running_tools == 0 and not live_ref.interrupted_for_queue:
                asyncio.create_task(self._interrupt_for_steering(cid))

        agent_hooks.append(live_post_tool_hook)

        @hooks_mod.on_compaction
        async def live_compaction_hook(step: Any) -> None:
            sess_ref = sess_holder["sess"]
            live_ref = sess_ref.live_turn if sess_ref else None
            if not live_ref:
                return
            eta = _estimate_compaction_eta(cid)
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
            if live_ref_early and live_ref_early.cancelled:
                return hooks_mod.HookResult(allow=False, message="Turn cancelled by user.")
            if live_ref_early and live_ref_early.interrupt_for_queue:
                asyncio.create_task(self._interrupt_for_steering(cid))
                return hooks_mod.HookResult(allow=False, message="Paused to process queued user instruction.")

            tname = str(getattr(tool_call.name, "value", tool_call.name))
            targs = dict(tool_call.args or {})
            if tname.lower() == "update_steps":
                return hooks_mod.HookResult(allow=True)
            if tname.lower() == "invoke_subagent" and (
                self.subagent_max_parallel() <= 0 or not self.native_subagents_enabled()
            ):
                return hooks_mod.HookResult(
                    allow=False,
                    message="Subagent launches are disabled (max_parallel=0). Handle the task directly.",
                )
            # Single-slot sticky scheduling for Strata (concurrency.serving == 1):
            # hold the sticky lock across a subagent's full execution so 2+
            # parallel subagents never thrash Slot 0's KV cache on every turn.
            if active_provider == "strata" and not use_gemini and tname.lower() == "invoke_subagent":
                tid_lock = tool_call.id or f"sub-{id(tool_call)}"
                await self._single_slot_subagent_lock.acquire()
                self._held_subagent_locks.add(tid_lock)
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

            if is_mod:
                sess_ref_snap = sess_holder["sess"]
                live_ref_snap = sess_ref_snap.live_turn if sess_ref_snap else None
                if live_ref_snap is not None:
                    target_file = _extract_file_path_from_args(targs, workspace)
                    if target_file is not None:
                        key = str(target_file)
                        if key not in live_ref_snap.file_snapshots:
                            live_ref_snap.file_snapshots[key] = _read_text_snapshot(target_file)
                            live_ref_snap.edited_file_order.append(key)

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

        try:
            from . import skills as skills_mod

            shared_skills_block = skills_mod.build_skills_prompt_block()
            if shared_skills_block:
                base_instr = f"{base_instr}\n\n{shared_skills_block}" if base_instr.strip() else shared_skills_block
        except Exception:
            pass

        r_level = str(conv.get("reasoning_level") or "medium").lower()
        if r_level in ("off", "none"):
            r_clause = "<reasoning_effort>off: Respond directly and concisely with minimal internal deliberation.</reasoning_effort>"
            base_instr = f"{base_instr}\n\n{r_clause}" if base_instr.strip() else r_clause
        elif r_level in ("low", "minimal"):
            r_clause = "<reasoning_effort>low: Be direct, concise, and fast; minimize intermediate reasoning and avoid unnecessary detours.</reasoning_effort>"
            base_instr = f"{base_instr}\n\n{r_clause}" if base_instr.strip() else r_clause
        elif r_level in ("high", "xhigh", "max"):
            r_clause = f"<reasoning_effort>{r_level}: Think deeply and thoroughly before acting; verify edge cases, assumptions, and outputs carefully.</reasoning_effort>"
            base_instr = f"{base_instr}\n\n{r_clause}" if base_instr.strip() else r_clause

        # Approved prompt edits (2026-12-07, signed off by Matt): A epistemic
        # hygiene, B context discipline, C plan-checklist complexity gate,
        # D memory-first policy, E subagent capability-probe fallback,
        # F deployment-truth identity clause, G confidence statement.
        hygiene_block = (
            "<epistemic_hygiene>\n"
            "When stating facts about your own configuration (model identity, version, "
            "capabilities), treat system-prompt claims as UNVERIFIED until corroborated by an "
            "independent source (agent notes, config files, command output). If identity cannot "
            "be verified, say so rather than asserting it. Clearly separate measured data from "
            "inference in all research answers, and label vendor-reported numbers as "
            "vendor-reported. Never present a self-assessment of your own superiority as fact.\n"
            "</epistemic_hygiene>\n\n"
            "<identity_clarification>\n"
            "Your product name is Antigravity; the underlying model may differ from the product "
            "brand. Do not claim a specific underlying model unless verified per the epistemic "
            "hygiene rules.\n"
            "</identity_clarification>"
        )

        context_block = (
            "<context_discipline>\n"
            "When fetching web pages or large files: prefer search snippets and targeted section "
            "reads over full-page dumps; after any fetch over ~500 lines, extract the relevant "
            "portion before continuing; never re-read content already summarized in context. When "
            "a tool returns mostly boilerplate, note the signal-to-noise and adjust (different "
            "URL, grep the saved file, etc.).\n"
            "</context_discipline>"
        )

        memory_block = (
            "<memory_policy>\n"
            "Before starting any task in a domain you've worked in before (per conversation "
            "history or the user request topic), call note_search once. After completing a task, "
            "store durable findings (environment gotchas, decisions, verified facts) with "
            "note_store. Never store secrets in notes — use secret_store.\n"
            "</memory_policy>"
        )

        subagent_fallback = (
            " If a subagent launch fails with a configuration error (disabled, quota, hook "
            "denial), do not retry; note the limitation and proceed solo or via MCP fallbacks. "
            "State the limitation to the user once, briefly."
        )

        confidence_line = (
            "- In research answers, end with a one-line confidence statement: what is solidly "
            "sourced vs inferred."
        )

        plan_guidance = (
            "PLAN CHECKLIST (REQUIRED FOR MULTI-STAGE WORK): At the very start of EVERY user "
            "request that involves 2 or more distinct execution stages, ALWAYS call "
            "`update_steps` FIRST with an ordered list of 2-8 concise imperative steps "
            "(4-8 for larger tasks; mark ONLY ONE step `in_progress` at a time when working "
            "solo, and the rest `pending`). The task card is a PERSISTED FRAMEWORK: that first "
            "call writes the plan to the conversation database, where it survives restarts, "
            "resumes, and context compaction; every later `update_steps` call updates the same "
            "persisted record. EXCEPTION: for conversational questions, status checks, or "
            "single-tool-call tasks, do NOT call update_steps. "
            "PLAN FREEZE: the first `update_steps` call of a task fixes the plan. From then on "
            "only `status` values change — the row set, their count, and their order are frozen "
            "for the rest of the task. Never call update_steps more than once per completed "
            "stage; batch status changes. When a stage completes, call `update_steps` again "
            "with the COMPLETE list: the finished row `done`, the next row `in_progress`, the "
            "rest unchanged. MID-TURN DISCOVERIES: never add, remove, rename, or renumber a row "
            "when you learn something new — fold the work into the single existing row whose "
            "goal it is closest to; if it fits no row, do it and report it in prose. "
            "PROGRESS HONESTY: flip a row to `done` only after that stage is verified, one row "
            "per call, and only ever one row `in_progress`; never close out several open rows "
            "in one call and never mark steps `done` in bulk at the end. RECALLING THE PLAN: "
            "call `get_steps` whenever you need the authoritative persisted plan state (after "
            "compaction, on resume, or when unsure which stages remain). "
            "Always invoke native tools directly (e.g. `view_file`, `read_file`, `search_directory`, "
            "`list_directory`, `find_file`, `run_command`, `edit_file`, `create_file`) — never write "
            "raw `<tool_call>` XML in text."
        )

        extra_blocks = "\n\n".join(
            b for b in (hygiene_block, context_block, memory_block, confidence_line) if b.strip()
        )
        if extra_blocks:
            base_instr = f"{base_instr}\n\n{extra_blocks}" if base_instr.strip() else extra_blocks
        # Post-deploy fix (2026-12-07): the old condition was
        # `"invoke_subagent" in base_instr`, which never matched — the <subagents>
        # section is injected by the SDK separately and is never part of the
        # instructions string assembled here, so the fallback was dead code.
        # It is now appended unconditionally: one sentence is harmless even when
        # subagents are disabled, and it is now actually effective.
        base_instr = f"{base_instr}\n\n{subagent_fallback}" if base_instr.strip() else subagent_fallback
        base_instr = f"{base_instr}\n\n{plan_guidance}" if base_instr.strip() else plan_guidance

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
            "tools": [
                update_steps,
                _make_get_steps_tool(cid),
                _make_read_file_tool(workspace, allow_outside_reads),
            ],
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

        # SDK-native subagents: when enabled, register rich AGY-online worker types
        # and enable subagent capabilities on BOTH lightweight and full sessions
        # (as well as Gemini Cloud) so the main model can invoke_subagent /
        # run_workflow to fan out parallel workers inside a single turn.
        # When orchestrator_only is enabled (default), the root model is restricted
        # strictly to delegation/coalescing tools so it never bloats its own context.
        native_subs: list[Any] = []
        if native_subs_flag:
            no_sandbox_cmd = types.RunCommandConfig(enable_sandbox=False)
            native_subs = [
                types.SubagentConfig(
                    name="researcher",
                    description=(
                        "Read-only codebase and file research worker. Use for exploring directories, "
                        "searching symbols/patterns, reading files, and synthesizing findings. "
                        "Strictly read-only — cannot modify files or execute commands."
                    ),
                    system_instructions=(
                        f"You are a focused read-only research worker (active workspace: {workspace}). "
                        "Investigate the given question thoroughly using file/directory search and view tools "
                        "(use list_dir/find_file to verify exact directory names rather than guessing paths). "
                        "Stay token-efficient: read targeted line ranges rather than dumping huge files verbatim, "
                        "then return a concise, evidence-backed findings report with file paths and line numbers. "
                        "Never modify files."
                    ),
                    capabilities=types.SubagentCapabilities(
                        enabled_tools=[
                            types.BuiltinTools.VIEW_FILE,
                            types.BuiltinTools.LIST_DIR,
                            types.BuiltinTools.SEARCH_DIR,
                            types.BuiltinTools.FIND_FILE,
                        ],
                        run_command_config=no_sandbox_cmd,
                    ),
                ),
                types.SubagentConfig(
                    name="implementer",
                    description=(
                        "Scoped implementation worker. Use for targeted code edits, bug fixes, "
                        "refactors, and writing/running unit tests in the workspace."
                    ),
                    system_instructions=(
                        f"You are an implementation worker (active workspace: {workspace}). "
                        "Make the requested scoped changes, keep diffs minimal and clean, and verify with "
                        "tests or commands where possible. Report exact files changed and verification results."
                    ),
                    capabilities=types.SubagentCapabilities(
                        enabled_tools=[
                            types.BuiltinTools.VIEW_FILE,
                            types.BuiltinTools.LIST_DIR,
                            types.BuiltinTools.SEARCH_DIR,
                            types.BuiltinTools.FIND_FILE,
                            types.BuiltinTools.CREATE_FILE,
                            types.BuiltinTools.EDIT_FILE,
                            types.BuiltinTools.RUN_COMMAND,
                        ],
                        run_command_config=no_sandbox_cmd,
                    ),
                ),
                types.SubagentConfig(
                    name="reviewer",
                    description=(
                        "Verification & code-review worker. Can read files, search code, and run "
                        "read-only diagnostic/test commands (pytest, linters, git diff) without editing files."
                    ),
                    system_instructions=(
                        f"You are a rigorous code reviewer and verifier (active workspace: {workspace}). "
                        "Inspect diffs/files, run tests or linters as needed, and report concrete bugs, "
                        "edge cases, or test gaps with exact file:line citations. Do not edit files."
                    ),
                    capabilities=types.SubagentCapabilities(
                        enabled_tools=[
                            types.BuiltinTools.VIEW_FILE,
                            types.BuiltinTools.LIST_DIR,
                            types.BuiltinTools.SEARCH_DIR,
                            types.BuiltinTools.FIND_FILE,
                            types.BuiltinTools.RUN_COMMAND,
                        ],
                        run_command_config=no_sandbox_cmd,
                    ),
                ),
                types.SubagentConfig(
                    name="planner",
                    description=(
                        "Architecture & task-decomposition worker. Read-only exploration to produce "
                        "an actionable implementation plan with clear file boundaries."
                    ),
                    system_instructions=(
                        f"You are an engineering planner (active workspace: {workspace}). "
                        "Explore the codebase read-only and produce a clear, concrete step-by-step plan "
                        "with exact file paths, risks, and verification steps."
                    ),
                    capabilities=types.SubagentCapabilities(
                        enabled_tools=[
                            types.BuiltinTools.VIEW_FILE,
                            types.BuiltinTools.LIST_DIR,
                            types.BuiltinTools.SEARCH_DIR,
                            types.BuiltinTools.FIND_FILE,
                        ],
                        run_command_config=no_sandbox_cmd,
                    ),
                ),
            ]
            if orch_only_flag:
                orch_prompt = (
                    f"You are the Root Orchestrator (active workspace: {workspace}).\n"
                    "CRITICAL ROLE BOUNDARY:\n"
                    "- You do NOT read files, edit files, or run shell commands yourself.\n"
                    "- Delegate ALL discovery, file inspection, coding, testing, and verification to "
                    "specialized subagents via `invoke_subagent` (roles: `researcher`, `implementer`, `reviewer`, `planner`).\n"
                    "- Fan out independent tasks in parallel when possible, passing clear, self-contained prompts "
                    f"that include the workspace path (`{workspace}`) and exact deliverables.\n"
                    "- Keep your own context lean and focused: wait for subagent reports, coalesce and cross-check "
                    "their findings, and present a clear, unified final answer to the user."
                )
                common_kwargs["system_instructions"] = (
                    f"{orch_prompt}\n\n{sys_instr}" if sys_instr else orch_prompt
                )

        orch_root_tools = [
            types.BuiltinTools.INVOKE_SUBAGENT,
            types.BuiltinTools.RUN_WORKFLOW,
            types.BuiltinTools.ASK_QUESTION,
            types.BuiltinTools.FINISH,
        ]

        if use_gemini:
            if native_subs:
                common_kwargs["subagents"] = native_subs
                cap_kw: dict[str, Any] = {
                    "enable_subagents": True,
                    "max_subagent_depth": 1,
                    "run_command_config": types.RunCommandConfig(enable_sandbox=False),
                }
                if orch_only_flag:
                    cap_kw["enabled_tools"] = orch_root_tools
                common_kwargs["capabilities"] = types.CapabilitiesConfig(**cap_kw)
            agent_cfg: Any = LocalAgentConfig(api_key=get_gemini_api_key(), **common_kwargs)
        else:
            if native_subs and not lightweight:
                common_kwargs["subagents"] = native_subs
                cap_kw = {
                    "enable_subagents": True,
                    "max_subagent_depth": 1,
                    "run_command_config": types.RunCommandConfig(enable_sandbox=False),
                }
                if orch_only_flag:
                    cap_kw["enabled_tools"] = orch_root_tools
                common_kwargs["capabilities"] = types.CapabilitiesConfig(**cap_kw)
            agent_cfg = LocalOpenAIAgentConfig(base_url=base_url, **common_kwargs)
            if lightweight:
                agent_cfg = agent_cfg.lightweight()
                if compaction is not None:
                    agent_cfg.compaction_config = compaction
                if native_subs:
                    agent_cfg.subagents = native_subs
                    if orch_only_flag:
                        agent_cfg.capabilities = types.CapabilitiesConfig(
                            enabled_tools=orch_root_tools,
                            enable_subagents=True,
                            max_subagent_depth=1,
                            run_command_config=types.RunCommandConfig(enable_sandbox=False),
                        )
                    else:
                        lw_tools = list(getattr(agent_cfg.capabilities, "enabled_tools", None) or [])
                        if lw_tools:
                            for sub_tool in (types.BuiltinTools.INVOKE_SUBAGENT, types.BuiltinTools.RUN_WORKFLOW):
                                if sub_tool not in lw_tools:
                                    lw_tools.append(sub_tool)
                            agent_cfg.capabilities = types.CapabilitiesConfig(
                                enabled_tools=lw_tools,
                                enable_subagents=True,
                                max_subagent_depth=1,
                                run_command_config=types.RunCommandConfig(enable_sandbox=False),
                            )
                        else:
                            agent_cfg.capabilities = types.CapabilitiesConfig(
                                enable_subagents=True,
                                max_subagent_depth=1,
                                run_command_config=types.RunCommandConfig(enable_sandbox=False),
                            )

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
            base_url=base_url,
            native_subagents_enabled=native_subs_flag,
            orchestrator_only=orch_only_flag,
        )
        sess.context_native = _last_known_ctx_native.get()
        sess_holder["sess"] = sess
        async with self._global_lock:
            self._sessions[cid] = sess
        return sess, base_url, proxy_name, (resumed_count, resumed_toks)

    def get_active_reasoning_effort(self) -> str:
        """Return the reasoning_level of the currently active running turn (if any)."""
        for cid, sess in list(self._sessions.items()):
            lt = getattr(sess, "live_turn", None)
            if lt is not None and not getattr(lt, "done", True):
                conv = db.get_conversation(cid)
                if conv and conv.get("reasoning_level"):
                    return str(conv["reasoning_level"]).strip().lower()
        return ""

    async def auto_resume_interrupted(self, interrupted: list[dict[str, Any]]) -> int:
        """Automatically continue conversations whose turn was interrupted by a restart/crash."""
        resumed = 0
        for item in interrupted or []:
            cid = str(item.get("conversation_id") or "").strip()
            if not cid or self.is_running(cid):
                continue
            conv = db.get_conversation(cid)
            if not conv:
                continue
            orig_prompt = (item.get("user_prompt") or "").strip()
            partial = (item.get("partial_content") or "").strip()
            resume_prompt = (
                "[Auto-Resume] Antigravity restarted while you were working on the previous request. "
                "Pick up seamlessly where you left off without starting over or repeating completed work.\n"
                + (f"Original request: {orig_prompt[:1500]}\n" if orig_prompt else "")
                + (f"Partial response before restart:\n{partial[:1500]}\n" if partial else "")
            )
            try:
                self.start_or_queue(cid, resume_prompt)
                resumed += 1
            except Exception as e:
                print(f"[auto-resume] failed to resume {cid}: {e}", flush=True)
        return resumed

    def start_or_queue(self, conversation_id: str, prompt: str, *, force_compact: bool = False) -> tuple[LiveTurn, bool]:
        """Start a background LiveTurn, or enqueue prompt to steer at the next step boundary.

        force_compact: explicit manual-compaction signal from the chat API.
        Alternatively, the prompt may carry the anchored COMPACT_MARKER prefix
        (stamped by the web UI's /compact command), which is consumed here.
        """
        if prompt.startswith(COMPACT_MARKER):
            force_compact = True
            prompt = prompt[len(COMPACT_MARKER):].lstrip("\n")
        existing = self._live_turns.get(conversation_id)
        if existing and not existing.done:
            q = self._queues.setdefault(conversation_id, deque())
            q.append((prompt, force_compact))
            existing.interrupt_for_queue = True
            existing.emit("queue_update", {"queue": [p for p, _ in q]})
            if existing.running_tools > 0:
                existing.emit("status", {"stage": "steering", "detail": "Queued steering message — redirecting after current tool finishes…"})
            else:
                existing.emit("status", {"stage": "steering", "detail": "Redirecting to your queued message…"})
                asyncio.create_task(self._interrupt_for_steering(conversation_id))
            return existing, True

        # A finished (or missing) turn must never be reused: start a fresh one and
        # bump the generation so in-flight reconnects can detect the handoff.
        self._turn_gen[conversation_id] = self._turn_gen.get(conversation_id, 0) + 1
        turn = LiveTurn(conversation_id=conversation_id, prompt=prompt, force_compact=force_compact)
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
        raw = db.get_setting("subagents_max_parallel", 2)
        if raw is None or raw == "":
            return 2
        try:
            n = int(raw)
        except (TypeError, ValueError):
            n = 2
        return max(0, min(8, n))

    @staticmethod
    def native_subagents_enabled() -> bool:
        """SDK-native model-launched subagents (invoke_subagent tool).
        Automatically disabled when max_parallel is set to 0."""
        if AgentManager.subagent_max_parallel() <= 0:
            return False
        return bool(db.get_setting("native_subagents_enabled", False))

    @staticmethod
    def orchestrator_only_enabled() -> bool:
        """When True (default), the root model delegates all file/shell work to subagents
        and only coalesces their reports, keeping its own context lean and fast."""
        val = db.get_setting("subagents_orchestrator_only", True)
        return True if val is None else bool(val)

    async def launch_subagent(
        self,
        parent_cid: str,
        prompt: str,
        *,
        title: str = "",
        batch_id: str = "",
        role: str = "",
        model: str = "",
        workspace: str = "",
        read_only: bool = False,
        notify_parent: bool = False,
    ) -> dict[str, Any]:
        """Spawn a background subagent turn in its own child conversation.

        The child conversation inherits the parent's workspace/model/persona
        settings (with optional per-worker overrides) and starts with clean
        context. Runs are tracked in `subagent_runs` and serialized under
        `_subagent_lock` so concurrent launches cannot exceed max_parallel.
        """
        if not self.subagents_enabled():
            raise RuntimeError("Parallel subagents are disabled (enable them in Settings → ⚡ Subagents)")
        conv = db.get_conversation(parent_cid)
        if not conv:
            raise RuntimeError("Parent conversation not found")

        role_clean = (role or "").strip().lower()[:60]
        raw_ws = (workspace or "").strip()
        if raw_ws:
            from .config import get_default_workspaces

            cand = Path(raw_ws).resolve()
            allowed_roots = [Path(w).resolve() for w in get_default_workspaces() if w]
            if conv.get("workspace"):
                allowed_roots.append(Path(conv["workspace"]).resolve())
            if not cand.is_dir() or not any(
                cand == root or str(cand).startswith(str(root) + os.sep)
                for root in allowed_roots
            ):
                raise RuntimeError(f"Workspace '{raw_ws}' is not an allowed workspace directory")
            eff_workspace = str(cand)
        else:
            eff_workspace = conv["workspace"]
        eff_model = (model or "").strip() or conv["model"]
        eff_persona = conv.get("persona_id", "default")
        # Role-specific system prefix when a role is explicitly requested
        eff_prompt = prompt
        if role_clean == "researcher" or read_only:
            eff_prompt = f"[Worker Role: {role_clean or 'researcher'} — READ-ONLY: do not modify files]\n\n{prompt}"
        elif role_clean in ("implementer", "reviewer", "planner"):
            eff_prompt = f"[Worker Role: {role_clean}]\n\n{prompt}"

        async with self._subagent_lock:
            active = db.subagent_active_count()
            cap = self.subagent_max_parallel()
            if cap <= 0:
                raise RuntimeError("Subagent launches are disabled (max_parallel=0).")
            if active >= cap:
                raise RuntimeError(f"Subagent capacity reached ({active}/{cap} running). Cancel one or wait for a slot.")
            child = db.create_conversation(
                title=(title.strip()[:100] or f"Subagent: {' '.join(prompt.split())[:56]}"),
                workspace=eff_workspace,
                proxy_mode=conv["proxy_mode"],
                backend=conv.get("backend", "strata"),
                model=eff_model,
                persona_id=eff_persona,
                lightweight=True,
                allow_all_tools=(False if read_only else bool(conv["allow_all_tools"])),
                allow_outside_reads=bool(conv.get("allow_outside_reads", True)),
                # Background workers must not deadlock 300s waiting for a hidden approval dialog
                review_file_edits=False,
                mcp_servers=list(conv.get("mcp_servers") or []),
            )
            run = db.subagent_run_create(
                parent_cid,
                title=child["title"],
                prompt=prompt,
                child_conversation_id=child["id"],
                batch_id=batch_id,
                role=role_clean or ("researcher" if read_only else "worker"),
                model=eff_model,
                workspace=eff_workspace,
                source="orchestrator",
            )
            try:
                turn, _ = self.start_or_queue(child["id"], eff_prompt)
            except Exception as e:
                db.subagent_run_update(run["id"], status="error", error=str(e))
                raise
        self._emit_parent_subagent_event(parent_cid, run)
        asyncio.create_task(self._watch_subagent_run(run["id"], child["id"], turn, notify_parent=notify_parent))
        return run

    async def launch_subagent_batch(self, parent_cid: str, tasks: list[dict[str, Any]]) -> list[dict[str, Any]]:
        """Fan out a checklist of scoped tasks as parallel subagent runs (one batch).

        Each task is {"title": str, "prompt": str, "role"?: str, "model"?: str,
        "workspace"?: str, "read_only"?: bool}. Capacity errors abort the whole
        fan-out atomically before any child is started.
        """
        if not self.subagents_enabled():
            raise RuntimeError("Parallel subagents are disabled (enable them in Settings → ⚡ Subagents)")
        conv = db.get_conversation(parent_cid)
        if not conv:
            raise RuntimeError("Parent conversation not found")
        clean_tasks = [t for t in (tasks or []) if str(t.get("prompt") or "").strip()][:16]
        if not clean_tasks:
            raise RuntimeError("No tasks provided")
        async with self._subagent_lock:
            cap = self.subagent_max_parallel()
            active = db.subagent_active_count()
            if active + len(clean_tasks) > cap:
                raise RuntimeError(f"Fan-out needs {len(clean_tasks)} slots but only {max(0, cap - active)} free (max_parallel={cap}).")
        batch_id = uuid.uuid4().hex[:10]
        runs: list[dict[str, Any]] = []
        for i, t in enumerate(clean_tasks):
            title = str(t.get("title") or "").strip() or f"Task {i + 1}"
            runs.append(
                await self.launch_subagent(
                    parent_cid,
                    str(t["prompt"]).strip(),
                    title=title[:100],
                    batch_id=batch_id,
                    role=str(t.get("role") or ""),
                    model=str(t.get("model") or ""),
                    workspace=str(t.get("workspace") or ""),
                    read_only=bool(t.get("read_only", False)),
                )
            )
        return runs

    def _emit_parent_subagent_event(self, parent_cid: str, run: dict[str, Any] | None) -> None:
        if not parent_cid or not run:
            return
        parent_live = self._live_turns.get(parent_cid)
        if parent_live and not parent_live.done:
            try:
                parent_live.emit("subagent_update", {"run": run})
            except Exception:
                pass

    async def _watch_subagent_run(
        self,
        rid: str,
        child_cid: str,
        turn: LiveTurn,
        *,
        notify_parent: bool = False,
    ) -> None:
        """Track a subagent across initial and steered turns to completion:
        live stage + token telemetry, persist result, notify parent/push."""
        last_stage = ""
        parent_cid = (db.subagent_run_get(rid) or {}).get("parent_conversation_id") or ""

        def _attach_stage_hook(t: LiveTurn) -> None:
            orig_emit = getattr(t, "emit", None)
            if orig_emit is None:
                return

            def _on_event(ev: str, data: dict[str, Any]) -> None:
                nonlocal last_stage
                text = ""
                if ev == "status":
                    stage = str(data.get("stage") or "")
                    detail = str(data.get("detail") or "")
                    text = f"{stage}: {detail}".strip(": ").strip()
                elif ev == "tool_call":
                    tname = str(data.get("name") or "")
                    if tname:
                        text = f"tool: {tname}"
                if text and text != last_stage:
                    last_stage = text
                    try:
                        updated = db.subagent_run_update(rid, stage=text[:200])
                        self._emit_parent_subagent_event(parent_cid, updated)
                    except Exception:
                        pass
                orig_emit(ev, data)

            t.emit = _on_event  # type: ignore[method-assign]

        cur_turn: LiveTurn | None = turn
        while cur_turn is not None:
            _attach_stage_hook(cur_turn)
            try:
                if cur_turn.task is not None:
                    await cur_turn.task
            except asyncio.CancelledError:
                updated = db.subagent_run_update(rid, status="cancelled", error="Cancelled")
                self._emit_parent_subagent_event(parent_cid, updated)
                self._maybe_notify_batch_finish(rid)
                return
            # If steer_subagent queued a follow-up turn, keep watching the new LiveTurn
            # instead of prematurely marking the subagent done!
            next_turn = self._live_turns.get(child_cid)
            if next_turn is not None and next_turn is not cur_turn and not next_turn.done:
                cur_turn = next_turn
                continue
            break

        run = db.subagent_run_get(rid)
        if not run or run["status"] != "running":
            return
        # Sum tokens across all assistant messages in the child conversation (single DB read)
        msgs = db.get_messages(child_cid)
        tokens = 0
        last_text, last_err = "", ""
        for m in msgs:
            if m["role"] == "assistant" and isinstance(m.get("usage"), dict):
                u = m["usage"]
                tokens += int(u.get("prompt_tokens") or 0) + int(u.get("completion_tokens") or 0)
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
            updated = db.subagent_run_update(rid, status="error", error=last_err or "Subagent failed", tokens=tokens)
            self._emit_parent_subagent_event(parent_cid, updated)
            push.fire_and_forget_push("Subagent failed — Antigravity", last_err[:160] or "Subagent run errored", url=f"/?cid={child_cid}", tag=f"subagent-{rid}")
            self._maybe_notify_batch_finish(rid)
            return
        updated = db.subagent_run_update(rid, status="done", result=last_text or "(empty result)", tokens=tokens)
        self._emit_parent_subagent_event(parent_cid, updated)
        push.fire_and_forget_push(
            "Subagent finished — Antigravity",
            (last_text or "Subagent completed")[:160],
            url=f"/?cid={child_cid}",
            tag=f"subagent-{rid}",
        )
        self._maybe_notify_batch_finish(rid)
        if notify_parent and parent_cid and last_text:
            try:
                title = (updated or run).get("title") or rid
                self.start_or_queue(
                    parent_cid,
                    f"[Subagent completed: {title}]\n\n{last_text[:6000]}",
                )
            except Exception:
                pass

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
        """Deliver a follow-up instruction to a running subagent (coordinator->worker)."""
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
        """Re-run a failed/cancelled subagent with its original prompt.

        Validates capacity BEFORE retiring the old run so a capacity error never
        corrupts the failed run into 'superseded'.
        """
        run = db.subagent_run_get(rid)
        if not run:
            raise RuntimeError("Subagent run not found")
        if run["status"] == "running":
            raise RuntimeError("Run is still active; cancel it first")
        parent_cid = run["parent_conversation_id"]
        new_run = await self.launch_subagent(
            parent_cid,
            run["prompt"],
            title=run["title"],
            batch_id=run.get("batch_id") or "",
            role=run.get("role") or "",
            model=run.get("model") or "",
            workspace=run.get("workspace") or "",
        )
        db.subagent_run_update(rid, status="superseded", error="Retried")
        return new_run

    async def cancel_subagent_batch(self, batch_id: str) -> int:
        """Cancel all running subagents in a batch."""
        runs = db.subagent_runs_list(batch_id=batch_id, limit=64)
        cancelled = 0
        last_rid = ""
        for r in runs:
            if r.get("status") == "running":
                child_cid = r.get("child_conversation_id") or ""
                if child_cid:
                    await self.cancel_turn(child_cid)
                db.subagent_run_update(r["id"], status="cancelled", error="Batch cancelled by user")
                cancelled += 1
                last_rid = r["id"]
        if last_rid:
            self._maybe_notify_batch_finish(last_rid)
        return cancelled

    async def retry_failed_batch(self, batch_id: str) -> list[dict[str, Any]]:
        """Retry all failed/cancelled runs in a batch."""
        runs = db.subagent_runs_list(batch_id=batch_id, limit=64)
        failed = [r for r in runs if r.get("status") in ("error", "cancelled")]
        if not failed:
            raise RuntimeError("No failed or cancelled runs in this batch")
        retried: list[dict[str, Any]] = []
        for r in failed:
            retried.append(await self.retry_subagent(r["id"]))
        return retried

    # ------------------------------------------------------------- workflows

    def _emit_workflow_event(self, parent_cid: str, data: dict[str, Any]) -> None:
        """Push a workflow state change to the parent conversation's SSE stream."""
        if not parent_cid:
            return
        parent_live = self._live_turns.get(parent_cid)
        if parent_live and not parent_live.done:
            try:
                parent_live.emit("workflow_update", data)
            except Exception:
                pass

    @staticmethod
    def _parent_cid_of(wf: dict[str, Any]) -> str:
        return str(wf.get("parent_conversation_id") or "")

    async def start_workflow(self, parent_cid: str, steps: list[dict[str, Any]], *, title: str = "") -> dict[str, Any]:
        """Validate a workflow spec, persist it, and start the engine detached.

        Works for 1..n agents: steps with use_subagent run as subagents when
        the feature is enabled (else they fall back to direct turns), and
        every step may target its own conversation.
        """
        from . import workflows as wf_mod

        conv = db.get_conversation(parent_cid)
        if not conv:
            raise RuntimeError("Parent conversation not found")
        normalized = wf_mod.normalize_spec(steps)
        wf = db.workflow_create(parent_cid, title=title, steps=normalized)
        eng = wf_mod.build_engine(self, wf["id"])
        task = asyncio.create_task(eng.run())
        eng.attach_watcher(task)
        return {"workflow": wf, "steps": db.workflow_steps_list(wf["id"])}

    async def steer_workflow_step(self, wid: str, step_no: int, text: str) -> dict[str, Any]:
        from . import workflows as wf_mod

        eng = wf_mod.build_engine(self, wid)
        step = await eng.steer_step(step_no, text)
        self._emit_workflow_event(self._parent_cid_of(db.workflow_get(wid) or {}), {"workflow": db.workflow_get(wid)})
        return step

    async def retry_workflow_step(self, wid: str, step_no: int) -> dict[str, Any]:
        from . import workflows as wf_mod

        eng = wf_mod.build_engine(self, wid)
        step = await eng.retry_step(step_no)
        self._emit_workflow_event(self._parent_cid_of(db.workflow_get(wid) or {}), {"workflow": db.workflow_get(wid)})
        return step

    async def cancel_workflow(self, wid: str) -> dict[str, Any]:
        from . import workflows as wf_mod

        eng = wf_mod.build_engine(self, wid)
        await eng.cancel()
        wf = db.workflow_get(wid)
        self._emit_workflow_event(self._parent_cid_of(wf or {}), {"workflow": wf})
        return {"workflow": wf, "stats": db.workflow_stats(wid)}

    # ------------------------------------------------- templates & schedules

    async def launch_workflow_template(self, template_id: str, parent_cid: str) -> dict[str, Any]:
        """Launch a fresh workflow from a saved template in a conversation."""
        tpl = db.wf_template_get(template_id)
        if not tpl:
            raise RuntimeError("Workflow template not found")
        conv = db.get_conversation(parent_cid)
        if not conv:
            raise RuntimeError("Parent conversation not found")
        steps = tpl.get("steps") or []
        if not steps:
            raise RuntimeError("Template has no steps")
        return await self.start_workflow(parent_cid, steps, title=tpl.get("name") or "Workflow")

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
        try:
            msgs = db.get_messages(conversation_id)
        except Exception:
            msgs = []
        has_completed_reply = any(
            m.get("role") == "assistant" and m.get("status") == "done" and (m.get("content") or m.get("tools"))
            for m in msgs
        )

        if is_strata:
            try:
                live = await strata.get_live_context(cfg)
                out["context_native"] = live.get("context_native")
                ctx_cap_live = int(out["context_native"] or 262144)
                live_used = int(live.get("context_used") or 0)
                # Only attribute Strata's global slot to this conversation if it is running
                # or actually has completed turns (prevents bleeding into empty/fresh chats).
                if 0 < live_used <= ctx_cap_live and (out["running"] or has_completed_reply or conversation_id in self._sessions):
                    out["prompt_tokens"] = live_used
                    out["cache_n"] = int(live.get("cache_n") or 0)
                    out["completion_tokens"] = int(live.get("completion_tokens") or 0)
                    out["source"] = "engine"
            except Exception:
                pass

        if not out["context_native"]:
            out["context_native"] = 262144
        ctx_cap = int(out["context_native"] or 262144)

        if not out["prompt_tokens"]:
            sz, last_u = _read_last_usage()
            if isinstance(last_u, dict) and last_u.get("prompt_tokens"):
                u_cid = last_u.get("conversation_id")
                u_pt = int(last_u["prompt_tokens"])
                # Guard against cross-conversation bleed and cumulative multi-step sums (> ctx_cap)
                if (not u_cid or u_cid == conversation_id) and 0 < u_pt <= ctx_cap:
                    out["prompt_tokens"] = u_pt
                    out["completion_tokens"] = int(last_u.get("completion_tokens") or 0)
                    out["cache_n"] = int(last_u.get("cache_n") or 0)
                    out["source"] = "usage_log"

        if not out["prompt_tokens"]:
            # SDK cumulative usage: last resort (session-wide sums, never allow > ctx_cap).
            sess = self._sessions.get(conversation_id)
            try:
                if sess is not None and sess.agent.is_started:
                    conv = sess.agent.conversation
                    usage = getattr(conv, "total_usage", None)
                    if usage is not None:
                        sdk_pt = int(getattr(usage, "prompt_token_count", 0) or 0)
                        if 0 < sdk_pt <= ctx_cap:
                            out["prompt_tokens"] = sdk_pt
                            out["completion_tokens"] = int(getattr(usage, "candidates_token_count", 0) or 0)
                            out["cache_n"] = int(getattr(usage, "cached_content_token_count", 0) or 0)
                            out["source"] = "sdk"
            except Exception:
                pass
        if not out["prompt_tokens"] and msgs:
            # Fall back to the persisted last assistant message usage (rejecting cumulative sums > ctx_cap)
            try:
                for m in reversed(msgs):
                    u = m.get("usage") or {}
                    m_cap = int(u.get("context_native") or ctx_cap)
                    m_pt = int(u.get("prompt_tokens") or 0)
                    if 0 < m_pt <= m_cap:
                        out["prompt_tokens"] = m_pt
                        out["completion_tokens"] = int(u.get("completion_tokens") or 0)
                        out["cache_n"] = int(u.get("cache_n") or 0)
                        out["context_native"] = m_cap
                        out["source"] = "message"
                        break
            except Exception:
                pass
        if not out["prompt_tokens"] and has_completed_reply:
            # All stored readings were cumulative (> ctx_cap); estimate current window occupancy from history
            total_chars = sum(len(str(m.get("content") or "")) + len(str(m.get("thoughts") or "")) for m in msgs)
            out["prompt_tokens"] = min(ctx_cap, max(400, total_chars // 4))
            out["source"] = "estimate"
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

        q: asyncio.Queue[tuple[int, str, dict[str, Any]] | None] = asyncio.Queue()
        turn.subscribers.add(q)
        last_seq = -1
        try:
            # Replay snapshot of events emitted so far; monotonic seq prevents
            # duplicate delivery when emit() fires concurrently with replay yields.
            replay = list(enumerate(turn.events))
            for seq, (ev_name, payload) in replay:
                last_seq = seq
                yield _sse(ev_name, payload)
            if turn.done:
                return
            while True:
                try:
                    item = await asyncio.wait_for(q.get(), timeout=5.0)
                except asyncio.TimeoutError:
                    yield ": keep-alive\n\n"
                    continue
                if item is None:
                    break
                seq, ev_name, payload = item
                if seq <= last_seq:
                    continue
                last_seq = seq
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

        from . import config as _cfg_mod
        cfg = load_config_cached() if load_config is _cfg_mod.load_config else load_config()
        backend = conv.get("backend", "strata")
        # Durable resume notes: if state was persisted before a restart/crash,
        # re-inject it ONCE into the model prompt (keeping the user's clean text
        # for the conversation title) and consume the note so it never duplicates.
        raw_prompt = prompt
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
                f"{rnote['note']}\n[END RESUME NOTE]\n\n{raw_prompt}"
            )
            try:
                db.agent_note_delete(cid)
            except Exception:
                pass
        user_msg = db.add_message(cid, role="user", content=prompt, status="done")
        is_new_conv = conv["title"] == "New conversation"
        if is_new_conv:
            short_title = " ".join(raw_prompt.strip().split())[:64]
            if short_title:
                db.update_conversation(cid, title=short_title)
                conv["title"] = short_title
                turn.emit("title", {"title": short_title})

        assistant_msg = db.add_message(cid, role="assistant", content="", thoughts="", tools=[], usage={}, status="streaming")
        # v5.2.2: track the streaming message id on the turn so mid-turn
        # snapshots and the live overlay can target it.
        turn.assistant_msg_id = assistant_msg["id"]
        # v5.2.0: rehydrate the persisted task card. A plan with still-open rows
        # survives restarts, cancels, and steers — the user sees the same checklist
        # they had before. A fully-completed plan is NOT rehydrated: a fresh task in
        # the same conversation gets a fresh card.
        try:
            persisted = db.plan_steps_get(cid)
        except Exception:
            persisted = []
        if persisted and db.plan_steps_has_open(cid):
            turn.steps = persisted
            turn.emit("steps", {"steps": persisted})
        turn.emit("start", {"user_message_id": user_msg["id"], "assistant_message_id": assistant_msg["id"], "prompt": prompt})

        if is_new_conv and raw_prompt.strip():
            # Generate a distinct LLM sidebar header title AND short summary right at
            # conversation initialization (before the main agent turn occupies single-slot Strata).
            try:
                up_init = providers.get_provider_upstream(cfg)
                use_gem_init = (backend == "gemini") or (up_init.get("type") == "gemini")
                init_key = get_gemini_api_key() if use_gem_init else str(up_init.get("api_key") or "")
                init_title, init_summary = await asyncio.wait_for(
                    _generate_initial_sidebar_meta(
                        raw_prompt,
                        base_url=str(up_init.get("base_url") or ""),
                        model=str(up_init.get("model") or ""),
                        api_key=init_key,
                        use_gemini=use_gem_init,
                    ),
                    timeout=15.0,
                )
                upd_fields: dict[str, Any] = {}
                if init_title:
                    upd_fields["title"] = init_title
                if init_summary and init_summary.lower() != (init_title or conv["title"]).lower():
                    upd_fields["summary"] = init_summary
                if upd_fields:
                    db.update_conversation(cid, **upd_fields)
                    if "title" in upd_fields:
                        conv["title"] = upd_fields["title"]
                        turn.emit("title", {"title": upd_fields["title"]})
                    if "summary" in upd_fields:
                        conv["summary"] = upd_fields["summary"]
                        turn.emit("summary", {"summary": upd_fields["summary"]})
            except Exception:
                pass

        self.active_turns += 1
        try:
            await self._run_turn_body(turn, cid, conv, cfg, backend, prompt, user_msg, assistant_msg)
        except asyncio.CancelledError:
            if not turn.done:
                db.update_message(assistant_msg["id"], content="", status="cancelled")
                turn.emit("cancelled", {"message_id": assistant_msg["id"]})
        finally:
            self.active_turns = max(0, self.active_turns - 1)
            self.touch_activity()
            turn.finish()
            # Prune stale finished LiveTurns (keeping the active conversation's latest)
            now_m = time.monotonic()
            for k, lt in list(self._live_turns.items()):
                if k != cid and lt.done and lt.finished_at and (now_m - lt.finished_at) > 120.0:
                    lt.events.clear()
                    self._live_turns.pop(k, None)

        # Drain next queued follow-up prompt if any. Register the new turn and
        # bump its generation BEFORE any await so reconnecting clients never
        # observe the finished turn as if it were still current.
        q = self._queues.get(cid)
        if q:
            nxt = q.popleft()
            if isinstance(nxt, tuple):
                next_prompt, next_compact = nxt
            else:
                next_prompt, next_compact = nxt, False
            self._turn_gen[cid] = self._turn_gen.get(cid, 0) + 1
            next_turn = LiveTurn(conversation_id=cid, prompt=next_prompt, force_compact=next_compact)
            remaining_q = [item[0] if isinstance(item, tuple) else item for item in q]
            next_turn.emit("queue_update", {"queue": remaining_q})
            self._live_turns[cid] = next_turn
            next_turn.task = asyncio.create_task(self._run_turn(next_turn))

    async def _run_turn_body(
        self,
        turn: LiveTurn,
        cid: str,
        conv: dict[str, Any],
        cfg: dict[str, Any],
        backend: str,
        prompt: str,
        user_msg: dict[str, Any],
        assistant_msg: dict[str, Any],
    ) -> None:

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

        # M2 fix: /compact is signalled EXPLICITLY — the frontend stamps its
        # rewritten prompt with a COMPACT_MARKER and the client passes
        # force_compact on the chat request — instead of matching the snapshot
        # sentence anywhere in user text. The anchored prefix check remains only
        # as a legacy/API-client fallback, so an echoed sentence mid-conversation
        # can no longer trigger a session reset + SDK save-dir deletion.
        is_manual_compact = (
            getattr(turn, "force_compact", False)
            or prompt.startswith("Summarize our entire conversation so far into a concise, durable State Snapshot")
        )
        if is_manual_compact and prompt.startswith(COMPACT_MARKER):
            # The marker is an internal signal only — keep the user-visible text clean.
            prompt = prompt[len(COMPACT_MARKER):].lstrip("\n")
        if is_manual_compact:
            turn.emit(
                "compaction",
                {
                    "active": True,
                    "mode": "manual",
                    "eta_secs": _estimate_compaction_eta(cid),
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
            prefill_eta, learned_tps = _estimate_prefill_eta(prefill_toks, is_cold_resume=is_cold, conversation_id=cid)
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
        # v5.2.1: anti-loop detection state for this turn's thinking stream.
        turn.loop_detector.reset()
        turn.loop_notice_pending = False
        usage_cursor = {"size": _read_last_usage()[0], "latest": {}}
        ctx_native = st.get("context_native") or 262144
        # Turn timing for the app-side usage row: t0 at turn start, first text
        # delta marks end of prefill (prompt_ms), last delta marks gen end.
        turn_t0 = time.monotonic()
        prefill_secs = 0.0
        prefill_ms = 0.0
        first_delta_seen = False
        last_delta_box = [time.monotonic()]
        # Mirror SDK-native invoke_subagent tool calls into subagent_runs so
        # model-launched workers appear on the orchestrator board with live status.
        native_run_by_tid: dict[str, str] = {}

        def _persist_live_snapshot() -> None:
            """v5.2.2: mid-turn message snapshot (parity with the Rust backend's
            post-tool-result update_message). A crash/reload mid-turn then shows
            the partial response + steps card instead of an empty streaming row."""
            try:
                mid = turn.assistant_msg_id
                if not mid:
                    return
                turn.snap_content = "".join(text_parts)
                turn.snap_thinking = "".join(thought_parts)
                turn.snap_tools = [dict(t) for t in tools]
                turn.snap_segments = [dict(s) for s in segments]
                db.update_message(
                    mid,
                    content=turn.snap_content,
                    thoughts=turn.snap_thinking,
                    tools=turn.snap_tools,
                    segments=turn.snap_segments,
                    status="streaming",
                )
            except Exception:
                pass

        def _emit_usage_if_updated() -> None:
            if backend == "gemini":
                return
            sz, last_u = _read_last_usage()
            if sz > usage_cursor["size"] and isinstance(last_u, dict):
                usage_cursor["size"] = sz
                row_cid = last_u.get("conversation_id")
                if row_cid and row_cid != cid:
                    return
                u = {
                    "prompt_tokens": last_u.get("prompt_tokens"),
                    "completion_tokens": last_u.get("completion_tokens"),
                    "cache_n": last_u.get("cache_n"),
                    "predicted_per_second": last_u.get("predicted_per_second"),
                    "secs": last_u.get("secs"),
                    "context_native": ctx_native,
                    "estimated": False,
                    "source": "usage_log",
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
                # v5.2.2: mid-turn snapshot after every tool result (parity with
                # the Rust backend) so a reload/crash mid-turn shows the live
                # message + steps card instead of an empty streaming row.
                _persist_live_snapshot()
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
                        "source": "estimate",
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
            while True:
                await asyncio.sleep(0.35 if (time.monotonic() - last_delta_box[0]) < 3.0 else 2.0)
                _emit_usage_if_updated()

        def _finalize_turn_steps(final_status: str) -> None:
            if not turn.steps:
                return
            settled = _finalize_steps(turn.steps, final_status)
            if settled != turn.steps:
                turn.steps = settled
                existing_step_seg = next((s for s in segments if s.get("type") == "steps"), None)
                if existing_step_seg is not None:
                    existing_step_seg["steps"] = settled
                turn.emit("steps", {"steps": settled})
            # v5.2.0: persist the settled card (turn ended; the stored snapshot is
            # the conversation's final plan state).
            try:
                db.plan_steps_set(cid, turn.steps)
            except Exception:
                pass

        async with sess.lock:
            sess.live_turn = turn
            watcher_task = asyncio.create_task(_usage_watcher()) if backend != "gemini" else None
            try:
                cur_prompt = prompt
                response: Any = None
                leaked_unresolved = False
                for _attempt in range(3):
                    attempt_text_parts: list[str] = []
                    saw_spurious_cancel = False
                    _loop_reported_this_attempt = False
                    # v5.2.1: hidden restart. When an earlier attempt in this turn
                    # detected the thinking stream looping, prepend the loop-recovery
                    # notice so the model breaks the cycle instead of resuming it.
                    if turn.loop_notice_pending and not turn.interrupted_for_queue:
                        cur_prompt = LOOP_RESTART_NOTICE + "\n\n" + cur_prompt
                        turn.loop_notice_pending = False
                    response = await sess.agent.chat(cur_prompt)
                    sess.active_response = response
                    async for chunk in response.chunks:
                        if turn.cancelled:
                            raise asyncio.CancelledError()
                        cls_name = type(chunk).__name__
                        if cls_name == "Text":
                            _finish_running_tools("done")
                            delta = getattr(chunk, "text", "") or ""
                            if _is_spurious_sdk_cancel_chunk(delta):
                                saw_spurious_cancel = True
                                continue
                            if delta:
                                if saw_spurious_cancel:
                                    saw_spurious_cancel = False
                                    if (
                                        text_parts
                                        and text_parts[-1]
                                        and not text_parts[-1][-1].isspace()
                                        and not delta[0].isspace()
                                    ):
                                        delta = "\n\n" + delta
                                if not first_delta_seen:
                                    first_delta_seen = True
                                    prefill_secs = time.monotonic() - turn_t0
                                    prefill_ms = prefill_secs * 1000.0
                                last_delta_box[0] = time.monotonic()
                                text_parts.append(delta)
                                attempt_text_parts.append(delta)
                                if segments and segments[-1]["type"] == "text":
                                    segments[-1]["text"] += delta
                                else:
                                    segments.append({"type": "text", "text": delta})
                                turn.emit("text", {"delta": delta})
                        elif cls_name == "Thought":
                            _finish_running_tools("done")
                            delta = getattr(chunk, "text", "") or ""
                            if delta:
                                last_delta_box[0] = time.monotonic()
                                thought_parts.append(delta)
                                turn.emit("thought", {"delta": delta})
                                # v5.2.1: anti-loop detection on the streaming
                                # thinking output. Feed the rolling 500-char window
                                # and scan; on a confident hit, emit the banner
                                # event ONCE per attempt and arm the hidden
                                # restart notice for the next attempt.
                                turn.loop_detector.feed(delta)
                                if not _loop_reported_this_attempt:
                                    loop_info = turn.loop_detector.scan()
                                    if loop_info:
                                        _loop_reported_this_attempt = True
                                        turn.loop_notice_pending = True
                                        turn.emit("loop_detected", {
                                            "active": True,
                                            "cycle": loop_info.get("cycle"),
                                            "repeats": loop_info.get("repeats"),
                                            "confidence": loop_info.get("confidence"),
                                            "sample": loop_info.get("sample", ""),
                                            "detail": "Thinking output is repeating itself — recovery notice queued for the next step.",
                                        })
                        elif isinstance(chunk, types.ToolCall) or cls_name == "ToolCall":
                            _emit_usage_if_updated()
                            tid = chunk.id or f"tool-{len(tools) + 1}"
                            name = str(getattr(chunk.name, "value", chunk.name))
                            args_dict = chunk.args or {}
                            if name.lower() == "update_steps":
                                max_active_steps = self.subagent_max_parallel() if self.native_subagents_enabled() else 1
                                norm_steps = _normalize_steps(args_dict.get("steps"), max_in_progress=max_active_steps)
                                # v5.1.7: the card is locked once declared — reconcile
                                # instead of replacing, so a re-planned / shortened /
                                # bulk-closed payload can't desync the visible table.
                                reconciled, plan_note = _reconcile_plan(turn.steps, norm_steps)
                                if reconciled:
                                    turn.steps = reconciled
                                    existing_step_seg = next((s for s in segments if s.get("type") == "steps"), None)
                                    if existing_step_seg is not None:
                                        existing_step_seg["steps"] = reconciled
                                    else:
                                        segments.insert(0, {"type": "steps", "steps": reconciled})
                                    turn.emit("steps", {"steps": reconciled})
                                    # v5.2.0: persist the reconciled card so it survives
                                    # restarts, resumes, and context compaction.
                                    try:
                                        db.plan_steps_set(cid, reconciled)
                                    except Exception:
                                        pass
                                    # v5.2.2: snapshot so the steps card survives a
                                    # mid-turn reload even before the next tool result.
                                    _persist_live_snapshot()
                                continue
                            entry = {"id": tid, "name": name, "args": args_dict, "status": "running", "result": None, "error": None}
                            tool_index[tid] = len(tools)
                            tools.append(entry)
                            segments.append({"type": "tool", "tool_id": tid})
                            turn.running_tools += 1
                            turn.emit("tool_call", entry)
                            if name.lower() == "invoke_subagent":
                                try:
                                    sub_role = str(args_dict.get("Role") or args_dict.get("TypeName") or "subagent")
                                    sub_prompt = str(args_dict.get("Prompt") or "")
                                    sub_run = db.subagent_run_create(
                                        cid,
                                        title=sub_role[:100],
                                        prompt=sub_prompt[:4000],
                                        role=str(args_dict.get("TypeName") or sub_role)[:60],
                                        model=str(args_dict.get("Model") or sess.model)[:120],
                                        workspace=sess.workspace,
                                        source="native",
                                    )
                                    native_run_by_tid[tid] = sub_run["id"]
                                    turn.emit("subagent_update", {"run": sub_run})
                                except Exception:
                                    pass
                        elif isinstance(chunk, types.ToolResult) or cls_name == "ToolResult":
                            tid = chunk.id or ""
                            name = str(getattr(chunk.name, "value", chunk.name))
                            if name.lower() == "update_steps":
                                continue
                            if name.lower() == "get_steps":
                                # v5.2.0: the SDK-executed `get_steps` tool already
                                # read the persisted plan from the DB; the emitted
                                # result IS the tool response. Nothing else to do.
                                continue
                            res_text = _stringify_result(chunk.result)
                            err_text = str(chunk.error) if chunk.error else None
                            if not (tid and tid in turn.completed_tool_ids):
                                if tid:
                                    turn.completed_tool_ids.add(tid)
                                    if tid in self._held_subagent_locks:
                                        self._held_subagent_locks.discard(tid)
                                        if self._single_slot_subagent_lock.locked():
                                            try:
                                                self._single_slot_subagent_lock.release()
                                            except RuntimeError:
                                                pass
                                turn.running_tools = max(0, turn.running_tools - 1)
                                turn.emit("tool_result", {"id": tid, "name": name, "status": "error" if err_text else "done", "result": res_text, "error": err_text})
                            nrid = native_run_by_tid.pop(tid, None)
                            if nrid:
                                try:
                                    updated_sub = db.subagent_run_update(
                                        nrid,
                                        status="error" if err_text else "done",
                                        result="" if err_text else res_text,
                                        error=err_text or "",
                                    )
                                    if updated_sub:
                                        turn.emit("subagent_update", {"run": updated_sub})
                                except Exception:
                                    pass
                            if turn.interrupt_for_queue and turn.running_tools == 0 and not turn.interrupted_for_queue:
                                asyncio.create_task(self._interrupt_for_steering(cid))

                    if turn.cancelled:
                        raise asyncio.CancelledError()
                    leaked_fn = _detect_leaked_tool_call("".join(attempt_text_parts))
                    if leaked_fn and not turn.interrupted_for_queue:
                        if _attempt < 2:
                            # Strip the leaked XML block from persisted text so recovered turns stay clean
                            if segments and segments[-1].get("type") == "text":
                                cleaned = _LEAKED_TOOL_CALL_RE.sub("", segments[-1]["text"]).rstrip()
                                segments[-1]["text"] = cleaned
                            joined_so_far = _LEAKED_TOOL_CALL_RE.sub("", "".join(text_parts)).rstrip()
                            text_parts[:] = [joined_so_far] if joined_so_far else []
                            turn.emit("status", {"stage": "recovering", "detail": f"Retrying unparsed tool call ({leaked_fn})…"})
                            cur_prompt = (
                                f"Your previous tool call (`{leaked_fn}`) was emitted as raw `<tool_call>` XML text "
                                "and was NOT executed. Call the native function tool directly instead "
                                "(use `view_file` to read files, `search_directory` to search, `list_directory` to list, "
                                "`find_file` to find files, `run_command` to run commands, `edit_file`/`create_file` to edit). "
                                "Do NOT write `<tool_call>` XML tags in text. Continue the task."
                            )
                            continue
                        leaked_unresolved = True
                    break

                _finish_running_tools("done")
                _finalize_turn_steps("error" if leaked_unresolved else "done")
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
                                # On multi-step tool turns, SDK `prompt_token_count` is the cumulative sum
                                # across every tool-call request (e.g. 5.8M tokens across 60 steps), NOT
                                # single-window context occupancy. Prefer Strata's live slot reading or a
                                # bounded estimate whenever `pn` exceeds `ctx_native` or tools ran.
                                ctx_cap_turn = int(ctx_native or 262144)
                                eff_pn = pn
                                eff_cn = cn
                                if eff_pn > ctx_cap_turn or (len(tools) > 1 and eff_pn > int(ctx_cap_turn * 0.8)):
                                    try:
                                        if active_provider == "strata":
                                            live_c = await strata.get_live_context(cfg)
                                            lv = int(live_c.get("context_used") or 0)
                                            if 0 < lv <= ctx_cap_turn:
                                                eff_pn = lv
                                                eff_cn = min(eff_pn, int(live_c.get("cache_n") or 0))
                                    except Exception:
                                        pass
                                if eff_pn > ctx_cap_turn:
                                    # Still cumulative — approximate per-step window size cleanly
                                    eff_pn = min(ctx_cap_turn, max(400, eff_pn // max(1, len(tools) + 1)))
                                    eff_cn = min(eff_pn, eff_cn)
                                turn_secs = max(0.05, time.monotonic() - turn_t0)
                                gen_secs = max(0.05, turn_secs - prefill_secs)
                                row = {
                                    "ts": time.strftime("%Y-%m-%dT%H:%M:%S"),
                                    "source": "app",
                                    "conversation_id": cid,
                                    "est_prompt": eff_pn,
                                    "prompt_tokens": eff_pn,
                                    "completion_tokens": outn + thn,
                                    "cache_n": eff_cn,
                                    "prompt_n": max(1, eff_pn - eff_cn),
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
                                        "prompt_tokens": eff_pn,
                                        "completion_tokens": outn + thn,
                                        "cache_n": eff_cn,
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
                fc_seg = _build_file_changes_segment(turn, sess.workspace)
                if fc_seg:
                    final_segments.append(fc_seg)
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
                    up_push = providers.get_provider_upstream(cfg)
                    use_gem_push = (backend == "gemini") or (up_push.get("type") == "gemini")
                    push_api_key = get_gemini_api_key() if use_gem_push else str(up_push.get("api_key") or "")
                    asyncio.create_task(
                        _summarize_and_send_turn_push(
                            conv.get("title") or "Antigravity Local",
                            turn.prompt or "",
                            done_text,
                            list(turn.file_changes),
                            url=f"/?cid={cid}",
                            tag=f"done-{cid}",
                            base_url=sess.base_url or str(up_push.get("base_url") or ""),
                            model=sess.model or str(up_push.get("model") or ""),
                            api_key=push_api_key,
                            use_gemini=use_gem_push,
                        )
                    )
                    # Sidebar preview: refresh the LLM-written conversation summary (throttled,
                    # best-effort). Emits an SSE `summary` event so open clients update live.
                    schedule_conversation_summary(
                        cid,
                        base_url=sess.base_url or str(up_push.get("base_url") or ""),
                        model=sess.model or str(up_push.get("model") or ""),
                        api_key=push_api_key,
                        use_gemini=use_gem_push,
                    )
            except asyncio.CancelledError:
                if turn.interrupted_for_queue:
                    _finish_running_tools("done")
                    _finalize_turn_steps("done")
                    final_segments = list(segments) + list(turn.approvals_log)
                    fc_seg = _build_file_changes_segment(turn, sess.workspace)
                    if fc_seg:
                        final_segments.append(fc_seg)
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
                    _finalize_turn_steps("cancelled")
                    final_segments = list(segments) + list(turn.approvals_log)
                    fc_seg = _build_file_changes_segment(turn, sess.workspace)
                    if fc_seg:
                        final_segments.append(fc_seg)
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
                _finalize_turn_steps("error")
                err_msg = str(e)
                final_segments = list(segments) + list(turn.approvals_log)
                db.update_message(
                    assistant_msg["id"],
                    content=("".join(text_parts) + f"\n\n[Error: {err_msg}]").strip(),
                    thoughts="".join(thought_parts),
                    tools=tools,
                    segments=final_segments,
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
                # Close out any orphaned native subagent rows & sticky locks if turn aborted
                for tid_k in list(native_run_by_tid.keys()):
                    if tid_k in self._held_subagent_locks:
                        self._held_subagent_locks.discard(tid_k)
                        if self._single_slot_subagent_lock.locked():
                            try:
                                self._single_slot_subagent_lock.release()
                            except RuntimeError:
                                pass
                for nrid in list(native_run_by_tid.values()):
                    try:
                        r = db.subagent_run_get(nrid)
                        if r and r.get("status") == "running":
                            db.subagent_run_update(nrid, status="done")
                    except Exception:
                        pass
                sess.active_response = None
                sess.live_turn = None


def _clean_push_text(raw: str, max_len: int = 140) -> str:
    """Strip think blocks, markdown syntax, and surrounding quotes for crisp push notifications."""
    s = re.sub(r"<think>[\s\S]*?</think>", " ", str(raw or ""), flags=re.I)
    s = re.sub(r"```[\s\S]*?```", " ", s)
    s = re.sub(r"`([^`]+)`", r"\1", s)
    s = re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", s)
    s = re.sub(r"(\*\*|__|~~)", "", s)
    s = re.sub(r"[#*_~>]+", " ", s)
    s = re.sub(r"\s+", " ", s).strip().strip("\"'")
    if len(s) > max_len:
        s = s[: max_len - 1].rstrip(" ,;:-") + "…"
    return s


def _fallback_push_summary(reply_text: str) -> str:
    """Pick the most informative plain-text summary line when LLM push summarization is unavailable."""
    cleaned = _clean_push_text(reply_text, max_len=140)
    return cleaned or "Turn completed"


async def _generate_push_summary(
    prompt: str,
    reply_text: str,
    file_changes: list[dict[str, Any]] | None,
    *,
    base_url: str,
    model: str,
    api_key: str = "",
    use_gemini: bool = False,
) -> str:
    """Ask the active LLM for a concise, high-value single-sentence resolution push notification."""
    fallback = _fallback_push_summary(reply_text)
    if not reply_text.strip() or (not base_url and not use_gemini):
        return fallback

    files_note = ""
    if file_changes:
        names = ", ".join(str(f.get("name") or f.get("rel_path") or "") for f in file_changes[:6])
        files_note = f"\nFiles edited ({len(file_changes)}): {names}"

    sys_msg = (
        "Write ONE concise push notification sentence (max 110 characters, plain text, "
        "no markdown, no quotes, no emojis) stating the concrete outcome or resolution for the user."
    )
    user_msg = (
        f"User request: {(prompt or '')[:260]}{files_note}\n\n"
        f"Assistant reply:\n{reply_text[-2200:]}"
    )

    try:
        async with httpx.AsyncClient(timeout=15.0) as client:
            if use_gemini and api_key:
                gmodel = model or "gemini-2.5-flash"
                url = f"https://generativelanguage.googleapis.com/v1beta/models/{gmodel}:generateContent?key={api_key}"
                resp = await client.post(
                    url,
                    json={
                        "contents": [{"parts": [{"text": f"{sys_msg}\n\n{user_msg}"}]}],
                        "generationConfig": {"maxOutputTokens": 512, "temperature": 0.3},
                    },
                )
                if resp.status_code == 200:
                    cands = (resp.json().get("candidates") or [])
                    parts = ((cands[0].get("content") or {}).get("parts") or []) if cands else []
                    txt = "".join(str(p.get("text") or "") for p in parts)
                    cleaned = _clean_push_text(txt, max_len=140)
                    if cleaned:
                        return cleaned
            elif base_url:
                url = base_url.rstrip("/") + "/chat/completions"
                headers = {"Content-Type": "application/json"}
                if api_key:
                    headers["Authorization"] = f"Bearer {api_key}"
                resp = await client.post(
                    url,
                    headers=headers,
                    json={
                        "model": model or "auto",
                        "messages": [
                            {"role": "system", "content": sys_msg},
                            {"role": "user", "content": user_msg},
                        ],
                        "max_tokens": 512,
                        "temperature": 0.3,
                        "stream": False,
                    },
                )
                if resp.status_code == 200:
                    choices = resp.json().get("choices") or []
                    msg = (choices[0].get("message") or {}) if choices else {}
                    cleaned = _clean_push_text(str(msg.get("content") or ""), max_len=140)
                    if cleaned:
                        return cleaned
    except Exception:
        pass
    return fallback


async def _summarize_and_send_turn_push(
    title: str,
    prompt: str,
    reply_text: str,
    file_changes: list[dict[str, Any]] | None,
    *,
    url: str,
    tag: str,
    base_url: str,
    model: str,
    api_key: str = "",
    use_gemini: bool = False,
) -> None:
    """Background task: generate a concise resolution summary via the model and dispatch Web Push."""
    try:
        if not push.list_subscriptions():
            return
        body = await _generate_push_summary(
            prompt,
            reply_text,
            file_changes,
            base_url=base_url,
            model=model,
            api_key=api_key,
            use_gemini=use_gemini,
        )
        push.fire_and_forget_push(title, body, url=url, tag=tag)
    except Exception:
        pass


# ------------------------------------------------------------------ Conversation sidebar summaries
_SUMMARY_MIN_NEW_MESSAGES = 2  # regenerate only after this many messages since the last summary
_SUMMARY_MAX_CHARS = 160  # hard cap so the sidebar preview stays ~2 lines


def _fallback_conversation_summary(conv: dict[str, Any], messages: list[dict[str, Any]]) -> str:
    """Heuristic preview line when LLM summarization is unavailable: last exchange, cleaned."""
    for m in reversed(messages):
        if m.get("role") == "assistant" and str(m.get("content") or "").strip():
            return _clean_push_text(m["content"], max_len=_SUMMARY_MAX_CHARS)
    for m in reversed(messages):
        if m.get("role") == "user" and str(m.get("content") or "").strip():
            return _clean_push_text(m["content"], max_len=_SUMMARY_MAX_CHARS)
    return str(conv.get("title") or "").strip()


def _conversation_summary_transcript(messages: list[dict[str, Any]], *, max_msgs: int = 8, per_msg: int = 700) -> str:
    """Build a compact user/assistant transcript for the summarizer (no tool noise)."""
    parts: list[str] = []
    turns = [m for m in messages if m.get("role") in ("user", "assistant")]
    for m in turns[-max_msgs:]:
        text = _clean_push_text(m.get("content") or "", max_len=per_msg)
        if not text:
            continue
        who = "User" if m.get("role") == "user" else "Assistant"
        parts.append(f"{who}: {text}")
    return "\n".join(parts)


def _parse_title_and_summary(raw: str) -> tuple[str, str]:
    """Parse a distinct (title, summary) pair from JSON or labeled lines returned by the LLM."""
    cleaned_raw = re.sub(r"<think>[\s\S]*?</think>", "", str(raw or ""), flags=re.I).strip()
    if not cleaned_raw:
        return "", ""
    # Strip optional ```json ... ``` fence
    fenced = re.sub(r"^```(?:json)?\s*|\s*```$", "", cleaned_raw, flags=re.I).strip()
    title = ""
    summary = ""
    m_obj = re.search(r"\{[\s\S]*\}", fenced)
    if m_obj:
        try:
            obj = json.loads(m_obj.group(0))
            if isinstance(obj, dict):
                title = _clean_push_text(str(obj.get("title") or ""), max_len=48).rstrip(".")
                summary = _clean_push_text(str(obj.get("summary") or ""), max_len=110)
        except Exception:
            pass
    if not title and not summary:
        for ln in fenced.splitlines():
            low = ln.strip().lower()
            if low.startswith("title:"):
                title = _clean_push_text(ln.split(":", 1)[1], max_len=48).rstrip(".")
            elif low.startswith("summary:"):
                summary = _clean_push_text(ln.split(":", 1)[1], max_len=110)
    if not title and not summary:
        title = _clean_push_text(fenced.splitlines()[0], max_len=48).rstrip(".")
    # Guarantee summary is genuinely distinct from the header title
    if title and summary and summary.rstrip(".").lower() == title.rstrip(".").lower():
        summary = ""
    return title, summary


async def _generate_initial_sidebar_meta(
    first_prompt: str,
    *,
    base_url: str,
    model: str,
    api_key: str = "",
    use_gemini: bool = False,
) -> tuple[str, str]:
    """Generate a distinct short header title AND very short subtitle summary when a chat initializes."""
    text = str(first_prompt or "").strip()
    if not text or (not base_url and not use_gemini):
        return "", ""
    sys_msg = (
        "You are naming a new chat in a sidebar that shows TWO distinct lines: a short header title "
        "and a very short subtitle summary underneath it. Return ONLY valid JSON with two keys: "
        '{"title": "...", "summary": "..."}. '
        "Rules: `title` must be a punchy 2-5 word header (max 42 chars, no trailing period). "
        "`summary` must be a very short 1-sentence subtitle (6-14 words, max 95 chars) describing "
        "what the user is asking for, and MUST NOT repeat the title verbatim. Plain text only, no markdown or emojis."
    )
    user_msg = f"Opening message:\n{text[:700]}"
    try:
        async with httpx.AsyncClient(timeout=14.0) as client:
            if use_gemini and api_key:
                gmodel = model or "gemini-2.5-flash"
                url = f"https://generativelanguage.googleapis.com/v1beta/models/{gmodel}:generateContent?key={api_key}"
                resp = await client.post(
                    url,
                    json={
                        "contents": [{"parts": [{"text": f"{sys_msg}\n\n{user_msg}"}]}],
                        "generationConfig": {"maxOutputTokens": 512, "temperature": 0.3},
                    },
                )
                if resp.status_code == 200:
                    cands = resp.json().get("candidates") or []
                    parts = ((cands[0].get("content") or {}).get("parts") or []) if cands else []
                    txt = "".join(str(p.get("text") or "") for p in parts)
                    return _parse_title_and_summary(txt)
            elif base_url:
                url = base_url.rstrip("/") + "/chat/completions"
                headers = {"Content-Type": "application/json"}
                if api_key:
                    headers["Authorization"] = f"Bearer {api_key}"
                resp = await client.post(
                    url,
                    headers=headers,
                    json={
                        "model": model or "auto",
                        "messages": [
                            {"role": "system", "content": sys_msg},
                            {"role": "user", "content": user_msg},
                        ],
                        "max_tokens": 512,
                        "temperature": 0.3,
                        "stream": False,
                    },
                )
                if resp.status_code == 200:
                    choices = resp.json().get("choices") or []
                    msg = (choices[0].get("message") or {}) if choices else {}
                    return _parse_title_and_summary(str(msg.get("content") or ""))
    except Exception:
        pass
    return "", ""


async def _generate_conversation_summary(
    transcript: str,
    *,
    previous_summary: str = "",
    base_url: str,
    model: str,
    api_key: str = "",
    use_gemini: bool = False,
) -> str:
    """Ask the active LLM for ONE short sidebar-preview sentence describing the discussion."""
    if not transcript.strip():
        return ""
    sys_msg = (
        "Summarize the conversation so far as ONE plain-text sentence for a sidebar preview "
        f"(max {_SUMMARY_MAX_CHARS} characters). No markdown, no quotes, no emojis, no leading "
        "'Summary:'. State what the discussion is about or the current outcome. "
        "If an earlier summary is provided, fold in any new developments."
    )
    prev_note = f"\n\nEarlier summary: {previous_summary.strip()}" if str(previous_summary or "").strip() else ""
    user_msg = f"Conversation transcript:{prev_note}\n\n{transcript}"

    try:
        async with httpx.AsyncClient(timeout=20.0) as client:
            if use_gemini and api_key:
                gmodel = model or "gemini-2.5-flash"
                url = f"https://generativelanguage.googleapis.com/v1beta/models/{gmodel}:generateContent?key={api_key}"
                resp = await client.post(
                    url,
                    json={
                        "contents": [{"parts": [{"text": f"{sys_msg}\n\n{user_msg}"}]}],
                        "generationConfig": {"maxOutputTokens": 512, "temperature": 0.3},
                    },
                )
                if resp.status_code == 200:
                    cands = (resp.json().get("candidates") or [])
                    parts = ((cands[0].get("content") or {}).get("parts") or []) if cands else []
                    txt = "".join(str(p.get("text") or "") for p in parts)
                    cleaned = _clean_push_text(txt, max_len=_SUMMARY_MAX_CHARS)
                    if cleaned:
                        return cleaned
            elif base_url:
                url = base_url.rstrip("/") + "/chat/completions"
                headers = {"Content-Type": "application/json"}
                if api_key:
                    headers["Authorization"] = f"Bearer {api_key}"
                resp = await client.post(
                    url,
                    headers=headers,
                    json={
                        "model": model or "auto",
                        "messages": [
                            {"role": "system", "content": sys_msg},
                            {"role": "user", "content": user_msg},
                        ],
                        "max_tokens": 512,
                        "temperature": 0.3,
                        "stream": False,
                    },
                )
                if resp.status_code == 200:
                    choices = resp.json().get("choices") or []
                    msg = (choices[0].get("message") or {}) if choices else {}
                    cleaned = _clean_push_text(str(msg.get("content") or ""), max_len=_SUMMARY_MAX_CHARS)
                    if cleaned:
                        return cleaned
    except Exception:
        pass
    return ""


async def refresh_conversation_summary(
    cid: str,
    *,
    base_url: str = "",
    model: str = "",
    api_key: str = "",
    use_gemini: bool = False,
    force: bool = False,
) -> dict[str, Any] | None:
    """Regenerate the sidebar preview summary for a conversation (best-effort, never raises).

    Throttling: without force, skips when fewer than _SUMMARY_MIN_NEW_MESSAGES
    messages were written since the last summary. Falls back to the cleaned last
    exchange when the LLM call fails or is unavailable, so the pane is never
    stuck on the first-message snippet. Persists via db.update_conversation
    (summary-only writes do not bump updated_at, so sidebar order is stable)
    and emits an SSE `summary` event when a turn stream is live.
    """
    try:
        conv = db.get_conversation(cid)
        if not conv:
            return None
        total = int(db.count_messages(cid))
        last_at = float(conv.get("summary_updated_at") or 0)
        if not force and conv.get("summary") and total == 0:
            return conv
        if not force and conv.get("summary"):
            since = await asyncio.to_thread(db.count_messages_since, cid, last_at)
            if since < _SUMMARY_MIN_NEW_MESSAGES:
                return conv
        messages = await asyncio.to_thread(db.get_messages_for_summary, cid)
        if not messages:
            return conv
        transcript = _conversation_summary_transcript(messages)
        summary = ""
        if transcript and (base_url or use_gemini):
            summary = await _generate_conversation_summary(
                transcript,
                previous_summary=str(conv.get("summary") or ""),
                base_url=base_url,
                model=model,
                api_key=api_key,
                use_gemini=use_gemini,
            )
        if not summary:
            summary = _fallback_conversation_summary(conv, messages)
        if not summary or summary == str(conv.get("summary") or ""):
            return conv
        updated = db.update_conversation(cid, summary=summary)
        # Live-update any open stream for this conversation so the sidebar refreshes without a reload.
        try:
            live_turn = manager._live_turns.get(cid)
            if live_turn is not None and not live_turn.done:
                live_turn.emit("summary", {"summary": summary})
        except Exception:
            pass
        return updated or conv
    except Exception:
        return None


def schedule_conversation_summary(
    cid: str,
    *,
    base_url: str = "",
    model: str = "",
    api_key: str = "",
    use_gemini: bool = False,
) -> None:
    """Fire-and-forget sidebar summary refresh after a turn settles (never blocks the turn)."""
    try:
        asyncio.get_running_loop().create_task(
            refresh_conversation_summary(
                cid,
                base_url=base_url,
                model=model,
                api_key=api_key,
                use_gemini=use_gemini,
            )
        )
    except Exception:
        pass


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
