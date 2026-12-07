"""Deterministic multi-step workflows on top of the chat/orchestrator substrate.

A workflow is a small ordered plan (DAG by level) of steps. Each step names a
conversation ("self" = the parent conversation, or an explicit cid) and either
delegates to a subagent (when the subagents feature is enabled and the step
asks for it) or runs directly in its own conversation. Steps within one level
run in parallel; levels run in order; a level only proceeds when every step in
it finished with status "done" (unless ``on_error`` says otherwise).

Design goals:
- Works for 1-agent and n-agent configurations with one code path.
- Deterministic: step order, prompts, and data flow ({{prev}} interpolation)
  are fixed at launch time; no model decides the control flow.
- Durable: state lives in SQLite (workflows / workflow_steps), so a restart
  can resume running workflows via ``resume_workflows`` at lifespan start.
"""

from __future__ import annotations

import asyncio
import json
import re
import time
import uuid
from typing import Any, Awaitable, Callable

from . import db

# Caprails: keep deterministic plans small enough to review in the board UI.
MAX_STEPS = 16
MAX_PROMPT_LEN = 16_000
MAX_TITLE_LEN = 120
_PREV_RE = re.compile(r"\{\{\s*prev\s*\}\}")
_PREV_RESULT_RE = re.compile(r"\{\{\s*prev_result\s*\}\}")

StepResultHook = Callable[[str, dict[str, Any]], Awaitable[None]]


# ---------------------------------------------------------------------- spec


class WorkflowSpecError(ValueError):
    """Invalid workflow spec (raised before anything is persisted)."""


def _norm_on_error(raw: Any) -> str:
    val = str(raw or "stop").strip().lower()
    return val if val in ("stop", "continue", "retry_step") else "stop"


def _norm_exec(raw: Any) -> str:
    val = str(raw or "auto").strip().lower()
    return val if val in ("auto", "subagent", "direct") else "auto"


def normalize_spec(steps: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Validate + clean a workflow step list. Raises WorkflowSpecError."""
    if not isinstance(steps, list) or not steps:
        raise WorkflowSpecError("A workflow needs at least one step")
    if len(steps) > MAX_STEPS:
        raise WorkflowSpecError(f"A workflow may have at most {MAX_STEPS} steps")
    out: list[dict[str, Any]] = []
    for i, raw in enumerate(steps):
        if not isinstance(raw, dict):
            raise WorkflowSpecError(f"Step {i + 1}: must be an object")
        prompt = str(raw.get("prompt") or "").strip()
        if not prompt:
            raise WorkflowSpecError(f"Step {i + 1}: prompt is required")
        if len(prompt) > MAX_PROMPT_LEN:
            raise WorkflowSpecError(f"Step {i + 1}: prompt exceeds {MAX_PROMPT_LEN} chars")
        depends_on = raw.get("depends_on") or []
        if not isinstance(depends_on, list) or any(
            not isinstance(d, int) or d < 1 for d in depends_on
        ):
            raise WorkflowSpecError(f"Step {i + 1}: depends_on must be a list of 1-based step numbers")
        out.append(
            {
                "title": str(raw.get("title") or "").strip()[:MAX_TITLE_LEN] or f"Step {i + 1}",
                "prompt": prompt,
                "level": max(0, int(raw.get("level") or 0)),
                "depends_on": sorted(set(depends_on)),
                "conversation": str(raw.get("conversation") or "self").strip() or "self",
                "role": str(raw.get("role") or "").strip()[:60],
                "model": str(raw.get("model") or "").strip()[:120],
                "workspace": str(raw.get("workspace") or "").strip()[:300],
                "read_only": bool(raw.get("read_only", False)),
                "use_subagent": bool(raw.get("use_subagent", False)),
                "exec": _norm_exec(raw.get("exec")),
                "on_error": _norm_on_error(raw.get("on_error")),
                "max_retries": max(0, min(3, int(raw.get("max_retries") or 0))),
            }
        )
    # Validate dependency references (1-based step numbers).
    n = len(out)
    for i, s in enumerate(out):
        for d in s["depends_on"]:
            if d > n:
                raise WorkflowSpecError(f"Step {i + 1}: depends_on references step {d} (only {n} steps)")
            if d == i + 1:
                raise WorkflowSpecError(f"Step {i + 1}: cannot depend on itself")
    # Cycle detection (DFS over the explicit dependency edges).
    state = [0] * n  # 0 unvisited, 1 visiting, 2 done
    def visit(idx: int, stack: list[int]) -> None:
        if state[idx] == 2:
            return
        if state[idx] == 1:
            cycle = " -> ".join(str(x + 1) for x in stack[idx:] + [idx])
            raise WorkflowSpecError(f"Workflow has a dependency cycle: {cycle}")
        state[idx] = 1
        stack.append(idx)
        for d in out[idx]["depends_on"]:
            visit(d - 1, stack)
        stack.pop()
        state[idx] = 2
    for i in range(n):
        visit(i, [])
    return out


def _parse_deps(s: dict[str, Any]) -> list[int]:
    """depends_on from a DB row (depends_on_json column) or a spec dict."""
    raw = s.get("depends_on_json")
    if raw is None:
        raw = s.get("depends_on") or []
    if isinstance(raw, str):
        try:
            raw = json.loads(raw)
        except ValueError:
            raw = []
    if not isinstance(raw, list):
        return []
    out = []
    for d in raw:
        try:
            out.append(int(d))
        except (TypeError, ValueError):
            continue
    return out


def _levels(steps: list[dict[str, Any]]) -> list[list[int]]:
    """Group step indices into levels.

    A step's level is ``max(its own level, 1 + max(levels of depends_on))`` so
    explicit ``level`` hints only ever push a step later (fan-out alignment);
    dependencies always win over hints. Accepts both normalized spec dicts and
    DB rows.
    """
    n = len(steps)
    eff = [0] * n
    for i in range(n):
        deps = _parse_deps(steps[i])
        lvl = int(steps[i].get("level") or 0)
        eff[i] = max(lvl, 1 + max((eff[d - 1] for d in deps if isinstance(d, int) and 1 <= d <= n), default=-1))
    out: list[list[int]] = []
    for lvl in range(max(eff, default=-1) + 1):
        idxs = [i for i in range(n) if eff[i] == lvl]
        if idxs:
            out.append(idxs)
    return out


def interpolate(prompt: str, results: dict[str, str]) -> str:
    """Replace {{prev}} / {{prev_result}} with the result of the most recent
    done step (falling back to the single done step when there are several)."""
    if "{{prev" not in prompt:
        return prompt
    key = max(results, key=lambda k: results[k][1]) if results else ""
    text = results[key][0] if key else ""
    text = text or "(no result)"
    out = _PREV_RE.sub(text, prompt)
    return _PREV_RESULT_RE.sub(text, out)


# ------------------------------------------------------------------ execution


class WorkflowEngine:
    """Drives one workflow: level-ordered, dependency-aware, 1..n agents."""

    def __init__(
        self,
        manager: Any,
        workflow_id: str,
        *,
        notify_parent: bool = True,
    ) -> None:
        self.manager = manager
        self.wf_id = workflow_id
        self.notify_parent = notify_parent
        self._tasks: dict[int, asyncio.Task] = {}
        self._cancel = asyncio.Event()
        self._watchers: list[asyncio.Task] = []

    # -- plumbing ---------------------------------------------------------

    def _wf(self) -> dict[str, Any] | None:
        return db.workflow_get(self.wf_id)

    def _steps(self) -> list[dict[str, Any]]:
        return db.workflow_steps_list(self.wf_id)

    def _set_status(self, status: str, **extra: Any) -> None:
        db.workflow_update(self.wf_id, status=status, **extra)
        wf = self._wf()
        if wf:
            self.manager._emit_workflow_event(self.manager._parent_cid_of(wf), {"workflow": wf})

    async def _log(self, step_no: int, text: str) -> None:
        try:
            db.workflow_step_update(self.wf_id, step_no, log_append=text[:400])
        except Exception:
            pass

    async def _run_step(self, idx: int) -> bool:
        """Execute one step; returns True when it ended 'done'."""
        steps = self._steps()
        s = steps[idx]
        step_no = s["step_no"]
        wf = self._wf() or {}
        parent_cid = wf.get("parent_conversation_id") or ""
        prev_results = {
            st["id"]: (st.get("result") or "", st.get("finished_at") or 0)
            for st in self._steps()
            if st["status"] == "done" and st["id"] != s["id"]
        }
        prompt = interpolate(s["prompt"], prev_results)

        attempts = 1 + int(s.get("max_retries") or 0)
        last_err = ""
        for attempt in range(1, attempts + 1):
            if self._cancel.is_set():
                db.workflow_step_update(self.wf_id, step_no, status="cancelled", error="Workflow cancelled")
                self._set_status("cancelled")
                return False
            db.workflow_step_update(self.wf_id, step_no, status="running", attempt=attempt)
            await self._log(step_no, f"attempt {attempt}/{attempts} started")
            try:
                outcome = await self._exec_step(idx, s, prompt, parent_cid)
            except Exception as e:  # noqa: BLE001 — surface as step failure
                last_err = str(e)
                await self._log(step_no, f"attempt {attempt} raised: {last_err[:200]}")
                continue
            if outcome.get("status") == "done":
                db.workflow_step_update(
                    self.wf_id,
                    step_no,
                    status="done",
                    result=str(outcome.get("result") or "")[:20000],
                    run_id=str(outcome.get("run_id") or ""),
                    tokens=int(outcome.get("tokens") or 0),
                )
                await self._log(step_no, "done")
                return True
            last_err = str(outcome.get("error") or "step failed")
            await self._log(step_no, f"attempt {attempt} failed: {last_err[:200]}")
        db.workflow_step_update(
            self.wf_id, step_no, status="error", error=last_err[:4000], attempt=attempts
        )
        return False

    @staticmethod
    def _deps_of(s: dict[str, Any]) -> list[int]:
        """depends_on from a DB row (JSON column) or a normalized spec dict."""
        return _parse_deps(s)

    async def _exec_step(
        self, idx: int, s: dict[str, Any], prompt: str, parent_cid: str
    ) -> dict[str, Any]:
        """One attempt. Delegates to a subagent when asked (and enabled),
        otherwise runs directly in the step's conversation."""
        exec_mode = str(s.get("exec_mode") or s.get("exec") or "auto")
        use_sub = bool(s.get("use_subagent")) and exec_mode != "direct"
        if use_sub and not self.manager.subagents_enabled():
            await self._log(s["step_no"], "subagents disabled — running directly instead")
            use_sub = False
        if use_sub:
            run = await self.manager.launch_subagent(
                parent_cid,
                prompt,
                title=s.get("title") or "",
                batch_id=self.wf_id,
                role=str(s.get("role") or ""),
                model=str(s.get("model") or ""),
                workspace=str(s.get("workspace") or ""),
                read_only=bool(s.get("read_only")),
            )
            return await self._await_run(str(run["id"]))
        return await self._run_direct(idx, s, prompt, parent_cid)

    async def _await_run(self, rid: str) -> dict[str, Any]:
        """Poll a subagent run until it settles (steer-able mid-flight)."""
        while not self._cancel.is_set():
            run = db.subagent_run_get(rid)
            if not run:
                return {"status": "error", "error": "Subagent run vanished"}
            status = run["status"]
            if status == "done":
                return {"status": "done", "result": run.get("result") or "", "run_id": rid, "tokens": int(run.get("tokens") or 0)}
            if status in ("error", "cancelled"):
                return {"status": "error", "error": run.get("error") or status, "run_id": rid}
            await asyncio.sleep(0.5)
        return {"status": "error", "error": "Workflow cancelled while subagent ran"}

    async def _run_direct(
        self, idx: int, s: dict[str, Any], prompt: str, parent_cid: str
    ) -> dict[str, Any]:
        """Run one turn directly in the step's conversation and await it."""
        conv_spec = s.get("conversation") or "self"
        if conv_spec == "self":
            cid = parent_cid
        else:
            conv = db.get_conversation(conv_spec)
            if not conv:
                return {"status": "error", "error": f"Conversation '{conv_spec}' not found"}
            cid = conv["id"]
        if self.manager.is_running(cid):
            return {"status": "error", "error": f"Conversation {cid} is already running a turn"}
        db.workflow_step_update(self.wf_id, s["step_no"], child_conversation_id=cid)
        turn, queued = self.manager.start_or_queue(cid, prompt)
        if queued:
            return {"status": "error", "error": "Conversation turn was queued instead of started (race)"}
        try:
            if turn.task is not None:
                await turn.task
        except Exception:
            # Turn failures are reported via messages; treat as step failure.
            pass
        self._tasks.pop(idx, None)
        msgs = db.get_messages(cid)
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
            return {"status": "error", "error": last_err or "Direct turn failed"}
        return {"status": "done", "result": last_text or "(empty result)", "tokens": 0}

    # -- driver -----------------------------------------------------------

    async def run(self) -> None:
        wf = self._wf()
        if not wf:
            return
        if wf["status"] in ("done", "error", "cancelled"):
            return
        parent_cid = wf.get("parent_conversation_id") or ""
        self.manager._workflows_running.add(self.wf_id)
        try:
            await self._run_levels()
        finally:
            self.manager._workflows_running.discard(self.wf_id)
            for t in self._watchers:
                t.cancel()

    async def _run_levels(self) -> None:
        steps = self._steps()
        parent_cid = (self._wf() or {}).get("parent_conversation_id") or ""
        levels = _levels(steps)
        for lvl in levels:
            steps = self._steps()  # refresh: earlier levels may have settled
            pending = [i for i in lvl if steps[i]["status"] not in ("done", "skipped")]
            # Re-check upstream verdicts for steps resuming after a restart.
            runnable: list[int] = []
            for i in pending:
                deps = [steps[d - 1] for d in self._deps_of(steps[i]) if 1 <= d <= len(steps)]
                bad = [d for d in deps if d["status"] in ("error", "cancelled", "skipped")]
                if bad:
                    db.workflow_step_update(
                        self.wf_id, steps[i]["step_no"], status="skipped",
                        error="Upstream step failed or was skipped",
                    )
                else:
                    runnable.append(i)
            pending = runnable
            if not pending:
                continue
            tasks = {i: asyncio.create_task(self._run_step(i)) for i in pending}
            self._tasks.update(tasks)
            done_vals = await asyncio.gather(*tasks.values(), return_exceptions=True)
            self._tasks.clear()
            level_failed = False
            for i, ok in zip(pending, done_vals):
                if isinstance(ok, BaseException):
                    if isinstance(ok, asyncio.CancelledError) and self._cancel.is_set():
                        raise ok
                    db.workflow_step_update(
                        self.wf_id, steps[i]["step_no"], status="error", error=str(ok)[:4000]
                    )
                    ok = False
                if not ok:
                    level_failed = True
            if level_failed:
                # Mark any still-running step of this level as errored, then skip
                # everything downstream. Re-read statuses: _run_step already
                # settled this level's steps in the DB.
                fresh = {s["step_no"]: s for s in self._steps()}
                for i in pending:
                    st = fresh.get(steps[i]["step_no"])
                    if st and st["status"] == "running":
                        db.workflow_step_update(self.wf_id, steps[i]["step_no"], status="error", error="Level aborted")
                        fresh[steps[i]["step_no"]] = db.workflow_step_get(self.wf_id, steps[i]["step_no"]) or st
                remaining = [no for no, s in fresh.items() if s["status"] in ("pending", "skipped")]
                stop_anyway = any(
                    str(fresh[no].get("on_error") or "stop") == "stop" for no in remaining
                )
                for no, s in fresh.items():
                    if s["status"] == "pending" and (stop_anyway or str(s.get("on_error") or "stop") == "stop"):
                        db.workflow_step_update(self.wf_id, no, status="skipped", error="Aborted by failed step")
                self._set_status("error" if stop_anyway else "done", finished_at=time.time())
                if self.notify_parent and parent_cid:
                    self._notify_parent_final()
                return
        self._set_status("done", finished_at=time.time())
        if self.notify_parent and parent_cid:
            self._notify_parent_final()

    def _notify_parent_final(self) -> None:
        wf = self._wf() or {}
        steps = self._steps()
        done = sum(1 for s in steps if s["status"] == "done")
        failed = sum(1 for s in steps if s["status"] in ("error", "cancelled"))
        summary = f"Workflow '{wf.get('title') or self.wf_id}': {done}/{len(steps)} steps done"
        if failed:
            summary += f", {failed} failed"
        try:
            from . import push

            push.fire_and_forget_push(
                "Workflow finished — Antigravity",
                summary[:160],
                url=f"/?cid={wf.get('parent_conversation_id') or ''}",
                tag=f"workflow-{self.wf_id}",
            )
        except Exception:
            pass

    # -- controls ---------------------------------------------------------

    async def steer_step(self, step_no: int, text: str) -> dict[str, Any]:
        st = db.workflow_step_get(self.wf_id, step_no)
        if not st:
            raise RuntimeError(f"Step {step_no} not found")
        text = (text or "").strip()
        if not text:
            raise RuntimeError("Steer text is required")
        rid = st.get("run_id") or ""
        if rid:
            run = db.subagent_run_get(rid)
            if run and run["status"] == "running":
                await self.manager.steer_subagent(rid, text)
                db.workflow_step_update(self.wf_id, step_no, steer_text=text[:2000])
                return db.workflow_step_get(self.wf_id, step_no) or {}
        cid = st.get("child_conversation_id") or ""
        if cid and self.manager.is_running(cid):
            self.manager.start_or_queue(cid, text)  # steering queue
            db.workflow_step_update(self.wf_id, step_no, steer_text=text[:2000])
            return db.workflow_step_get(self.wf_id, step_no) or {}
        raise RuntimeError("Step is not running (nothing to steer)")

    async def retry_step(self, step_no: int) -> dict[str, Any]:
        st = db.workflow_step_get(self.wf_id, step_no)
        if not st:
            raise RuntimeError(f"Step {step_no} not found")
        if st["status"] == "running":
            raise RuntimeError("Step is still running")
        db.workflow_step_update(
            self.wf_id, step_no, status="pending", error="", result="", attempt=0
        )
        # If this engine is still driving (level loop awaiting), it will pick
        # the reset step up on its next pass. Otherwise respawn a driver.
        wf = self._wf()
        if wf and self.wf_id not in getattr(self.manager, "_workflows_running", set()):
            if wf["status"] in ("done", "error", "cancelled", "running"):
                db.workflow_update(self.wf_id, status="running", finished_at=None)
                asyncio.create_task(self.run())
        return db.workflow_step_get(self.wf_id, step_no) or {}

    async def cancel(self) -> None:
        self._cancel.set()
        for t in list(self._tasks.values()):
            t.cancel()
        db.workflow_update(self.wf_id, status="cancelled", finished_at=time.time())
        for s in self._steps():
            if s["status"] in ("pending", "running"):
                db.workflow_step_update(self.wf_id, s["step_no"], status="cancelled", error="Workflow cancelled")

    def attach_watcher(self, task: asyncio.Task) -> None:
        self._watchers.append(task)


def build_engine(manager: Any, workflow_id: str, *, notify_parent: bool = True) -> WorkflowEngine:
    return WorkflowEngine(manager, workflow_id, notify_parent=notify_parent)


async def resume_workflows(manager: Any, emit: Callable[[str, dict[str, Any]], None] | None = None) -> int:
    """Resume workflows left 'running' by a restart. Returns the number resumed."""
    wfs = db.workflows_list(status="running", limit=100)
    resumed = 0
    for wf in wfs:
        steps = db.workflow_steps_list(wf["id"])
        # A step stuck in 'running' lost its turn — mark it for a fresh attempt.
        for s in steps:
            if s["status"] == "running":
                db.workflow_step_update(wf["id"], s["step_no"], status="pending")
        eng = build_engine(manager, wf["id"])
        asyncio.create_task(eng.run())
        resumed += 1
    return resumed
