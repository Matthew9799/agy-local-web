"""FastAPI application for agy-local-web v3."""

from __future__ import annotations

import asyncio
import copy
import fcntl
import functools
import hmac
import io
import json
import logging
import os
import pty
import re
import shlex
import shutil
import signal
import struct
import tempfile
import termios
import time
import uuid
import zipfile
from contextlib import asynccontextmanager
from datetime import datetime
from pathlib import Path
from typing import Any

from fastapi import Depends, FastAPI, File, HTTPException, Query, Request, Response, UploadFile, WebSocket, WebSocketDisconnect, status
from fastapi.middleware.gzip import GZipMiddleware
from fastapi.responses import FileResponse, JSONResponse, PlainTextResponse, StreamingResponse
from fastapi.staticfiles import StaticFiles
from pydantic import BaseModel, Field

import httpx

from . import auth, cache, db, mcp_registry, providers, push, skills, strata
from .agent_manager import available_mcp_servers, get_gemini_api_key, manager, refresh_conversation_summary
from .config import (
    PROVIDER_PRESETS,
    get_default_workspace,
    get_default_workspaces,
    get_disk_paths,
    get_host_user,
    get_log_dir,
    get_scripts_dir,
    host_exec_available,
    invalidate_config_cache,
    load_config,
    load_config_cached,
)

STATIC_DIR = Path(__file__).parent / "static"
LOG_DIR = get_log_dir()
UPLOAD_DIR = Path(os.environ.get("AGY_WEB_UPLOAD_DIR", "/data/uploads"))

_IDLE_TASK: asyncio.Task[None] | None = None
_SCHED_TASK: asyncio.Task[None] | None = None


def _compute_next_run(cron_expr: str) -> float:
    from croniter import croniter

    return float(croniter(cron_expr, datetime.now()).get_next(float))


async def _execute_schedule(sched: dict[str, Any]) -> dict[str, Any]:
    sid = sched["id"]
    now = time.time()
    try:
        next_run = _compute_next_run(sched["cron_expr"])
    except Exception:
        next_run = None
    db.update_schedule(sid, last_run_at=now, last_status="running", next_run_at=next_run)
    run_row = db.create_schedule_run(
        schedule_id=sid,
        schedule_name=sched.get("name") or sid,
        status="running",
    )
    run_id = run_row.get("id", "")
    # Workflow schedule: the row carries a step plan; launch a fresh workflow
    # per firing instead of a single conversation turn.
    steps: list[Any] = []
    try:
        steps = json.loads(sched.get("steps_json") or "[]")
    except ValueError:
        steps = []
    if steps:
        try:
            conv = db.create_conversation(
                title=f"[Scheduled] {sched['name']}",
                workspace=sched.get("workspace") or get_default_workspace(),
                backend=sched.get("backend") or "primary",
                persona_id=sched.get("persona_id") or "homelab-ops",
                allow_all_tools=os.environ.get("AGY_SCHEDULE_ALLOW_ALL_TOOLS", "0") == "1",
                review_file_edits=True,
            )
            out = await manager.start_workflow(conv["id"], steps, title=sched["name"])
            db.update_schedule(sid, last_conversation_id=conv["id"])
            summary = f"Workflow launched ({len(steps)} steps) — {out['workflow']['id']}"
            db.update_schedule(sid, last_status="running", last_output=summary[:8000])
            if run_id:
                db.update_schedule_run(run_id, conversation_id=conv["id"], status="running", summary=summary, output=summary)
            return db.get_schedule(sid) or sched
        except Exception as e:  # noqa: BLE001 — surfaced as schedule error
            db.update_schedule(sid, last_status="error", last_output=str(e)[:4000])
            if run_id:
                db.update_schedule_run(run_id, status="error", finished_at=time.time(), summary=str(e)[:400], output=str(e)[:4000])
            return db.get_schedule(sid) or sched
    sched_allow_all = os.environ.get("AGY_SCHEDULE_ALLOW_ALL_TOOLS", "0") == "1"
    conv = db.create_conversation(
        title=f"[Scheduled] {sched['name']}",
        workspace=sched.get("workspace") or get_default_workspace(),
        backend=sched.get("backend") or "primary",
        persona_id=sched.get("persona_id") or "homelab-ops",
        allow_all_tools=sched_allow_all,
        review_file_edits=True,
    )
    db.update_schedule(sid, last_conversation_id=conv["id"])
    if run_id:
        db.update_schedule_run(run_id, conversation_id=conv["id"])
    turn, _ = manager.start_or_queue(conv["id"], sched["prompt"])
    if turn.task:
        try:
            await turn.task
        except Exception as e:
            db.update_schedule(sid, last_status="error", last_output=str(e)[:4000])
            if run_id:
                db.update_schedule_run(run_id, status="error", finished_at=time.time(), summary=str(e)[:400], output=str(e)[:4000])
            return db.get_schedule(sid) or sched
    msgs = await asyncio.to_thread(db.get_messages, conv["id"])
    last_asst = next((m for m in reversed(msgs) if m["role"] == "assistant"), None)
    out_text = (last_asst.get("content") if last_asst else "") or ""
    st = (last_asst.get("status") if last_asst else "done") or "done"
    db.update_schedule(sid, last_status=st, last_output=out_text[:8000])
    if run_id:
        first_line = next((ln.strip() for ln in out_text.splitlines() if ln.strip()), "")
        db.update_schedule_run(
            run_id,
            conversation_id=conv["id"],
            status=st,
            finished_at=time.time(),
            summary=first_line[:300] or f"Completed ({st})",
            output=out_text[:8000],
        )
    return db.get_schedule(sid) or sched


async def _schedule_loop() -> None:
    while True:
        await asyncio.sleep(30)
        try:
            now = time.time()
            for sched in db.list_schedules():
                if not sched.get("enabled"):
                    continue
                nxt = sched.get("next_run_at")
                if nxt is None:
                    try:
                        nxt = _compute_next_run(sched["cron_expr"])
                        db.update_schedule(sched["id"], next_run_at=nxt)
                    except Exception:
                        continue
                if nxt <= now and sched.get("last_status") != "running":
                    asyncio.create_task(_execute_schedule(sched))
        except asyncio.CancelledError:
            raise
        except Exception:
            pass


async def _idle_unload_loop() -> None:
    while True:
        await asyncio.sleep(60)
        try:
            idle_mins = int(db.get_setting("idle_unload_minutes", 30) or 0)
            if idle_mins <= 0 or manager.active_turns > 0:
                continue
            if time.time() - manager.last_activity_ts < idle_mins * 60:
                continue
            cfg = load_config()
            if cfg.get("provider", {}).get("type") != "strata":
                continue
            st = await strata.get_full_status(cfg)
            if st.get("desktop_reachable") and st.get("loaded"):
                await strata.unload_model(cfg)
                strata._probe_clear(cfg)
                cache.cache_delete("strata_live_ctx|")
                manager.touch_activity()
        except asyncio.CancelledError:
            raise
        except Exception:
            pass


_LLM_PROXY_CLIENT: httpx.AsyncClient | None = None


@asynccontextmanager
async def lifespan(_: FastAPI):
    global _IDLE_TASK, _SCHED_TASK, _LLM_PROXY_CLIENT
    db.init_db()
    recovery = db.recover_orphaned_state()
    auth.ensure_initial_credentials()
    UPLOAD_DIR.mkdir(parents=True, exist_ok=True)
    if db.get_setting("idle_unload_minutes") is None:
        db.set_setting("idle_unload_minutes", 30)
    if db.get_setting("auto_resume_enabled") is None:
        db.set_setting("auto_resume_enabled", True)
    _LLM_PROXY_CLIENT = httpx.AsyncClient(
        timeout=httpx.Timeout(connect=15.0, read=600.0, write=60.0, pool=15.0),
        follow_redirects=True,
        limits=httpx.Limits(max_connections=32, max_keepalive_connections=8, keepalive_expiry=30.0),
    )
    _IDLE_TASK = asyncio.create_task(_idle_unload_loop())
    _SCHED_TASK = asyncio.create_task(_schedule_loop())
    try:
        from . import workflows as wf_mod

        resumed = await wf_mod.resume_workflows(manager)
        if resumed:
            print(f"[workflows] resumed {resumed} interrupted workflow(s)", flush=True)
        interrupted = recovery.get("interrupted_conversations") or []
        if (
            interrupted
            and bool(db.get_setting("auto_resume_enabled", True))
            and not os.environ.get("PYTEST_CURRENT_TEST")
        ):
            async def _delayed_auto_resume() -> None:
                await asyncio.sleep(2.0)
                cnt = await manager.auto_resume_interrupted(interrupted)
                if cnt:
                    print(f"[auto-resume] resumed {cnt} interrupted conversation(s)", flush=True)

            asyncio.create_task(_delayed_auto_resume())
        yield
    finally:
        for t in (_IDLE_TASK, _SCHED_TASK):
            if t:
                t.cancel()
                try:
                    await t
                except asyncio.CancelledError:
                    pass
        await manager.close_all()
        if _LLM_PROXY_CLIENT is not None:
            try:
                await _LLM_PROXY_CLIENT.aclose()
            except Exception:
                pass
            _LLM_PROXY_CLIENT = None


app = FastAPI(title="agy-local Web", version="5.2.2", lifespan=lifespan)


def _resolve_build_id() -> str:
    """Best-effort build identity for deploy verification.

    Precedence:
    1. BUILD_ID env var (set at image build time by self_update.sh),
    2. app/static/BUILD_ID file (written by self_update.sh into the repo tree;
       baked into the image by COPY app),
    3. short HEAD commit of the repo, if one is visible from inside the
       container (mounts differ per deployment, so this is opportunistic),
    4. "unknown".
    """
    env_id = (os.environ.get("BUILD_ID") or "").strip()
    if env_id:
        return env_id[:64]
    for path in (STATIC_DIR / "BUILD_ID", Path(__file__).resolve().parent / "BUILD_ID"):
        try:
            val = path.read_text().strip()
            if val:
                return val[:64]
        except OSError:
            pass
    for repo in (Path("/workspace/agy-local-web"), Path("/home/matt/agy-local-web"), Path("/opt/agy-local-web")):
        head = repo / ".git" / "HEAD"
        try:
            ref = head.read_text().strip()
            if ref.startswith("ref:"):
                ref_file = repo / ".git" / ref.split(" ", 1)[1]
                ref = ref_file.read_text().strip()
            if ref and len(ref) >= 7:
                return ref[:12]
        except OSError:
            continue
    return "unknown"


_BUILD_ID: str = _resolve_build_id()


class SSESafeGZipMiddleware:
    """GZip all non-streaming HTTP responses while keeping SSE/chat streams unbuffered."""

    def __init__(self, app_inner: Any, minimum_size: int = 1024) -> None:
        self.app = app_inner
        self.gzip = GZipMiddleware(app_inner, minimum_size=minimum_size)

    async def __call__(self, scope: dict[str, Any], receive: Any, send: Any) -> None:
        if scope.get("type") != "http":
            await self.app(scope, receive, send)
            return
        path = scope.get("path", "")
        if (
            path.endswith("/chat")
            or path.endswith("/stream")
            or path.startswith("/internal/llm/")
        ):
            await self.app(scope, receive, send)
            return
        await self.gzip(scope, receive, send)


class StaticCacheHeadersMiddleware:
    """Pure-ASGI cache header injector for /static/ assets (zero SSE overhead)."""

    def __init__(self, app_inner: Any) -> None:
        self.app = app_inner

    async def __call__(self, scope: dict[str, Any], receive: Any, send: Any) -> None:
        if scope.get("type") != "http":
            await self.app(scope, receive, send)
            return
        path = scope.get("path", "")
        if not path.startswith("/static/"):
            await self.app(scope, receive, send)
            return
        qs = (scope.get("query_string") or b"").decode("latin-1", errors="ignore")
        if path.startswith("/static/vendor/"):
            cc_val = b"public, max-age=31536000, immutable"
        elif "v=" in qs:
            cc_val = b"public, max-age=604800"
        else:
            cc_val = None

        if not cc_val:
            await self.app(scope, receive, send)
            return

        async def _send_with_cc(message: dict[str, Any]) -> None:
            if message.get("type") == "http.response.start":
                headers = [
                    (k, v) for (k, v) in message.get("headers", [])
                    if k.lower() != b"cache-control"
                ]
                headers.append((b"cache-control", cc_val))
                message = {**message, "headers": headers}
            await send(message)

        await self.app(scope, receive, _send_with_cc)


class SecurityHeadersMiddleware:
    """Pure-ASGI security header middleware (CSP, nosniff, DENY framing, Referrer-Policy)."""

    _CSP = (
        b"default-src 'self'; "
        b"script-src 'self'; "
        b"style-src 'self' 'unsafe-inline'; "
        b"img-src 'self' data: blob:; "
        b"connect-src 'self' ws: wss:; "
        b"font-src 'self' data:; "
        b"object-src 'none'; "
        b"base-uri 'self'; "
        b"frame-ancestors 'none'"
    )

    def __init__(self, app_inner: Any) -> None:
        self.app = app_inner

    async def __call__(self, scope: dict[str, Any], receive: Any, send: Any) -> None:
        if scope.get("type") != "http":
            await self.app(scope, receive, send)
            return

        async def _send_with_sec(message: dict[str, Any]) -> None:
            if message.get("type") == "http.response.start":
                headers = list(message.get("headers", []))
                existing = {k.lower() for k, _ in headers}
                if b"content-security-policy" not in existing:
                    headers.append((b"content-security-policy", self._CSP))
                if b"x-content-type-options" not in existing:
                    headers.append((b"x-content-type-options", b"nosniff"))
                if b"x-frame-options" not in existing:
                    headers.append((b"x-frame-options", b"DENY"))
                if b"referrer-policy" not in existing:
                    headers.append((b"referrer-policy", b"no-referrer"))
                message = {**message, "headers": headers}
            await send(message)

        await self.app(scope, receive, _send_with_sec)


app.add_middleware(SSESafeGZipMiddleware, minimum_size=1024)
app.add_middleware(StaticCacheHeadersMiddleware)
app.add_middleware(SecurityHeadersMiddleware)


app.mount("/static", StaticFiles(directory=str(STATIC_DIR)), name="static")


# ------------------------------------------------------------------ Schemas
class LoginRequest(BaseModel):
    username: str
    password: str
    totp_code: str | None = None


class CreateConversationRequest(BaseModel):
    title: str = "New conversation"
    workspace: str = ""
    proxy_mode: str = "direct"
    backend: str = "primary"
    model: str = "auto"
    persona_id: str = "default"
    lightweight: bool = True
    allow_all_tools: bool = True
    allow_outside_reads: bool = True
    review_file_edits: bool = True
    mcp_servers: list[str] = Field(default_factory=list)
    reasoning_level: str = "medium"


class UpdateConversationRequest(BaseModel):
    title: str | None = None
    workspace: str | None = None
    proxy_mode: str | None = None
    backend: str | None = None
    model: str | None = None
    persona_id: str | None = None
    lightweight: bool | None = None
    allow_all_tools: bool | None = None
    allow_outside_reads: bool | None = None
    review_file_edits: bool | None = None
    pinned: bool | None = None
    mcp_servers: list[str] | None = None
    reasoning_level: str | None = None


class ChatRequest(BaseModel):
    prompt: str = Field(..., min_length=1)
    # M2: explicit manual-compaction signal (the web UI's /compact command).
    # Replaces substring matching on the snapshot sentence anywhere in text.
    force_compact: bool = False
    context_conversation_ids: list[str] = Field(default_factory=list)


class AutoResumeSettingRequest(BaseModel):
    enabled: bool = True


class SkillUpsertRequest(BaseModel):
    name: str = Field(..., min_length=1, max_length=80)
    description: str = Field(default="", max_length=400)
    content: str = Field(default="", max_length=200_000)
    enabled: bool = True


class SkillToggleRequest(BaseModel):
    enabled: bool | None = None
    description: str | None = Field(default=None, max_length=400)
    content: str | None = Field(default=None, max_length=200_000)


class SubagentRequest(BaseModel):
    prompt: str = Field(..., min_length=1, max_length=64_000)
    title: str = Field(default="", max_length=120)
    role: str = Field(default="", max_length=60)
    model: str = Field(default="", max_length=120)
    workspace: str = Field(default="", max_length=300)
    read_only: bool = False
    notify_parent: bool = False


class SubagentSettingsRequest(BaseModel):
    enabled: bool | None = None
    max_parallel: int | None = Field(default=None, ge=0, le=8)
    native_enabled: bool | None = None
    orchestrator_only: bool | None = None


class SubagentTask(BaseModel):
    title: str = Field(default="", max_length=120)
    prompt: str = Field(..., min_length=1, max_length=16_000)
    role: str = Field(default="", max_length=60)
    model: str = Field(default="", max_length=120)
    workspace: str = Field(default="", max_length=300)
    read_only: bool = False


class SubagentBatchRequest(BaseModel):
    tasks: list[SubagentTask] = Field(..., min_length=1, max_length=16)


class SubagentSteerRequest(BaseModel):
    text: str = Field(..., min_length=1, max_length=8_000)


class ForkRequest(BaseModel):
    up_to_message_id: str | None = None


class ApprovalDecisionRequest(BaseModel):
    allow: bool


class ShellRequest(BaseModel):
    command: str = Field(..., min_length=1)
    cwd: str = ""
    timeout: int = Field(default=60, ge=1, le=300)


class SettingsUpdateRequest(BaseModel):
    idle_unload_minutes: int | None = Field(default=None, ge=0, le=1440)
    gemini_api_key: str | None = None


class ConnectionSettingsRequest(BaseModel):
    type: str = "llama_cpp"
    base_url: str = ""
    api_key: str | None = None
    clear_api_key: bool = False
    model: str = "auto"
    extra_headers: dict[str, str] = Field(default_factory=dict)
    compaction_token_threshold: int = Field(default=96000, ge=4000, le=2000000)
    # Strata-specific optional fields
    strata_host: str | None = None
    strata_port: int | None = Field(default=None, ge=1, le=65535)
    strata_mac: str | None = None
    wol_enabled: bool | None = None
    wol_broadcasts: list[str] | None = None
    proxy_mode: str | None = None
    lms2_proxy_url: str | None = None
    lms_proxy_url: str | None = None


class ChangePasswordRequest(BaseModel):
    current_password: str
    new_password: str = Field(..., min_length=8)


class TotpVerifyRequest(BaseModel):
    code: str


class TotpDisableRequest(BaseModel):
    current_password: str


class PersonaCreateRequest(BaseModel):
    name: str = Field(..., min_length=1, max_length=60)
    instructions: str = ""


class TemplateCreateRequest(BaseModel):
    name: str = Field(..., min_length=1, max_length=60)
    prompt: str = Field(..., min_length=1)


class ArtifactCreateRequest(BaseModel):
    conversation_id: str
    title: str = Field(..., min_length=1, max_length=120)
    kind: str = "markdown"
    content: str = Field(..., min_length=1)


class PasskeyRegisterVerifyRequest(BaseModel):
    name: str = "Face ID / Passkey"
    credential: dict[str, Any]


class PasskeyLoginOptionsRequest(BaseModel):
    username: str = ""


class PasskeyLoginVerifyRequest(BaseModel):
    username: str = ""
    challenge_id: str
    credential: dict[str, Any]


class FileWriteRequest(BaseModel):
    path: str
    content: str


class Fail2BanUnbanRequest(BaseModel):
    jail: str
    ip: str


class RunScriptRequest(BaseModel):
    script: str


class McpServerUpsertRequest(BaseModel):
    id: str = ""
    name: str = Field(..., min_length=1, max_length=80)
    transport: str = "stdio"
    command: str = ""
    args: list[str] = Field(default_factory=list)
    url: str = ""
    env: dict[str, str] = Field(default_factory=dict)
    description: str = ""
    enabled: bool = True
    source: str = "manual"
    source_path: str = ""


class McpToggleRequest(BaseModel):
    enabled: bool


class McpScanDirsRequest(BaseModel):
    dirs: list[str] = Field(default_factory=list)


class McpImportJsonRequest(BaseModel):
    json_text: str = Field(..., min_length=2)
    auto_enable: bool = False


class PushSubscribeRequest(BaseModel):
    endpoint: str
    keys: dict[str, str]


class PushUnsubscribeRequest(BaseModel):
    endpoint: str


class ProfileSaveRequest(BaseModel):
    name: str = Field(..., min_length=1, max_length=60)
    connection: ConnectionSettingsRequest | None = None


class ScheduleCreateRequest(BaseModel):
    name: str = Field(..., min_length=1, max_length=80)
    cron_expr: str = Field(..., min_length=5, max_length=64)
    prompt: str = Field(default="", max_length=16_000)
    workspace: str = ""
    backend: str = "primary"
    persona_id: str = "homelab-ops"
    enabled: bool = True
    steps: list[WorkflowStep] = Field(default_factory=list, max_length=16)


class ScheduleUpdateRequest(BaseModel):
    name: str | None = None
    cron_expr: str | None = None
    prompt: str | None = None
    enabled: bool | None = None
    steps: list[WorkflowStep] | None = None


class WorkflowTemplateCreateRequest(BaseModel):
    name: str = Field(..., min_length=1, max_length=120)
    steps: list[WorkflowStep] = Field(..., min_length=1, max_length=16)


class WorkflowTemplateUpdateRequest(BaseModel):
    name: str | None = Field(default=None, min_length=1, max_length=120)
    steps: list[WorkflowStep] | None = Field(default=None, min_length=1, max_length=16)


# ------------------------------------------------------------------ Public / PWA / Health
@app.get("/")
async def index():
    return FileResponse(STATIC_DIR / "index.html")


@app.get("/favicon.ico")
async def favicon():
    return FileResponse(STATIC_DIR / "favicon.ico", media_type="image/x-icon")


@app.get("/apple-touch-icon.png")
@app.get("/apple-touch-icon-precomposed.png")
async def apple_touch_icon():
    return FileResponse(STATIC_DIR / "apple-touch-icon.png", media_type="image/png")


@app.get("/sw.js")
async def service_worker():
    return FileResponse(
        STATIC_DIR / "sw.js",
        media_type="application/javascript",
        headers={"Service-Worker-Allowed": "/", "Cache-Control": "no-cache"},
    )


@app.get("/api/health")
async def health():
    return {
        "ok": True,
        "service": "agy-local-web",
        "version": app.version,
        "build_id": _BUILD_ID,
        "active_turns": manager.active_turns,
    }


@app.get("/api/build")
async def build_info():
    """Lightweight build identity for deploy verification (public, no secrets)."""
    return {"service": "agy-local-web", "version": app.version, "build_id": _BUILD_ID}


# ------------------------------------------------------------------ Auth
@app.post("/api/auth/login")
async def login(body: LoginRequest, request: Request, response: Response):
    client_ip = auth.get_client_ip(request)
    auth.check_login_rate_limit(client_ip)
    if not auth.verify_password(body.username, body.password):
        auth.record_login_failure(client_ip)
        raise HTTPException(status_code=status.HTTP_401_UNAUTHORIZED, detail="Invalid username or password")

    if auth.is_totp_enabled():
        if not (body.totp_code or "").strip():
            return JSONResponse(
                status_code=status.HTTP_401_UNAUTHORIZED,
                content={"detail": "Authenticator 2FA code required", "totp_required": True},
            )
        if not auth.verify_totp_code(auth.get_totp_secret(), body.totp_code or "", consume=True):
            auth.record_login_failure(client_ip)
            return JSONResponse(
                status_code=status.HTTP_401_UNAUTHORIZED,
                content={"detail": "Invalid 2FA code", "totp_required": True},
            )

    auth.clear_login_failures(client_ip)
    ua = request.headers.get("user-agent", "")
    token, _ = auth.create_session_token(body.username.strip(), ip=client_ip, user_agent=ua)
    is_https = (
        request.url.scheme == "https"
        or request.headers.get("x-forwarded-proto", "").lower() == "https"
    )
    response.set_cookie(
        key=auth.SESSION_COOKIE_NAME,
        value=token,
        httponly=True,
        secure=is_https,
        samesite="lax",
        max_age=auth.SESSION_TTL_SECONDS,
        path="/",
    )
    return {"ok": True, "username": body.username.strip()}


@app.post("/api/auth/logout")
async def logout(request: Request, response: Response):
    token = request.cookies.get(auth.SESSION_COOKIE_NAME)
    payload = auth.verify_session_token(token)
    if payload and payload.get("sid"):
        db.revoke_session(payload["sid"])
    response.delete_cookie(key=auth.SESSION_COOKIE_NAME, path="/")
    return {"ok": True}


@app.get("/api/auth/me")
async def me(sess: dict[str, Any] = Depends(auth.require_session)):
    return {
        "authenticated": True,
        "username": sess["u"],
        "session_id": sess.get("sid"),
        "totp_enabled": auth.is_totp_enabled(),
        "gemini_configured": bool(get_gemini_api_key()),
        "passkey_count": len(db.list_passkeys(str(sess["u"]))),
    }


# ------------------------------------------------------------------ Passkeys (WebAuthn / Face ID / Touch ID)
@app.post("/api/auth/passkey/login/options")
async def passkey_login_options(body: PasskeyLoginOptionsRequest, request: Request):
    try:
        return auth.begin_passkey_login(body.username.strip() or auth.get_default_username(), request)
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))


@app.post("/api/auth/passkey/login/verify")
async def passkey_login_verify(body: PasskeyLoginVerifyRequest, request: Request, response: Response):
    client_ip = auth.get_client_ip(request)
    auth.check_login_rate_limit(client_ip)
    try:
        username = auth.complete_passkey_login(body.username.strip() or auth.get_default_username(), body.challenge_id, body.credential, request)
    except Exception as e:
        auth.record_login_failure(client_ip)
        raise HTTPException(status_code=401, detail=f"Passkey verification failed: {e}")
    auth.clear_login_failures(client_ip)
    ua = request.headers.get("user-agent", "")
    token, _ = auth.create_session_token(username, ip=client_ip, user_agent=ua)
    is_https = request.url.scheme == "https" or request.headers.get("x-forwarded-proto", "").lower() == "https"
    response.set_cookie(
        key=auth.SESSION_COOKIE_NAME, value=token, httponly=True, secure=is_https,
        samesite="lax", max_age=auth.SESSION_TTL_SECONDS, path="/",
    )
    return {"ok": True, "username": username}


@app.post("/api/auth/passkey/register/options")
async def passkey_register_options(request: Request, sess: dict[str, Any] = Depends(auth.require_session)):
    return auth.begin_passkey_registration(str(sess["u"]), request)


@app.post("/api/auth/passkey/register/verify")
async def passkey_register_verify(
    body: PasskeyRegisterVerifyRequest,
    request: Request,
    sess: dict[str, Any] = Depends(auth.require_session),
):
    try:
        pk = auth.complete_passkey_registration(str(sess["u"]), body.name, body.credential, request)
        return {"ok": True, "passkey": pk}
    except Exception as e:
        raise HTTPException(status_code=400, detail=f"Passkey registration failed: {e}")


@app.get("/api/security/passkeys")
async def list_passkeys(sess: dict[str, Any] = Depends(auth.require_session)):
    return {"passkeys": db.list_passkeys(str(sess["u"]))}


@app.delete("/api/security/passkeys/{cred_id}")
async def delete_passkey(cred_id: str, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.delete_passkey(cred_id):
        raise HTTPException(status_code=404, detail="Passkey not found")
    return {"ok": True}


# ------------------------------------------------------------------ Security (Sessions, Password, 2FA)
@app.get("/api/security/sessions")
async def get_sessions(sess: dict[str, Any] = Depends(auth.require_session)):
    cur_sid = sess.get("sid")
    rows = db.list_sessions(str(sess["u"]))
    for r in rows:
        r["is_current"] = r["id"] == cur_sid
    return {"sessions": rows}


@app.delete("/api/security/sessions/{sid}")
async def revoke_session(sid: str, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.revoke_session(sid):
        raise HTTPException(status_code=404, detail="Session not found")
    return {"ok": True}


@app.post("/api/security/sessions/revoke-others")
async def revoke_other_sessions(sess: dict[str, Any] = Depends(auth.require_session)):
    count = db.revoke_other_sessions(str(sess["u"]), str(sess.get("sid") or ""))
    return {"ok": True, "revoked": count}


@app.post("/api/security/password")
async def change_password(body: ChangePasswordRequest, sess: dict[str, Any] = Depends(auth.require_session)):
    if not auth.verify_password(str(sess["u"]), body.current_password):
        raise HTTPException(status_code=400, detail="Current password is incorrect")
    try:
        auth.set_new_password(body.new_password)
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))
    db.revoke_other_sessions(str(sess["u"]), str(sess.get("sid") or ""))
    return {"ok": True}


@app.post("/api/security/totp/setup")
async def totp_setup(sess: dict[str, Any] = Depends(auth.require_session)):
    secret = auth.generate_totp_secret()
    db.set_setting("totp_pending_secret", secret)
    uri = auth.build_totp_uri(str(sess["u"]), secret)
    return {"secret": secret, "uri": uri, "qr_svg": auth.render_qr_svg(uri)}


@app.post("/api/security/totp/enable")
async def totp_enable(body: TotpVerifyRequest, sess: dict[str, Any] = Depends(auth.require_session)):
    pending = db.get_setting("totp_pending_secret", "")
    if not pending:
        raise HTTPException(status_code=400, detail="No pending 2FA setup; click Setup 2FA first.")
    if not auth.verify_totp_code(str(pending), body.code, consume=True):
        raise HTTPException(status_code=400, detail="Invalid 6-digit code")
    db.set_setting("totp_secret", str(pending))
    db.set_setting("totp_enabled", True)
    db.delete_setting("totp_pending_secret")
    db.revoke_other_sessions(str(sess["u"]), str(sess.get("sid") or ""))
    return {"ok": True, "totp_enabled": True}


@app.post("/api/security/totp/disable")
async def totp_disable(body: TotpDisableRequest, sess: dict[str, Any] = Depends(auth.require_session)):
    if not auth.verify_password(str(sess["u"]), body.current_password):
        raise HTTPException(status_code=400, detail="Current password is incorrect")
    db.set_setting("totp_enabled", False)
    db.delete_setting("totp_secret")
    db.delete_setting("totp_pending_secret")
    db.revoke_other_sessions(str(sess["u"]), str(sess.get("sid") or ""))
    return {"ok": True, "totp_enabled": False}


# ------------------------------------------------------------------ Internal Auth-Injecting LLM Proxy (Loopback Only)
@app.api_route("/internal/llm/{token}/v1/{path:path}", methods=["GET", "POST", "PUT", "DELETE"])
async def internal_llm_proxy(token: str, path: str, request: Request):
    client_host = request.client.host if request.client else ""
    if not hmac.compare_digest(token, providers.INTERNAL_PROXY_TOKEN) or client_host not in ("127.0.0.1", "::1", "localhost"):
        raise HTTPException(status_code=403, detail="Forbidden")

    from . import config as _cfg_mod
    cfg = load_config_cached() if load_config is _cfg_mod.load_config else load_config()
    up = providers.get_provider_upstream(cfg)
    upstream_base = up["base_url"].rstrip("/")
    if not upstream_base:
        raise HTTPException(status_code=502, detail="No upstream LLM base URL configured")

    target_url = f"{upstream_base}/{path.lstrip('/')}"
    if request.url.query:
        target_url = f"{target_url}?{request.url.query}"

    fwd_headers: dict[str, str] = {}
    for hk in ("content-type", "accept"):
        if hk in request.headers:
            fwd_headers[hk] = request.headers[hk]
    if up["api_key"]:
        fwd_headers["Authorization"] = f"Bearer {up['api_key']}"
    for ek, ev in (up.get("extra_headers") or {}).items():
        if ek and ev is not None:
            fwd_headers[str(ek)] = str(ev)

    body_bytes = await request.body()
    # Dynamically forward the active conversation's reasoning_effort when the
    # upstream model natively supports it (probed via /props chat_template).
    if request.method.upper() == "POST" and path.lstrip("/").startswith("chat/completions") and body_bytes:
        try:
            active_effort = manager.get_active_reasoning_effort()
            if active_effort:
                caps = await strata.probe_reasoning_capabilities(upstream_base, api_key=up.get("api_key"))
                supported = caps.get("reasoning_levels") or []
                if supported and active_effort in supported:
                    parsed = json.loads(body_bytes.decode("utf-8"))
                    if isinstance(parsed, dict) and "reasoning_effort" not in parsed:
                        parsed["reasoning_effort"] = active_effort
                        body_bytes = json.dumps(parsed).encode("utf-8")
        except Exception:
            pass
    shared_client = _LLM_PROXY_CLIENT if (
        _LLM_PROXY_CLIENT is not None and type(_LLM_PROXY_CLIENT) is httpx.AsyncClient
    ) else None
    owns_client = shared_client is None
    client = shared_client or httpx.AsyncClient(
        timeout=httpx.Timeout(connect=15.0, read=600.0, write=60.0, pool=15.0),
        follow_redirects=True,
    )
    retryable_exc = (
        httpx.RemoteProtocolError,
        httpx.ConnectError,
        httpx.ReadError,
        httpx.WriteError,
        httpx.ConnectTimeout,
        httpx.PoolTimeout,
    )
    resp = None
    last_err: Exception | None = None
    for attempt in range(3):
        if attempt > 0:
            # Retry on a brand-new connection so a stale/reset keep-alive socket never causes a 502.
            if owns_client:
                try:
                    await client.aclose()
                except Exception:
                    pass
            owns_client = True
            client = httpx.AsyncClient(
                timeout=httpx.Timeout(connect=15.0, read=600.0, write=60.0, pool=15.0),
                follow_redirects=True,
            )
            await asyncio.sleep(0.5 * attempt)
        req = client.build_request(request.method, target_url, headers=fwd_headers, content=body_bytes)
        try:
            resp = await client.send(req, stream=True)
            last_err = None
            break
        except retryable_exc as e:
            last_err = e
            logging.warning(
                "Upstream LLM proxy transient error (attempt %d/3, %s %s): %s: %s",
                attempt + 1, request.method, target_url, type(e).__name__, e,
            )
            continue
        except Exception as e:
            last_err = e
            logging.warning(
                "Upstream LLM proxy error (%s %s): %s: %s",
                request.method, target_url, type(e).__name__, e,
            )
            break

    if resp is None:
        if owns_client:
            try:
                await client.aclose()
            except Exception:
                pass
        err_cls = type(last_err).__name__ if last_err else "Error"
        err_msg = str(last_err) if last_err and str(last_err) else "upstream connection dropped"
        raise HTTPException(status_code=502, detail=f"Upstream LLM request failed ({err_cls}): {err_msg}")

    resp_headers = {}
    for hk in ("content-type", "cache-control", "x-request-id"):
        if hk in resp.headers:
            resp_headers[hk] = resp.headers[hk]

    async def _stream_body():
        try:
            async for chunk in resp.aiter_bytes():
                yield chunk
        finally:
            await resp.aclose()
            if owns_client:
                await client.aclose()

    return StreamingResponse(_stream_body(), status_code=resp.status_code, headers=resp_headers)


# ------------------------------------------------------------------ Provider / Strata / WoL / Config / Settings
@app.get("/api/status")
async def get_status(fresh: bool = False, _: dict[str, Any] = Depends(auth.require_session)):
    cached = None if fresh else cache.cache_get("status")
    if isinstance(cached, dict):
        st = dict(cached)
    else:
        from . import config as _cfg_mod
        cfg = load_config_cached() if load_config is _cfg_mod.load_config else load_config()
        st = await providers.get_unified_status(cfg)
        cache.cache_set("status", dict(st), ttl_seconds=4.0)
    st["idle_unload_minutes"] = int(db.get_setting("idle_unload_minutes", 30) or 0)
    st["idle_seconds"] = int(max(0, time.time() - manager.last_activity_ts))
    st["gemini_configured"] = bool(get_gemini_api_key())
    st["host_exec"] = host_exec_available()
    return st


@app.post("/api/strata/wake")
async def wake_desktop(_: dict[str, Any] = Depends(auth.require_session)):
    return await strata.send_wol(load_config())


@app.post("/api/strata/load")
async def load_strata(_: dict[str, Any] = Depends(auth.require_session)):
    manager.touch_activity()
    try:
        st = await strata.ensure_loaded(load_config())
        strata._probe_clear(load_config())
        return {"ok": True, "status": st}
    except Exception as e:
        raise HTTPException(status_code=502, detail=str(e))


@app.post("/api/strata/unload")
async def unload_strata(_: dict[str, Any] = Depends(auth.require_session)):
    from . import config as _cfg_mod
    cfg = load_config_cached() if load_config is _cfg_mod.load_config else load_config()
    res = await strata.unload_model(cfg)
    strata._probe_clear(cfg)
    cache.cache_delete("status")
    cache.cache_delete("strata_live_ctx|")
    cache.cache_delete("prov_status:")
    return res


_SENSITIVE_HDR_PARTS = ("auth", "key", "token", "secret", "cookie", "pass")


def _redact_extra_headers(hdrs: dict[str, Any] | None) -> dict[str, str]:
    out: dict[str, str] = {}
    for k, v in (hdrs or {}).items():
        ks = str(k)
        if any(p in ks.lower() for p in _SENSITIVE_HDR_PARTS):
            out[ks] = "***"
        else:
            out[ks] = str(v)
    return out


def _build_connection_view(cfg: dict[str, Any]) -> dict[str, Any]:
    up = providers.get_provider_upstream(cfg)
    return {
        "type": up["type"],
        "label": up["label"],
        "base_url": up["base_url"],
        "has_api_key": bool(up["api_key"]),
        "model": up["model"],
        "extra_headers": _redact_extra_headers(up["extra_headers"]),
        "compaction_token_threshold": int(cfg.get("agent", {}).get("compaction_token_threshold") or 96000),
        "strata_host": cfg["desktop"]["host"],
        "strata_port": int(cfg["desktop"]["port"]),
        "strata_mac": cfg["desktop"].get("mac", ""),
        "wol_enabled": bool(cfg["desktop"].get("wol_enabled", False)),
        "wol_broadcasts": cfg["desktop"].get("wol_broadcasts", ["255.255.255.255"]),
        "proxy_mode": cfg["proxy"].get("mode", "direct"),
        "lms2_proxy_url": cfg["proxy"].get("lms2_proxy_url", ""),
        "lms_proxy_url": cfg["proxy"].get("lms_proxy_url", ""),
    }


@app.get("/api/settings/connection")
async def get_connection_settings(_: dict[str, Any] = Depends(auth.require_session)):
    cfg = load_config()
    return {
        "connection": _build_connection_view(cfg),
        "presets": PROVIDER_PRESETS,
    }


@app.put("/api/settings/connection")
async def update_connection_settings(body: ConnectionSettingsRequest, _: dict[str, Any] = Depends(auth.require_session)):
    ptype = body.type.strip().lower()
    if ptype not in PROVIDER_PRESETS:
        raise HTTPException(status_code=400, detail=f"Unsupported provider type: {ptype}")

    existing_saved = db.get_setting("llm_connection")
    existing_cfg = load_config()
    prev_key = ""
    if isinstance(existing_saved, dict) and existing_saved.get("api_key"):
        prev_key = str(existing_saved["api_key"])
    elif existing_cfg.get("provider", {}).get("api_key"):
        prev_key = str(existing_cfg["provider"]["api_key"])

    if body.clear_api_key:
        final_key = ""
    elif body.api_key is not None and body.api_key.strip():
        final_key = body.api_key.strip()
    else:
        final_key = prev_key

    prev_hdrs = existing_saved.get("extra_headers") if isinstance(existing_saved, dict) else {}
    merged_hdrs: dict[str, str] = {}
    for k, v in (body.extra_headers or {}).items():
        ks, vs = str(k).strip(), str(v).strip()
        if not ks:
            continue
        if vs == "***" and isinstance(prev_hdrs, dict) and ks in prev_hdrs:
            merged_hdrs[ks] = str(prev_hdrs[ks])
        else:
            merged_hdrs[ks] = vs

    payload: dict[str, Any] = {
        "type": ptype,
        "base_url": body.base_url.strip() or PROVIDER_PRESETS[ptype]["default_base_url"],
        "api_key": final_key,
        "model": body.model.strip() or "auto",
        "extra_headers": merged_hdrs,
        "compaction_token_threshold": int(body.compaction_token_threshold),
    }
    if ptype == "strata":
        payload["strata_host"] = (body.strata_host or existing_cfg["desktop"]["host"]).strip()
        payload["strata_port"] = int(body.strata_port or existing_cfg["desktop"]["port"])
        payload["strata_mac"] = (body.strata_mac if body.strata_mac is not None else existing_cfg["desktop"].get("mac", "")).strip()
        payload["wol_enabled"] = bool(body.wol_enabled) if body.wol_enabled is not None else bool(existing_cfg["desktop"].get("wol_enabled", False))
        payload["wol_broadcasts"] = body.wol_broadcasts if body.wol_broadcasts is not None else existing_cfg["desktop"].get("wol_broadcasts", ["255.255.255.255"])
        payload["proxy_mode"] = (body.proxy_mode or existing_cfg["proxy"].get("mode", "direct")).strip()
        payload["lms2_proxy_url"] = (body.lms2_proxy_url if body.lms2_proxy_url is not None else existing_cfg["proxy"].get("lms2_proxy_url", "")).strip()
        payload["lms_proxy_url"] = (body.lms_proxy_url if body.lms_proxy_url is not None else existing_cfg["proxy"].get("lms_proxy_url", "")).strip()
        payload["base_url"] = f"http://{payload['strata_host']}:{payload['strata_port']}/v1"
    elif ptype == "gemini" and final_key:
        db.set_setting("gemini_api_key", final_key)

    db.set_setting("llm_connection", payload)
    cache.cache_delete("status")
    cache.cache_delete("prov_status:")
    invalidate_config_cache()
    await manager.close_idle_sessions()
    new_cfg = load_config()
    st = await providers.get_unified_status(new_cfg)
    return {"ok": True, "connection": _build_connection_view(new_cfg), "status": st}


# ------------------------------------------------------------------ Saved LLM Connection Profiles
def _list_profiles_redacted() -> list[dict[str, Any]]:
    raw = db.get_setting("llm_profiles")
    if not isinstance(raw, list):
        return []
    out: list[dict[str, Any]] = []
    for p in raw:
        if not isinstance(p, dict) or not p.get("id"):
            continue
        item = {k: v for k, v in p.items() if k != "api_key"}
        item["has_api_key"] = bool(p.get("api_key"))
        out.append(item)
    return out


@app.get("/api/settings/profiles")
async def get_connection_profiles(_: dict[str, Any] = Depends(auth.require_session)):
    return {"profiles": _list_profiles_redacted()}


@app.post("/api/settings/profiles")
async def save_connection_profile(body: ProfileSaveRequest, _: dict[str, Any] = Depends(auth.require_session)):
    existing_saved = db.get_setting("llm_connection")
    cfg = load_config()
    if body.connection is not None:
        c = body.connection
        prev_key = str(existing_saved.get("api_key", "")) if isinstance(existing_saved, dict) else str(cfg["provider"].get("api_key", ""))
        key = "" if c.clear_api_key else (c.api_key.strip() if c.api_key and c.api_key.strip() else prev_key)
        entry: dict[str, Any] = {
            "id": uuid.uuid4().hex[:8],
            "name": body.name.strip(),
            "type": c.type.strip().lower(),
            "base_url": c.base_url.strip() or PROVIDER_PRESETS.get(c.type.strip().lower(), {}).get("default_base_url", ""),
            "api_key": key,
            "model": c.model.strip() or "auto",
            "extra_headers": c.extra_headers or {},
            "compaction_token_threshold": int(c.compaction_token_threshold),
            "strata_host": c.strata_host,
            "strata_port": c.strata_port,
            "strata_mac": c.strata_mac,
            "wol_enabled": c.wol_enabled,
            "wol_broadcasts": c.wol_broadcasts,
            "proxy_mode": c.proxy_mode,
            "lms2_proxy_url": c.lms2_proxy_url,
            "lms_proxy_url": c.lms_proxy_url,
        }
    else:
        view = _build_connection_view(cfg)
        entry = {
            "id": uuid.uuid4().hex[:8],
            "name": body.name.strip(),
            **{k: v for k, v in view.items() if k not in ("has_api_key", "label")},
            "api_key": str(existing_saved.get("api_key", "")) if isinstance(existing_saved, dict) else str(cfg["provider"].get("api_key", "")),
        }
    profiles = db.get_setting("llm_profiles")
    if not isinstance(profiles, list):
        profiles = []
    # Replace profile with same name if present
    profiles = [p for p in profiles if isinstance(p, dict) and p.get("name", "").lower() != entry["name"].lower()]
    profiles.append(entry)
    db.set_setting("llm_profiles", profiles)
    return {"ok": True, "profiles": _list_profiles_redacted()}


@app.post("/api/settings/profiles/{pid}/activate")
async def activate_connection_profile(pid: str, _: dict[str, Any] = Depends(auth.require_session)):
    profiles = db.get_setting("llm_profiles")
    target = next((p for p in (profiles or []) if isinstance(p, dict) and p.get("id") == pid), None)
    if not target:
        raise HTTPException(status_code=404, detail="Profile not found")
    payload = {k: v for k, v in target.items() if k not in ("id", "name") and v is not None}
    db.set_setting("llm_connection", payload)
    if payload.get("type") == "gemini" and payload.get("api_key"):
        db.set_setting("gemini_api_key", str(payload["api_key"]))
    cache.cache_delete("status")
    cache.cache_delete("prov_status:")
    invalidate_config_cache()
    await manager.close_all()
    new_cfg = load_config()
    st = await providers.get_unified_status(new_cfg)
    return {"ok": True, "profile_name": target["name"], "connection": _build_connection_view(new_cfg), "status": st}


@app.delete("/api/settings/profiles/{pid}")
async def delete_connection_profile(pid: str, _: dict[str, Any] = Depends(auth.require_session)):
    profiles = db.get_setting("llm_profiles")
    if not isinstance(profiles, list):
        raise HTTPException(status_code=404, detail="Profile not found")
    kept = [p for p in profiles if isinstance(p, dict) and p.get("id") != pid]
    if len(kept) == len(profiles):
        raise HTTPException(status_code=404, detail="Profile not found")
    db.set_setting("llm_profiles", kept)
    return {"ok": True, "profiles": _list_profiles_redacted()}


@app.post("/api/settings/connection/test")
async def test_connection_settings(body: ConnectionSettingsRequest, _: dict[str, Any] = Depends(auth.require_session)):
    ptype = body.type.strip().lower()
    existing_cfg = load_config()
    existing_up = providers.get_provider_upstream(existing_cfg)
    api_key = "" if body.clear_api_key else (body.api_key.strip() if body.api_key and body.api_key.strip() else existing_up["api_key"])

    if ptype == "strata":
        test_cfg = copy.deepcopy(existing_cfg)
        if body.strata_host:
            test_cfg["desktop"]["host"] = body.strata_host.strip()
        if body.strata_port:
            test_cfg["desktop"]["port"] = int(body.strata_port)
        if api_key:
            test_cfg["strata"]["api_key"] = api_key
        if body.lms2_proxy_url:
            test_cfg["proxy"]["lms2_proxy_url"] = body.lms2_proxy_url.strip()
        if body.lms_proxy_url:
            test_cfg["proxy"]["lms_proxy_url"] = body.lms_proxy_url.strip()
        st = await strata.get_full_status(test_cfg)
        models = [st["model"]] if st.get("model") else []
        return {
            "ok": bool(st.get("desktop_reachable")),
            "auth_error": bool(st.get("auth_error")),
            "models": models,
            "context_native": st.get("context_native"),
            "engine": st.get("engine") or "Strata",
            "error": st.get("error"),
            "latency_ms": 0,
        }

    base_url = body.base_url.strip() or PROVIDER_PRESETS.get(ptype, {}).get("default_base_url", "")
    if os.environ.get("IN_DOCKER", "0") == "1":
        for needle in ("http://127.0.0.1", "http://localhost", "https://127.0.0.1", "https://localhost"):
            if base_url.startswith(needle):
                base_url = base_url.replace("127.0.0.1", "host.docker.internal", 1).replace("localhost", "host.docker.internal", 1)
    if ptype == "gemini":
        api_key = api_key or get_gemini_api_key()
    return await providers.list_provider_models(
        provider_type=ptype,
        base_url=base_url,
        api_key=api_key,
        extra_headers=body.extra_headers or {},
        timeout=8.0,
    )


# ------------------------------------------------------------------ Web Push Notifications (VAPID)
@app.get("/api/push/vapid-public-key")
async def get_vapid_public_key(request: Request, _: dict[str, Any] = Depends(auth.require_session)):
    host = request.headers.get("x-forwarded-host") or request.headers.get("host") or ""
    return {
        "public_key": push.get_public_key(origin_host=host),
        "subscription_count": len(push.list_subscriptions()),
    }


@app.post("/api/push/subscribe")
async def subscribe_push(body: PushSubscribeRequest, request: Request, _: dict[str, Any] = Depends(auth.require_session)):
    host = request.headers.get("x-forwarded-host") or request.headers.get("host") or ""
    try:
        subs = push.add_subscription(body.model_dump(), user_agent=request.headers.get("user-agent", ""), origin_host=host)
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))
    return {"ok": True, "subscription_count": len(subs)}


@app.post("/api/push/unsubscribe")
async def unsubscribe_push(body: PushUnsubscribeRequest, _: dict[str, Any] = Depends(auth.require_session)):
    subs = push.remove_subscription(body.endpoint)
    return {"ok": True, "subscription_count": len(subs)}


@app.post("/api/push/test")
async def test_push(request: Request, _: dict[str, Any] = Depends(auth.require_session)):
    host = request.headers.get("x-forwarded-host") or request.headers.get("host") or ""
    res = await push.send_push("Antigravity Local", "Push notifications are active on this device!", url="/", tag="agy-test", origin_host=host)
    return {"ok": res["sent"] > 0, **res}


# ------------------------------------------------------------------ MCP Server Registry & Scanner
@app.get("/api/mcp/servers")
async def get_mcp_servers(_: dict[str, Any] = Depends(auth.require_session)):
    return {
        "servers": mcp_registry.list_servers(),
        "scan_dirs": mcp_registry.get_scan_dirs(),
    }


@app.post("/api/mcp/servers")
async def create_or_update_mcp_server(body: McpServerUpsertRequest, _: dict[str, Any] = Depends(auth.require_session)):
    item = mcp_registry.upsert_server(body.model_dump())
    await manager.close_idle_sessions()
    return {"server": item, "servers": mcp_registry.list_servers()}


@app.patch("/api/mcp/servers/{sid}")
async def toggle_mcp_server(sid: str, body: McpToggleRequest, _: dict[str, Any] = Depends(auth.require_session)):
    item = mcp_registry.set_server_enabled(sid, body.enabled)
    if not item:
        raise HTTPException(status_code=404, detail="MCP server not found")
    await manager.close_idle_sessions()
    return {"server": item, "servers": mcp_registry.list_servers()}


@app.delete("/api/mcp/servers/{sid}")
async def delete_mcp_server(sid: str, _: dict[str, Any] = Depends(auth.require_session)):
    if not mcp_registry.delete_server(sid):
        raise HTTPException(status_code=404, detail="MCP server not found")
    await manager.close_idle_sessions()
    return {"ok": True, "servers": mcp_registry.list_servers()}


@app.post("/api/mcp/import-json")
async def import_mcp_json(body: McpImportJsonRequest, _: dict[str, Any] = Depends(auth.require_session)):
    try:
        parsed = json.loads(body.json_text)
        if not isinstance(parsed, dict):
            raise ValueError("JSON root must be an object")
    except Exception as e:
        raise HTTPException(status_code=400, detail=f"Invalid JSON: {e}")
    entries = mcp_registry.import_mcp_json_config(parsed, auto_enable=body.auto_enable)
    if not entries:
        raise HTTPException(status_code=400, detail='No valid MCP servers found. Expected {"mcpServers": {"name": {"command": ..., "args": [...]}}}')
    for e in entries:
        mcp_registry.upsert_server(e)
    await manager.close_idle_sessions()
    return {"imported_count": len(entries), "servers": mcp_registry.list_servers()}


@app.put("/api/mcp/scan-dirs")
async def update_mcp_scan_dirs(body: McpScanDirsRequest, _: dict[str, Any] = Depends(auth.require_session)):
    dirs = mcp_registry.set_scan_dirs(body.dirs)
    return {"scan_dirs": dirs}


@app.post("/api/mcp/scan")
async def scan_mcp_dirs(_: dict[str, Any] = Depends(auth.require_session)):
    res = await asyncio.to_thread(mcp_registry.scan_directories)
    return res


@app.get("/api/config")
async def get_config(_: dict[str, Any] = Depends(auth.require_session)):
    cfg = load_config()
    if cfg.get("strata", {}).get("api_key"):
        cfg["strata"]["api_key"] = "***REDACTED***"
    if cfg.get("provider", {}).get("api_key"):
        cfg["provider"]["api_key"] = "***REDACTED***"
    workspaces = [w for w in get_default_workspaces() if Path(w).exists()]
    if not workspaces:
        workspaces = [get_default_workspace()]
    has_saved_conn = isinstance(db.get_setting("llm_connection"), dict) and bool(db.get_setting("llm_connection"))
    has_env_conn = bool(os.environ.get("LLM_BASE_URL") or os.environ.get("AGY_LOCAL_CONFIG") or os.environ.get("STRATA_HOST") or os.environ.get("GEMINI_API_KEY"))
    return {
        "config": cfg,
        "connection": _build_connection_view(cfg),
        "profiles": _list_profiles_redacted(),
        "needs_setup": not (has_saved_conn or has_env_conn),
        "presets": PROVIDER_PRESETS,
        "workspaces": workspaces,
        "default_workspace": get_default_workspace(),
        "host_exec": host_exec_available(),
        "mcp_servers": available_mcp_servers(),
        "personas": db.list_personas(),
        "templates": db.list_templates(),
        "idle_unload_minutes": int(db.get_setting("idle_unload_minutes", 30) or 0),
        "gemini_configured": bool(get_gemini_api_key()),
    }


@app.get("/api/settings")
async def get_settings(_: dict[str, Any] = Depends(auth.require_session)):
    return {
        "idle_unload_minutes": int(db.get_setting("idle_unload_minutes", 30) or 0),
        "gemini_configured": bool(get_gemini_api_key()),
    }


@app.patch("/api/settings")
async def update_settings(body: SettingsUpdateRequest, _: dict[str, Any] = Depends(auth.require_session)):
    if body.idle_unload_minutes is not None:
        db.set_setting("idle_unload_minutes", int(body.idle_unload_minutes))
    if body.gemini_api_key is not None:
        val = body.gemini_api_key.strip()
        if val:
            db.set_setting("gemini_api_key", val)
        else:
            db.delete_setting("gemini_api_key")
    return {
        "idle_unload_minutes": int(db.get_setting("idle_unload_minutes", 30) or 0),
        "gemini_configured": bool(get_gemini_api_key()),
    }


# ------------------------------------------------------------------ Personas, Templates, Artifacts
@app.get("/api/personas")
async def list_personas(_: dict[str, Any] = Depends(auth.require_session)):
    return {"personas": db.list_personas()}


@app.post("/api/personas")
async def create_persona(body: PersonaCreateRequest, _: dict[str, Any] = Depends(auth.require_session)):
    return {"persona": db.create_persona(body.name, body.instructions)}


@app.delete("/api/personas/{pid}")
async def delete_persona(pid: str, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.delete_persona(pid):
        raise HTTPException(status_code=404, detail="Persona not found or built-in")
    return {"ok": True}


@app.get("/api/templates")
async def list_templates(_: dict[str, Any] = Depends(auth.require_session)):
    return {"templates": db.list_templates()}


@app.post("/api/templates")
async def create_template(body: TemplateCreateRequest, _: dict[str, Any] = Depends(auth.require_session)):
    return {"template": db.create_template(body.name, body.prompt)}


@app.delete("/api/templates/{tid}")
async def delete_template(tid: str, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.delete_template(tid):
        raise HTTPException(status_code=404, detail="Template not found or built-in")
    return {"ok": True}


@app.get("/api/artifacts")
async def list_artifacts(conversation_id: str | None = None, _: dict[str, Any] = Depends(auth.require_session)):
    return {"artifacts": db.list_artifacts(conversation_id)}


@app.post("/api/artifacts")
async def create_artifact(body: ArtifactCreateRequest, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.get_conversation(body.conversation_id):
        raise HTTPException(status_code=404, detail="Conversation not found")
    return {"artifact": db.create_artifact(body.conversation_id, title=body.title, content=body.content, kind=body.kind)}


@app.delete("/api/artifacts/{aid}")
async def delete_artifact(aid: str, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.delete_artifact(aid):
        raise HTTPException(status_code=404, detail="Artifact not found")
    return {"ok": True}


_OFFICE_EXTS = {"doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "rtf"}


def _extract_document_text(dest: Path, ext: str, max_chars: int = 30_000) -> str:
    """Extract readable text from PDF and Office Open XML (.docx/.xlsx/.pptx) uploads."""
    import xml.etree.ElementTree as ET

    e = (ext or "").lower().lstrip(".")
    try:
        if e == "pdf":
            from pypdf import PdfReader

            reader = PdfReader(str(dest))
            pages: list[str] = []
            used = 0
            for idx, page in enumerate(reader.pages, start=1):
                txt = (page.extract_text() or "").strip()
                if not txt:
                    continue
                block = f"--- Page {idx} ---\n{txt}"
                pages.append(block)
                used += len(block)
                if used >= max_chars:
                    break
            return "\n\n".join(pages)[:max_chars]

        if e == "docx":
            with zipfile.ZipFile(dest, "r") as zf:
                if "word/document.xml" not in zf.namelist():
                    return ""
                root = ET.fromstring(zf.read("word/document.xml"))
            paras: list[str] = []
            for p in root.iter():
                if p.tag.endswith("}p"):
                    runs = [t.text for t in p.iter() if t.tag.endswith("}t") and t.text]
                    if runs:
                        paras.append("".join(runs))
            return "\n".join(paras)[:max_chars]

        if e == "xlsx":
            with zipfile.ZipFile(dest, "r") as zf:
                names = set(zf.namelist())
                shared: list[str] = []
                if "xl/sharedStrings.xml" in names:
                    sroot = ET.fromstring(zf.read("xl/sharedStrings.xml"))
                    for si in sroot.iter():
                        if si.tag.endswith("}si"):
                            shared.append("".join(t.text or "" for t in si.iter() if t.tag.endswith("}t")))
                sheet_files = sorted(n for n in names if n.startswith("xl/worksheets/sheet") and n.endswith(".xml"))
                out_blocks: list[str] = []
                for sidx, sf in enumerate(sheet_files, start=1):
                    root = ET.fromstring(zf.read(sf))
                    rows_txt: list[str] = [f"--- Sheet {sidx} ---"]
                    for row in root.iter():
                        if not row.tag.endswith("}row"):
                            continue
                        vals: list[str] = []
                        for c in row:
                            if not c.tag.endswith("}c"):
                                continue
                            ctype = c.attrib.get("t", "")
                            v_el = next((ch for ch in c if ch.tag.endswith("}v")), None)
                            is_el = next((ch for ch in c if ch.tag.endswith("}is")), None)
                            val = ""
                            if ctype == "s" and v_el is not None and v_el.text and v_el.text.isdigit():
                                idx_s = int(v_el.text)
                                val = shared[idx_s] if 0 <= idx_s < len(shared) else ""
                            elif is_el is not None:
                                val = "".join(t.text or "" for t in is_el.iter() if t.tag.endswith("}t"))
                            elif v_el is not None and v_el.text:
                                val = v_el.text
                            vals.append(val)
                        if any(vals):
                            rows_txt.append(" | ".join(vals))
                    out_blocks.append("\n".join(rows_txt))
                return "\n\n".join(out_blocks)[:max_chars]

        if e == "pptx":
            with zipfile.ZipFile(dest, "r") as zf:
                slides = sorted(n for n in zf.namelist() if n.startswith("ppt/slides/slide") and n.endswith(".xml"))
                out_blocks = []
                for idx, sf in enumerate(slides, start=1):
                    root = ET.fromstring(zf.read(sf))
                    texts = [t.text.strip() for t in root.iter() if t.tag.endswith("}t") and t.text and t.text.strip()]
                    if texts:
                        out_blocks.append(f"--- Slide {idx} ---\n" + "\n".join(texts))
                return "\n\n".join(out_blocks)[:max_chars]
    except Exception:
        return ""
    return ""


# ------------------------------------------------------------------ Uploads / Attachments (Streaming Large Files)
@app.post("/api/uploads")
async def upload_file(file: UploadFile = File(...), _: dict[str, Any] = Depends(auth.require_session)):
    max_bytes = int(os.environ.get("AGY_MAX_UPLOAD_BYTES", "52428800"))  # 50 MB default
    safe_name = re.sub(r"[^a-zA-Z0-9._-]+", "_", file.filename or "upload.txt").strip("_") or "upload.txt"
    stored_name = f"{uuid.uuid4().hex[:8]}_{safe_name}"
    UPLOAD_DIR.mkdir(parents=True, exist_ok=True)
    dest = UPLOAD_DIR / stored_name
    total_bytes = 0
    first_chunk = b""
    tail_buf = bytearray()
    head_buf = bytearray()
    head_cap = 22_000
    tail_cap = 8_000
    try:
        with dest.open("wb") as out:
            while True:
                chunk = await file.read(65_536)
                if not chunk:
                    break
                total_bytes += len(chunk)
                if total_bytes > max_bytes:
                    out.close()
                    dest.unlink(missing_ok=True)
                    raise HTTPException(
                        status_code=413,
                        detail=f"Upload exceeds {round(max_bytes / (1024 * 1024), 1)} MB limit",
                    )
                if not first_chunk:
                    first_chunk = chunk[:4096]
                if len(head_buf) < head_cap:
                    need = head_cap - len(head_buf)
                    head_buf.extend(chunk[:need])
                tail_buf.extend(chunk)
                if len(tail_buf) > tail_cap:
                    del tail_buf[: len(tail_buf) - tail_cap]
                out.write(chunk)
    except HTTPException:
        raise
    except Exception as e:
        dest.unlink(missing_ok=True)
        raise HTTPException(status_code=500, detail=f"Upload failed: {e}") from e

    ctype = (file.content_type or "").lower()
    ext = Path(safe_name).suffix.lower().lstrip(".")
    is_image = ctype.startswith("image/") or ext in ("png", "jpg", "jpeg", "webp", "gif")
    is_pdf = ctype == "application/pdf" or ext == "pdf"
    is_office = ext in _OFFICE_EXTS
    is_binary = is_image or is_pdf or is_office or (b"\x00" in first_chunk)
    truncated_preview = False
    if is_pdf or ext in ("docx", "xlsx", "pptx"):
        text_preview = await asyncio.to_thread(_extract_document_text, dest, ext, 30_000)
    elif is_binary:
        text_preview = ""
    elif total_bytes <= head_cap:
        text_preview = bytes(head_buf).decode("utf-8", errors="replace")
    else:
        truncated_preview = True
        head_txt = bytes(head_buf).decode("utf-8", errors="replace")
        tail_txt = bytes(tail_buf).decode("utf-8", errors="replace")
        text_preview = (
            f"{head_txt}\n\n"
            f"... [Large file: {total_bytes:,} bytes saved at {dest} — use read_file with start_line/end_line to inspect any section] ...\n\n"
            f"{tail_txt}"
        )
    file_url = f"/api/uploads/{stored_name}"
    return {
        "name": file.filename or safe_name,
        "stored_name": stored_name,
        "ext": ext,
        "path": str(dest),
        "url": file_url,
        "size": total_bytes,
        "binary": is_binary,
        "is_image": is_image,
        "is_pdf": is_pdf,
        "is_office": is_office,
        "truncated_preview": truncated_preview,
        "mime_type": ctype or "application/octet-stream",
        "preview_url": file_url if is_image else "",
        "text": text_preview,
    }


_ACTIVE_UPLOAD_EXTS = {".html", ".htm", ".svg", ".js", ".mjs", ".xml", ".xhtml"}


@app.get("/api/uploads/{fname}/preview")
async def preview_upload(fname: str, _: dict[str, Any] = Depends(auth.require_session)):
    if "/" in fname or "\\" in fname or ".." in fname:
        raise HTTPException(status_code=400, detail="Invalid filename")
    p = (UPLOAD_DIR / fname).resolve()
    if not str(p).startswith(str(UPLOAD_DIR.resolve())) or not p.is_file():
        raise HTTPException(status_code=404, detail="File not found")
    ext = p.suffix.lower().lstrip(".")
    size = p.stat().st_size
    is_image = ext in ("png", "jpg", "jpeg", "webp", "gif")
    is_pdf = ext == "pdf"
    is_office = ext in _OFFICE_EXTS
    with p.open("rb") as fb:
        head = fb.read(4096)
    is_binary = is_image or is_pdf or is_office or (b"\x00" in head)
    content = ""
    if is_pdf or ext in ("docx", "xlsx", "pptx"):
        content = await asyncio.to_thread(_extract_document_text, p, ext, 80_000)
    elif not is_binary:
        with p.open("r", encoding="utf-8", errors="replace") as fh:
            content = fh.read(120_000)
    display_name = re.sub(r"^[0-9a-f]{8}_", "", p.name)
    return {
        "name": display_name,
        "stored_name": p.name,
        "ext": ext,
        "size": size,
        "is_image": is_image,
        "is_pdf": is_pdf,
        "is_office": is_office,
        "binary": is_binary,
        "url": f"/api/uploads/{p.name}",
        "content": content,
    }


@app.get("/api/uploads/{fname}")
async def serve_upload(fname: str, _: dict[str, Any] = Depends(auth.require_session)):
    if "/" in fname or "\\" in fname or ".." in fname:
        raise HTTPException(status_code=400, detail="Invalid filename")
    p = (UPLOAD_DIR / fname).resolve()
    if not str(p).startswith(str(UPLOAD_DIR.resolve())) or not p.is_file():
        raise HTTPException(status_code=404, detail="File not found")
    headers = {"X-Content-Type-Options": "nosniff"}
    suf = p.suffix.lower()
    if suf in _ACTIVE_UPLOAD_EXTS:
        headers["Content-Disposition"] = f'attachment; filename="{p.name}"'
    elif suf == ".pdf":
        headers["Content-Disposition"] = f'inline; filename="{p.name}"'
        headers["X-Frame-Options"] = "SAMEORIGIN"
        headers["Content-Security-Policy"] = "default-src 'self'; frame-ancestors 'self'"
    return FileResponse(p, headers=headers)


# ------------------------------------------------------------------ Conversations, LiveTurn Streaming & Queue
@app.get("/api/conversations")
async def list_conversations(q: str = "", _: dict[str, Any] = Depends(auth.require_session)):
    # M6: the search path runs a LIKE join over the whole messages table —
    # keep it off the event loop so streaming turns don't stall.
    convs = await asyncio.to_thread(db.list_conversations, query=q)
    for c in convs:
        c["running"] = manager.is_running(c["id"])
    return {"conversations": convs}


@app.post("/api/conversations")
async def create_conversation(body: CreateConversationRequest, _: dict[str, Any] = Depends(auth.require_session)):
    ws = body.workspace.strip() or get_default_workspace()
    if not Path(ws).exists():
        raise HTTPException(status_code=400, detail=f"Workspace path does not exist: {ws}")
    conv = db.create_conversation(
        title=body.title.strip() or "New conversation",
        workspace=ws,
        proxy_mode=body.proxy_mode,
        backend=body.backend,
        model=body.model,
        persona_id=body.persona_id,
        lightweight=body.lightweight,
        allow_all_tools=body.allow_all_tools,
        allow_outside_reads=body.allow_outside_reads,
        review_file_edits=body.review_file_edits,
        mcp_servers=body.mcp_servers,
        reasoning_level=body.reasoning_level,
    )
    return {"conversation": conv}


@app.get("/api/conversations/{cid}")
async def get_conversation(
    cid: str,
    limit: int = Query(default=25, ge=0, le=500),
    before: str | None = Query(default=None),
    _: dict[str, Any] = Depends(auth.require_session),
):
    conv = db.get_conversation(cid)
    if not conv:
        raise HTTPException(status_code=404, detail="Conversation not found")
    # M6: message pages deserialize full tool/usage JSON — keep off the loop.
    page = await asyncio.to_thread(functools.partial(db.get_messages_page, cid, limit=limit, before_id=before))
    # v5.2.2: overlay the live in-progress turn onto the streaming message so a
    # page reload mid-turn shows the partial response immediately (parity with
    # the Rust backend's get_conv_handler live_turn_msg_overlay). Without this,
    # reloads showed stale/empty persisted segments — the steps card and tool
    # cards vanished until the next SSE event ("table UI not updating").
    overlay = manager.live_turn_msg_overlay(cid)
    messages = page["messages"]
    if overlay:
        target = None
        for m in reversed(messages):
            if (overlay["assistant_msg_id"] and m.get("id") == overlay["assistant_msg_id"]) or m.get("status") == "streaming":
                target = m
                break
        if target is not None:
            target["content"] = overlay["content"]
            target["thoughts"] = overlay["thoughts"]
            target["tools"] = overlay["tools"]
            target["segments"] = overlay["segments"]
            target["status"] = "streaming"
        else:
            messages.append({
                "id": overlay["assistant_msg_id"] or "a-live",
                "conversation_id": cid,
                "role": "assistant",
                "content": overlay["content"],
                "thoughts": overlay["thoughts"],
                "tools": overlay["tools"],
                "segments": overlay["segments"],
                "usage": {},
                "status": "streaming",
            })
    return {
        "conversation": conv,
        "messages": messages,
        "total_messages": page["total_messages"],
        "has_more": page["has_more"],
        "oldest_id": page["oldest_id"],
        "running": manager.is_running(cid),
        "gen": manager.get_turn_gen(cid),
        "queue": manager.get_queue(cid),
        "artifacts": db.list_artifacts(cid),
        "pending_approvals": manager.list_pending_approvals(cid),
        "resume_note": db.agent_note_get(cid),
    }


@app.get("/api/messages/{mid}/tool/{tool_id}")
async def get_full_tool_output(mid: str, tool_id: str, _: dict[str, Any] = Depends(auth.require_session)):
    tool = db.get_tool_output(mid, tool_id)
    if not tool:
        raise HTTPException(status_code=404, detail="Tool output not found")
    return {"tool": tool}


@app.patch("/api/conversations/{cid}")
async def update_conversation(cid: str, body: UpdateConversationRequest, _: dict[str, Any] = Depends(auth.require_session)):
    if body.workspace is not None and not Path(body.workspace).exists():
        raise HTTPException(status_code=400, detail=f"Workspace path does not exist: {body.workspace}")
    conv = db.update_conversation(cid, **body.model_dump(exclude_none=True))
    if not conv:
        raise HTTPException(status_code=404, detail="Conversation not found")
    return {"conversation": conv}


@app.post("/api/conversations/{cid}/summary")
async def regenerate_conversation_summary(cid: str, _: dict[str, Any] = Depends(auth.require_session)):
    """Force an LLM sidebar-summary refresh for one conversation (bypasses throttling)."""
    if not db.get_conversation(cid):
        raise HTTPException(status_code=404, detail="Conversation not found")
    cfg = load_config_cached()
    up = providers.get_provider_upstream(cfg)
    use_gemini = up.get("type") == "gemini"
    api_key = get_gemini_api_key() if use_gemini else str(up.get("api_key") or "")
    conv = await refresh_conversation_summary(
        cid,
        base_url=str(up.get("base_url") or ""),
        model=str(up.get("model") or ""),
        api_key=api_key,
        use_gemini=use_gemini,
        force=True,
    )
    if not conv:
        raise HTTPException(status_code=404, detail="Conversation not found")
    return {"conversation": conv}


@app.delete("/api/conversations/{cid}")
async def delete_conversation(cid: str, _: dict[str, Any] = Depends(auth.require_session)):
    await manager.close_session(cid)
    if not db.delete_conversation(cid):
        raise HTTPException(status_code=404, detail="Conversation not found")
    return {"ok": True}


@app.get("/api/conversations/{cid}/export")
async def export_conversation(cid: str, _: dict[str, Any] = Depends(auth.require_session)):
    conv = db.get_conversation(cid)
    if not conv:
        raise HTTPException(status_code=404, detail="Conversation not found")
    msgs = await asyncio.to_thread(db.get_messages, cid)
    lines = [f"# {conv['title']}", "", f"- **Workspace:** `{conv['workspace']}`", f"- **Backend:** `{conv.get('backend', 'strata')}`", "", "---", ""]
    for m in msgs:
        lines.append(f"## {'User' if m['role'] == 'user' else 'Assistant'}")
        lines.append("")
        if m.get("thoughts"):
            lines.extend(["<details><summary>Thinking</summary>", "", m["thoughts"], "</details>", ""])
        if m.get("tools"):
            for t in m["tools"]:
                lines.append(f"- Tool `{t.get('name')}` ({t.get('status')}): `{json.dumps(t.get('args') or {})}`")
            lines.append("")
        lines.append(m.get("content") or "")
        lines.append("")
    safe_name = re.sub(r"[^a-zA-Z0-9._-]+", "_", conv["title"]).strip("_") or cid
    return PlainTextResponse(
        "\n".join(lines),
        media_type="text/markdown; charset=utf-8",
        headers={"Content-Disposition": f'attachment; filename="{safe_name}.md"'},
    )


@app.post("/api/conversations/{cid}/fork")
async def fork_conversation(cid: str, body: ForkRequest, _: dict[str, Any] = Depends(auth.require_session)):
    new_conv = db.fork_conversation(cid, up_to_message_id=body.up_to_message_id)
    if not new_conv:
        raise HTTPException(status_code=404, detail="Conversation not found")
    return {"conversation": new_conv, "messages": await asyncio.to_thread(db.get_messages, new_conv["id"])}


@app.post("/api/conversations/{cid}/regenerate")
async def regenerate_prepare(cid: str, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.get_conversation(cid):
        raise HTTPException(status_code=404, detail="Conversation not found")
    await manager.close_session(cid)
    prompt = db.delete_last_turn(cid)
    if not prompt:
        raise HTTPException(status_code=400, detail="No previous turn to regenerate")
    return {"prompt": prompt, "messages": await asyncio.to_thread(db.get_messages, cid)}


@app.get("/api/conversations/{cid}/context-snippet")
async def conversation_context_snippet(
    cid: str,
    max_chars: int = Query(default=8000, ge=500, le=32000),
    _: dict[str, Any] = Depends(auth.require_session),
):
    snippet = await asyncio.to_thread(db.build_conversation_context_snippet, cid, max_chars)
    if not snippet:
        raise HTTPException(status_code=404, detail="Conversation not found")
    return snippet


@app.post("/api/conversations/{cid}/chat")
async def chat_stream(cid: str, body: ChatRequest, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.get_conversation(cid):
        raise HTTPException(status_code=404, detail="Conversation not found")
    prompt_text = body.prompt
    if body.context_conversation_ids:
        seen_ctx: set[str] = set()
        ctx_blocks: list[str] = []
        for ref_cid in body.context_conversation_ids[:5]:
            rc = str(ref_cid or "").strip()
            if not rc or rc == cid or rc in seen_ctx:
                continue
            seen_ctx.add(rc)
            snip = await asyncio.to_thread(db.build_conversation_context_snippet, rc, 6000)
            if snip and snip.get("snippet"):
                ctx_blocks.append(f"[REFERENCED CONVERSATION: {snip['title']}]\n{snip['snippet']}\n[/REFERENCED CONVERSATION]")
        if ctx_blocks:
            prompt_text = "\n\n".join(ctx_blocks) + "\n\n" + prompt_text
    _, queued = manager.start_or_queue(cid, prompt_text, force_compact=body.force_compact)
    if queued:
        return JSONResponse({"queued": True, "queue": manager.get_queue(cid), "gen": manager.get_turn_gen(cid)})
    return StreamingResponse(
        manager.subscribe_turn(cid),
        media_type="text/event-stream",
        headers={"Cache-Control": "no-cache, no-transform", "Connection": "keep-alive", "X-Accel-Buffering": "no"},
    )


@app.get("/api/conversations/{cid}/stream")
async def reconnect_stream(
    cid: str,
    gen: int | None = Query(default=None, ge=0),
    _: dict[str, Any] = Depends(auth.require_session),
):
    if not db.get_conversation(cid):
        raise HTTPException(status_code=404, detail="Conversation not found")
    return StreamingResponse(
        manager.subscribe_turn(cid, gen=gen),
        media_type="text/event-stream",
        headers={"Cache-Control": "no-cache, no-transform", "Connection": "keep-alive", "X-Accel-Buffering": "no"},
    )


@app.get("/api/conversations/{cid}/context")
async def conversation_context(cid: str, _: dict[str, Any] = Depends(auth.require_session)):
    """Live context-window usage for the pill: real SDK counts while a session
    is alive, Strata native context size, then persisted fallbacks."""
    if not db.get_conversation(cid):
        raise HTTPException(status_code=404, detail="Conversation not found")
    return await manager.context_usage(cid)


@app.delete("/api/conversations/{cid}/queue")
async def clear_queue(cid: str, _: dict[str, Any] = Depends(auth.require_session)):
    manager.clear_queue(cid)
    return {"ok": True}


@app.post("/api/conversations/{cid}/cancel")
async def cancel_chat(cid: str, _: dict[str, Any] = Depends(auth.require_session)):
    return {"ok": True, "cancelled": await manager.cancel_turn(cid)}


class AgentNoteRequest(BaseModel):
    note: str = Field(..., max_length=64_000)


@app.get("/api/conversations/{cid}/resume-note")
async def get_resume_note(cid: str, _: dict[str, Any] = Depends(auth.require_session)):
    """Durable per-conversation scratchpad for the agent (survives restarts)."""
    return {"note": db.agent_note_get(cid)}


@app.put("/api/conversations/{cid}/resume-note")
async def set_resume_note(cid: str, body: AgentNoteRequest, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.get_conversation(cid):
        raise HTTPException(status_code=404, detail="Conversation not found")
    saved = db.agent_note_set(cid, body.note)
    return {"ok": True, "note": saved}


@app.delete("/api/conversations/{cid}/resume-note")
async def delete_resume_note(cid: str, _: dict[str, Any] = Depends(auth.require_session)):
    return {"ok": True, "deleted": db.agent_note_delete(cid)}


# ------------------------------------------------------------------ Parallel Subagents
@app.get("/api/subagents/settings")
async def get_subagent_settings(_: dict[str, Any] = Depends(auth.require_session)):
    return {
        "enabled": manager.subagents_enabled(),
        "max_parallel": manager.subagent_max_parallel(),
        "active": db.subagent_active_count(),
        "native_enabled": manager.native_subagents_enabled(),
        "orchestrator_only": manager.orchestrator_only_enabled(),
    }


@app.put("/api/subagents/settings")
async def put_subagent_settings(body: SubagentSettingsRequest, _: dict[str, Any] = Depends(auth.require_session)):
    prev_native = manager.native_subagents_enabled()
    prev_orch = manager.orchestrator_only_enabled()
    if body.enabled is not None:
        db.set_setting("subagents_enabled", bool(body.enabled))
    if body.max_parallel is not None:
        db.set_setting("subagents_max_parallel", max(0, min(8, int(body.max_parallel))))
    if body.native_enabled is not None:
        db.set_setting("native_subagents_enabled", bool(body.native_enabled))
    if body.orchestrator_only is not None:
        db.set_setting("subagents_orchestrator_only", bool(body.orchestrator_only))
    invalidate_sessions = (
        manager.native_subagents_enabled() != prev_native
        or manager.orchestrator_only_enabled() != prev_orch
    )
    if invalidate_sessions:
        await manager.close_idle_sessions()
    return {
        "ok": True,
        "enabled": manager.subagents_enabled(),
        "max_parallel": manager.subagent_max_parallel(),
        "active": db.subagent_active_count(),
        "native_enabled": manager.native_subagents_enabled(),
        "orchestrator_only": manager.orchestrator_only_enabled(),
    }


@app.get("/api/subagents")
async def list_subagent_runs(parent: str = "", batch: str = "", _: dict[str, Any] = Depends(auth.require_session)):
    return {"runs": db.subagent_runs_list(parent or None, limit=200 if batch else 50, batch_id=batch)}


@app.post("/api/conversations/{cid}/subagents")
async def launch_subagent(cid: str, body: SubagentRequest, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.get_conversation(cid):
        raise HTTPException(status_code=404, detail="Conversation not found")
    try:
        run = await manager.launch_subagent(
            cid,
            body.prompt,
            title=body.title,
            role=body.role,
            model=body.model,
            workspace=body.workspace,
            read_only=body.read_only,
            notify_parent=body.notify_parent,
        )
    except RuntimeError as e:
        raise HTTPException(status_code=409, detail=str(e))
    return {"ok": True, "run": run}


@app.post("/api/conversations/{cid}/subagents/batch")
async def launch_subagent_batch(cid: str, body: SubagentBatchRequest, _: dict[str, Any] = Depends(auth.require_session)):
    """Fan out a checklist of scoped tasks as one parallel batch (orchestrator)."""
    if not db.get_conversation(cid):
        raise HTTPException(status_code=404, detail="Conversation not found")
    try:
        runs = await manager.launch_subagent_batch(cid, [t.model_dump() for t in body.tasks])
    except RuntimeError as e:
        raise HTTPException(status_code=409, detail=str(e))
    batch_id = runs[0].get("batch_id", "") if runs else ""
    return {"ok": True, "batch_id": batch_id, "runs": runs, "stats": db.subagent_batch_stats(batch_id) if batch_id else {}}


@app.get("/api/subagents/batches")
async def list_subagent_batches(parent: str = "", _: dict[str, Any] = Depends(auth.require_session)):
    return {"batches": db.subagent_batches_list(parent or None)}


@app.get("/api/subagents/batches/{batch_id}")
async def get_subagent_batch(batch_id: str, _: dict[str, Any] = Depends(auth.require_session)):
    stats = db.subagent_batch_stats(batch_id)
    if not stats["total"]:
        raise HTTPException(status_code=404, detail="Batch not found")
    return {"stats": stats, "runs": db.subagent_runs_list(batch_id=batch_id, limit=200)}


@app.get("/api/subagents/{rid}")
async def get_subagent_run(rid: str, _: dict[str, Any] = Depends(auth.require_session)):
    run = db.subagent_run_get(rid)
    if not run:
        raise HTTPException(status_code=404, detail="Subagent run not found")
    return {"run": run, "messages": db.subagent_run_messages(rid)}


@app.post("/api/subagents/{rid}/steer")
async def steer_subagent(rid: str, body: SubagentSteerRequest, _: dict[str, Any] = Depends(auth.require_session)):
    """Send a follow-up instruction to a running subagent (coordinator->worker)."""
    try:
        run = await manager.steer_subagent(rid, body.text)
    except RuntimeError as e:
        raise HTTPException(status_code=409, detail=str(e))
    return {"ok": True, "run": run, "messages": db.subagent_run_messages(rid)}


@app.post("/api/subagents/{rid}/retry")
async def retry_subagent(rid: str, _: dict[str, Any] = Depends(auth.require_session)):
    """Re-run a failed/cancelled subagent with its original prompt."""
    try:
        run = await manager.retry_subagent(rid)
    except RuntimeError as e:
        raise HTTPException(status_code=409, detail=str(e))
    return {"ok": True, "run": run}


@app.post("/api/subagents/{rid}/cancel")
async def cancel_subagent(rid: str, _: dict[str, Any] = Depends(auth.require_session)):
    run = db.subagent_run_get(rid)
    if not run:
        raise HTTPException(status_code=404, detail="Subagent run not found")
    if run["status"] == "running":
        await manager.close_session(run.get("child_conversation_id") or "")
        db.subagent_run_update(rid, status="cancelled", error="Cancelled by user")
        manager._maybe_notify_batch_finish(rid)
    return {"ok": True, "run": db.subagent_run_get(rid)}


@app.post("/api/subagents/batches/{batch_id}/cancel")
async def cancel_subagent_batch(batch_id: str, _: dict[str, Any] = Depends(auth.require_session)):
    stats = db.subagent_batch_stats(batch_id)
    if not stats["total"]:
        raise HTTPException(status_code=404, detail="Batch not found")
    cancelled = await manager.cancel_subagent_batch(batch_id)
    return {"ok": True, "cancelled": cancelled, "stats": db.subagent_batch_stats(batch_id)}


@app.post("/api/subagents/batches/{batch_id}/retry-failed")
async def retry_failed_subagent_batch(batch_id: str, _: dict[str, Any] = Depends(auth.require_session)):
    stats = db.subagent_batch_stats(batch_id)
    if not stats["total"]:
        raise HTTPException(status_code=404, detail="Batch not found")
    try:
        runs = await manager.retry_failed_batch(batch_id)
    except RuntimeError as e:
        raise HTTPException(status_code=409, detail=str(e))
    return {"ok": True, "runs": runs, "stats": db.subagent_batch_stats(batch_id)}


# ----------------------------------------------------------------- workflows
# Deterministic multi-step plans (1..n agents): each step runs directly in a
# conversation or as a subagent; levels run in order, {{prev}} carries data.

MAX_WORKFLOW_LEVELS = 16


class WorkflowStep(BaseModel):
    title: str = Field(default="", max_length=120)
    prompt: str = Field(..., min_length=1, max_length=16_000)
    level: int = Field(default=0, ge=0, le=MAX_WORKFLOW_LEVELS)
    depends_on: list[int] = Field(default_factory=list)
    conversation: str = Field(default="self", max_length=64)
    role: str = Field(default="", max_length=60)
    model: str = Field(default="", max_length=120)
    workspace: str = Field(default="", max_length=300)
    read_only: bool = False
    use_subagent: bool = False
    exec: str = Field(default="auto", pattern="^(auto|subagent|direct)$")
    on_error: str = Field(default="stop", pattern="^(stop|continue)$")
    max_retries: int = Field(default=0, ge=0, le=3)


class WorkflowRequest(BaseModel):
    title: str = Field(default="", max_length=120)
    steps: list[WorkflowStep] = Field(..., min_length=1, max_length=16)


class WorkflowSteerRequest(BaseModel):
    text: str = Field(..., min_length=1, max_length=8_000)


@app.post("/api/conversations/{cid}/workflows")
async def start_workflow(cid: str, body: WorkflowRequest, _: dict[str, Any] = Depends(auth.require_session)):
    """Launch a deterministic workflow (1..n agents) bound to this conversation."""
    if not db.get_conversation(cid):
        raise HTTPException(status_code=404, detail="Conversation not found")
    try:
        out = await manager.start_workflow(
            cid,
            [s.model_dump() for s in body.steps],
            title=body.title,
        )
    except ValueError as e:  # WorkflowSpecError
        raise HTTPException(status_code=422, detail=str(e))
    except RuntimeError as e:
        raise HTTPException(status_code=409, detail=str(e))
    return {"ok": True, **out, "stats": db.workflow_stats(out["workflow"]["id"])}


@app.get("/api/workflows")
async def list_workflows(parent: str = "", status: str = "", _: dict[str, Any] = Depends(auth.require_session)):
    return {"workflows": db.workflows_list(parent or None, limit=100, status=status)}


@app.get("/api/workflows/{wid}")
async def get_workflow(wid: str, _: dict[str, Any] = Depends(auth.require_session)):
    wf = db.workflow_get(wid)
    if not wf:
        raise HTTPException(status_code=404, detail="Workflow not found")
    return {"workflow": wf, "steps": db.workflow_steps_list(wid), "stats": db.workflow_stats(wid)}


@app.post("/api/workflows/{wid}/steps/{step_no}/steer")
async def steer_workflow_step(wid: str, step_no: int, body: WorkflowSteerRequest, _: dict[str, Any] = Depends(auth.require_session)):
    try:
        step = await manager.steer_workflow_step(wid, step_no, body.text)
    except RuntimeError as e:
        raise HTTPException(status_code=409, detail=str(e))
    return {"ok": True, "step": step}


@app.post("/api/workflows/{wid}/steps/{step_no}/retry")
async def retry_workflow_step(wid: str, step_no: int, _: dict[str, Any] = Depends(auth.require_session)):
    try:
        step = await manager.retry_workflow_step(wid, step_no)
    except RuntimeError as e:
        raise HTTPException(status_code=409, detail=str(e))
    return {"ok": True, "step": step}


@app.post("/api/workflows/{wid}/cancel")
async def cancel_workflow(wid: str, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.workflow_get(wid):
        raise HTTPException(status_code=404, detail="Workflow not found")
    out = await manager.cancel_workflow(wid)
    return {"ok": True, **out}


@app.delete("/api/workflows/{wid}")
async def delete_workflow(wid: str, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.workflow_delete(wid):
        raise HTTPException(status_code=404, detail="Workflow not found")
    return {"ok": True}


# ------------------------------------------------------------ workflow templates
# Saved step plans that can be re-launched on demand or scheduled on a cron.

@app.get("/api/workflow-templates")
async def list_workflow_templates(_: dict[str, Any] = Depends(auth.require_session)):
    return {"templates": db.wf_templates_list()}


@app.post("/api/workflow-templates")
async def create_workflow_template(body: WorkflowTemplateCreateRequest, _: dict[str, Any] = Depends(auth.require_session)):
    try:
        from . import workflows as wf_mod

        normalized = wf_mod.normalize_spec([s.model_dump() for s in body.steps])
    except ValueError as e:  # WorkflowSpecError
        raise HTTPException(status_code=422, detail=str(e))
    tpl = db.wf_template_create(name=body.name, steps=normalized)
    return {"ok": True, "template": tpl}


@app.get("/api/workflow-templates/{tid}")
async def get_workflow_template(tid: str, _: dict[str, Any] = Depends(auth.require_session)):
    tpl = db.wf_template_get(tid)
    if not tpl:
        raise HTTPException(status_code=404, detail="Template not found")
    return {"template": tpl}


@app.patch("/api/workflow-templates/{tid}")
async def update_workflow_template(tid: str, body: WorkflowTemplateUpdateRequest, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.wf_template_get(tid):
        raise HTTPException(status_code=404, detail="Template not found")
    fields = body.model_dump(exclude_none=True)
    if "steps" in fields:
        try:
            from . import workflows as wf_mod

            fields["steps"] = wf_mod.normalize_spec(fields["steps"])
        except ValueError as e:
            raise HTTPException(status_code=422, detail=str(e))
    tpl = db.wf_template_update(tid, **fields)
    return {"ok": True, "template": tpl}


@app.delete("/api/workflow-templates/{tid}")
async def delete_workflow_template(tid: str, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.wf_template_delete(tid):
        raise HTTPException(status_code=404, detail="Template not found")
    return {"ok": True}


class WorkflowLaunchRequest(BaseModel):
    conversation_id: str = Field(..., min_length=1, max_length=64)


@app.post("/api/workflow-templates/{tid}/launch")
async def launch_workflow_template(tid: str, body: WorkflowLaunchRequest, _: dict[str, Any] = Depends(auth.require_session)):
    """Launch a fresh workflow from a saved template in a conversation."""
    if not db.get_conversation(body.conversation_id):
        raise HTTPException(status_code=404, detail="Conversation not found")
    if not db.wf_template_get(tid):
        raise HTTPException(status_code=404, detail="Template not found")
    try:
        out = await manager.launch_workflow_template(tid, body.conversation_id)
    except RuntimeError as e:
        raise HTTPException(status_code=409, detail=str(e))
    return {"ok": True, **out, "stats": db.workflow_stats(out["workflow"]["id"])}


@app.post("/api/subagents/{rid}/synthesize")
async def synthesize_subagent(rid: str, _: dict[str, Any] = Depends(auth.require_session)):
    """Queue a completed subagent's findings into its parent conversation."""
    run = db.subagent_run_get(rid)
    if not run:
        raise HTTPException(status_code=404, detail="Subagent run not found")
    parent_cid = run.get("parent_conversation_id") or ""
    if not parent_cid or not db.get_conversation(parent_cid):
        raise HTTPException(status_code=404, detail="Parent conversation not found")
    body_text = (run.get("result") or run.get("error") or "").strip()
    if not body_text:
        raise HTTPException(status_code=409, detail="Subagent has no result yet")
    prompt = f"[Subagent result — {run.get('title') or rid}]\n\n{body_text[:12000]}"
    _, queued = manager.start_or_queue(parent_cid, prompt)
    return {"ok": True, "parent_conversation_id": parent_cid, "queued": queued}


@app.get("/api/conversations/{cid}/approvals")
async def list_pending_approvals_endpoint(cid: str, _: dict[str, Any] = Depends(auth.require_session)):
    return {
        "pending": manager.list_pending_approvals(cid),
        "running": manager.is_running(cid),
    }


@app.post("/api/approvals/{approval_id}")
async def decide_approval(approval_id: str, body: ApprovalDecisionRequest, _: dict[str, Any] = Depends(auth.require_session)):
    if not manager.resolve_approval(approval_id, body.allow):
        raise HTTPException(status_code=404, detail="Approval request not found or already resolved")
    return {"ok": True, "approved": body.allow}


# ------------------------------------------------------------------ WebSocket PTY Terminal + One-shot Runner
@app.websocket("/api/terminal/ws")
async def terminal_ws(ws: WebSocket, cwd: str = ""):
    token = ws.cookies.get(auth.SESSION_COOKIE_NAME)
    if not auth.verify_session_token(token):
        await ws.close(code=4401)
        return
    await ws.accept()
    default_ws = get_default_workspace()
    workdir = cwd if (cwd and Path(cwd).is_dir()) else (default_ws if Path(default_ws).is_dir() else "/")
    master_fd, slave_fd = pty.openpty()

    def _preexec() -> None:
        os.setsid()
        fcntl.ioctl(slave_fd, termios.TIOCSCTTY, 0)

    if host_exec_available():
        host_user = get_host_user()
        inner = f"cd {shlex.quote(workdir)} 2>/dev/null || cd {shlex.quote(default_ws)}; exec /bin/bash -i"
        if host_user:
            pty_cmd = [
                "nsenter", "--target", "1", "--mount", "--uts", "--ipc", "--net", "--pid",
                "--", "su", "-s", "/bin/bash", host_user, "-c", inner,
            ]
        else:
            pty_cmd = [
                "nsenter", "--target", "1", "--mount", "--uts", "--ipc", "--net", "--pid",
                "--", "/bin/bash", "-c", inner,
            ]
    else:
        pty_cmd = ["/bin/bash", "-i"]

    proc = await asyncio.create_subprocess_exec(
        *pty_cmd,
        stdin=slave_fd,
        stdout=slave_fd,
        stderr=slave_fd,
        cwd=workdir,
        env={**os.environ, "TERM": "xterm-256color"},
        preexec_fn=_preexec,
    )
    os.close(slave_fd)

    loop = asyncio.get_running_loop()
    read_q: asyncio.Queue[bytes | None] = asyncio.Queue()

    def _on_pty_read() -> None:
        try:
            data = os.read(master_fd, 4096)
            if data:
                read_q.put_nowait(data)
            else:
                read_q.put_nowait(None)
        except OSError:
            read_q.put_nowait(None)

    loop.add_reader(master_fd, _on_pty_read)

    async def _pty_to_ws() -> None:
        while True:
            chunk = await read_q.get()
            if chunk is None:
                break
            await ws.send_text(chunk.decode("utf-8", errors="replace"))
        try:
            await ws.close()
        except Exception:
            pass

    pump = asyncio.create_task(_pty_to_ws())
    try:
        while True:
            msg = await ws.receive_text()
            if msg.startswith("{") and '"resize"' in msg:
                try:
                    obj = json.loads(msg)
                    if obj.get("type") == "resize":
                        cols = max(20, min(300, int(obj.get("cols", 80))))
                        rows = max(5, min(120, int(obj.get("rows", 24))))
                        fcntl.ioctl(master_fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
                        continue
                except Exception:
                    pass
            os.write(master_fd, msg.encode("utf-8"))
    except WebSocketDisconnect:
        pass
    finally:
        loop.remove_reader(master_fd)
        pump.cancel()
        try:
            os.close(master_fd)
        except OSError:
            pass
        if proc.returncode is None:
            try:
                os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
            except Exception:
                proc.terminate()
            try:
                await asyncio.wait_for(proc.wait(), timeout=2.0)
            except asyncio.TimeoutError:
                proc.kill()


@app.post("/api/terminal/run")
async def run_terminal_command(body: ShellRequest, _: dict[str, Any] = Depends(auth.require_session)):
    manager.touch_activity()
    default_ws = get_default_workspace()
    cwd = body.cwd or default_ws
    if host_exec_available():
        import shlex
        inner = f"cd {shlex.quote(cwd)} 2>/dev/null || cd {shlex.quote(default_ws)}; {body.command}"
        host_user = get_host_user()
        if host_user:
            cmd_args = ["nsenter", "--target", "1", "--mount", "--uts", "--ipc", "--net", "--pid", "--", "su", "-s", "/bin/bash", host_user, "-c", inner]
        else:
            cmd_args = ["nsenter", "--target", "1", "--mount", "--uts", "--ipc", "--net", "--pid", "--", "/bin/bash", "-c", inner]
        proc = await asyncio.create_subprocess_exec(
            *cmd_args,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
        )
    else:
        run_cwd = cwd if Path(cwd).is_dir() else (default_ws if Path(default_ws).is_dir() else "/")
        proc = await asyncio.create_subprocess_shell(
            body.command, cwd=run_cwd, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
            env=dict(os.environ),
        )
    try:
        stdout_b, stderr_b = await asyncio.wait_for(proc.communicate(), timeout=body.timeout)
    except asyncio.TimeoutError:
        proc.kill()
        await proc.communicate()
        return {"exit_code": 124, "stdout": "", "stderr": f"Command timed out after {body.timeout}s", "cwd": cwd}
    return {
        "exit_code": proc.returncode,
        "stdout": stdout_b.decode("utf-8", errors="replace")[:50000],
        "stderr": stderr_b.decode("utf-8", errors="replace")[:50000],
        "cwd": cwd,
    }


# ------------------------------------------------------------------ Docker Quick-Panel
@app.get("/api/docker/containers")
async def list_docker_containers(_: dict[str, Any] = Depends(auth.require_session)):
    proc = await asyncio.create_subprocess_exec(
        "docker", "ps", "-a", "--format", "{{json .}}",
        stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
    )
    out, err = await proc.communicate()
    if proc.returncode != 0:
        raise HTTPException(status_code=500, detail=err.decode("utf-8", errors="replace"))
    containers: list[dict[str, Any]] = []
    for ln in out.decode("utf-8", errors="replace").splitlines():
        if not ln.strip():
            continue
        try:
            obj = json.loads(ln)
            containers.append({
                "name": obj.get("Names", ""),
                "image": obj.get("Image", ""),
                "state": obj.get("State", ""),
                "status": obj.get("Status", ""),
                "ports": obj.get("Ports", ""),
            })
        except ValueError:
            continue
    containers.sort(key=lambda c: (c["state"] != "running", c["name"].lower()))
    return {"containers": containers}


@app.post("/api/docker/containers/{name}/restart")
async def restart_docker_container(name: str, _: dict[str, Any] = Depends(auth.require_session)):
    if not re.fullmatch(r"[a-zA-Z0-9._-]+", name):
        raise HTTPException(status_code=400, detail="Invalid container name")
    if name == "agy-local-web":
        raise HTTPException(status_code=400, detail="Cannot restart agy-local-web from itself")
    proc = await asyncio.create_subprocess_exec(
        "docker", "restart", name, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE
    )
    _, err = await proc.communicate()
    if proc.returncode != 0:
        raise HTTPException(status_code=500, detail=err.decode("utf-8", errors="replace"))
    return {"ok": True, "restarted": name}


# ------------------------------------------------------------------ Files, Git Diff, Live Logs
@app.get("/api/files")
async def list_files(path: str = "", _: dict[str, Any] = Depends(auth.require_session)):
    p = Path(path or get_default_workspace())
    if not p.exists() or not p.is_dir():
        raise HTTPException(status_code=400, detail=f"Not a directory: {path}")
    entries: list[dict[str, Any]] = []
    try:
        for child in sorted(p.iterdir(), key=lambda x: (not x.is_dir(), x.name.lower()))[:200]:
            try:
                size = child.stat().st_size if child.is_file() else None
            except OSError:
                size = None
            entries.append({"name": child.name, "path": str(child), "is_dir": child.is_dir(), "size": size})
    except PermissionError:
        raise HTTPException(status_code=403, detail="Permission denied")
    return {"path": str(p), "parent": str(p.parent), "entries": entries}


@app.get("/api/files/read")
async def read_file_preview(
    path: str = Query(...),
    offset_line: int = Query(default=1, ge=1),
    limit_lines: int = Query(default=400, ge=1, le=5000),
    _: dict[str, Any] = Depends(auth.require_session),
):
    p = Path(path)
    if not p.exists() or not p.is_file():
        raise HTTPException(status_code=404, detail=f"File not found: {path}")
    size = p.stat().st_size
    with p.open("rb") as fb:
        head = fb.read(4096)
    if b"\x00" in head:
        return {
            "path": str(p),
            "size": size,
            "binary": True,
            "truncated": False,
            "content": "",
            "offset_line": 1,
            "end_line": 0,
            "total_lines": 0,
            "is_chunked": False,
            "has_more": False,
        }

    def _read_window() -> dict[str, Any]:
        start = offset_line
        end = offset_line + limit_lines - 1
        lines: list[str] = []
        total_lines = 0
        byte_budget = 200_000
        used_bytes = 0
        hit_byte_budget = False
        with p.open("r", encoding="utf-8", errors="replace") as fh:
            for idx, ln in enumerate(fh, start=1):
                total_lines = idx
                if idx < start:
                    continue
                if idx <= end and not hit_byte_budget:
                    if used_bytes + len(ln) > byte_budget:
                        if not lines:
                            lines.append(ln[:byte_budget])
                        hit_byte_budget = True
                        continue
                    lines.append(ln)
                    used_bytes += len(ln)
        actual_end = start + len(lines) - 1 if lines else min(start - 1, total_lines)
        has_more = actual_end < total_lines or hit_byte_budget
        is_chunked = start > 1 or has_more
        return {
            "path": str(p),
            "size": size,
            "binary": False,
            "truncated": has_more,
            "content": "".join(lines),
            "offset_line": start,
            "end_line": actual_end,
            "total_lines": total_lines,
            "is_chunked": is_chunked,
            "has_more": has_more,
        }

    return await asyncio.to_thread(_read_window)


@app.put("/api/files/write")
async def write_file_content(body: FileWriteRequest, _: dict[str, Any] = Depends(auth.require_session)):
    p = Path(body.path)
    if not p.parent.exists():
        raise HTTPException(status_code=400, detail=f"Parent directory does not exist: {p.parent}")
    mode = p.stat().st_mode & 0o777 if p.exists() else 0o644
    tmp = p.parent / f".{p.name}.{uuid.uuid4().hex[:6]}.tmp"
    try:
        tmp.write_text(body.content, encoding="utf-8")
        os.chmod(tmp, mode)
        os.replace(tmp, p)
    except Exception as e:
        tmp.unlink(missing_ok=True)
        raise HTTPException(status_code=500, detail=str(e))
    return {"ok": True, "path": str(p), "size": p.stat().st_size}


# ------------------------------------------------------------------ Homelab Ops, Fail2Ban, Scheduled Jobs, Backup
@app.get("/api/ops/summary")
async def ops_summary(_: dict[str, Any] = Depends(auth.require_session)):
    load1, load5, load15 = os.getloadavg()
    mem_total_kb = mem_avail_kb = 0
    try:
        for ln in Path("/proc/meminfo").read_text().splitlines():
            if ln.startswith("MemTotal:"):
                mem_total_kb = int(ln.split()[1])
            elif ln.startswith("MemAvailable:"):
                mem_avail_kb = int(ln.split()[1])
    except Exception:
        pass
    disks = []
    for mp in get_disk_paths():
        if Path(mp).exists():
            du = shutil.disk_usage(mp)
            disks.append({
                "path": mp,
                "used_gb": round(du.used / (1024**3), 1),
                "total_gb": round(du.total / (1024**3), 1),
                "pct": round((du.used / du.total) * 100, 1) if du.total else 0,
            })

    jails: list[dict[str, Any]] = []
    if Path("/var/run/fail2ban/fail2ban.sock").exists():
        try:
            p = await asyncio.create_subprocess_exec(
                "fail2ban-client", "status", stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE
            )
            out, _ = await p.communicate()
            m = re.search(r"Jail list:\s*(.+)", out.decode("utf-8", errors="replace"))
            jail_names = [j.strip() for j in m.group(1).split(",") if j.strip()] if m else []
            for jn in jail_names:
                pj = await asyncio.create_subprocess_exec(
                    "fail2ban-client", "status", jn, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE
                )
                jout, _ = await pj.communicate()
                txt = jout.decode("utf-8", errors="replace")
                bm = re.search(r"Banned IP list:\s*(.*)", txt)
                ips = [ip for ip in (bm.group(1).strip().split() if bm else []) if ip]
                jails.append({"name": jn, "banned_count": len(ips), "banned_ips": ips})
        except Exception:
            pass

    scripts = []
    scripts_dir = get_scripts_dir()
    if scripts_dir:
        for sname, label, log_src in (
            ("server_audit.sh", "Server Audit", "file:audit.log"),
            ("weekly-library-scan.sh", "Library Scan", "file:weekly.log"),
        ):
            if (scripts_dir / sname).exists():
                scripts.append({"script": sname, "label": label, "log_source": log_src})

    return {
        "load": [round(load1, 2), round(load5, 2), round(load15, 2)],
        "ram": {
            "used_gb": round((mem_total_kb - mem_avail_kb) / (1024**2), 1) if mem_total_kb else 0,
            "total_gb": round(mem_total_kb / (1024**2), 1) if mem_total_kb else 0,
        },
        "disks": disks,
        "fail2ban": jails,
        "scripts": scripts,
    }


@app.post("/api/ops/fail2ban/unban")
async def fail2ban_unban(body: Fail2BanUnbanRequest, _: dict[str, Any] = Depends(auth.require_session)):
    if not re.fullmatch(r"[a-zA-Z0-9_-]+", body.jail) or not re.fullmatch(r"[0-9a-fA-F.:]+", body.ip):
        raise HTTPException(status_code=400, detail="Invalid jail or IP")
    p = await asyncio.create_subprocess_exec(
        "fail2ban-client", "set", body.jail, "unbanip", body.ip,
        stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
    )
    out, err = await p.communicate()
    if p.returncode != 0:
        raise HTTPException(status_code=500, detail=err.decode("utf-8", errors="replace") or out.decode("utf-8", errors="replace"))
    return {"ok": True, "jail": body.jail, "unbanned": body.ip}


@app.post("/api/ops/run-script")
async def run_homelab_script(body: RunScriptRequest, _: dict[str, Any] = Depends(auth.require_session)):
    allowed = {"server_audit.sh", "weekly-library-scan.sh"}
    if body.script not in allowed:
        raise HTTPException(status_code=400, detail="Script not allowed")
    scripts_dir = get_scripts_dir()
    if not scripts_dir:
        raise HTTPException(status_code=404, detail="Scripts directory not configured")
    path = scripts_dir / body.script
    if not path.exists():
        raise HTTPException(status_code=404, detail="Script not found")
    await asyncio.create_subprocess_exec(
        "/bin/bash", str(path),
        stdout=asyncio.subprocess.DEVNULL,
        stderr=asyncio.subprocess.DEVNULL,
        start_new_session=True,
    )
    return {"ok": True, "started": body.script}


_SELF_UPDATE_LOCK = asyncio.Lock()


def _host_su_argv(command: str) -> list[str]:
    """Build the nsenter+su argv that runs `command` on the real host."""
    host_user = get_host_user()
    if host_user:
        return ["nsenter", "--target", "1", "--mount", "--uts", "--ipc", "--net", "--pid", "--",
                "su", "-s", "/bin/bash", host_user, "-c", command]
    return ["nsenter", "--target", "1", "--mount", "--uts", "--ipc", "--net", "--pid", "--",
            "/bin/bash", "-c", command]


@app.post("/api/ops/self-update")
async def self_update(_: dict[str, Any] = Depends(auth.require_session)):
    """Rebuild and restart this container from /home/matt/agy-local-web.

    The helper script waits until no agent turns are running before
    rebuilding, so the triggering turn (and any trailing work it queued)
    finishes first. When host-exec is available the script is launched via
    nsenter on the HOST so it survives the container restart it causes;
    otherwise it runs detached inside the container (best-effort).
    """
    if _SELF_UPDATE_LOCK.locked():
        return {"ok": False, "started": False, "detail": "Self-update already in progress"}
    async with _SELF_UPDATE_LOCK:
        script_candidates = [
            "/home/matt/agy-local-web/scripts/self_update.sh",  # host path (nsenter)
            "/opt/agy-local-web/scripts/self_update.sh",         # in-container path
        ]
        path = next((p for p in script_candidates if Path(p).exists()), None)
        if not path:
            raise HTTPException(status_code=404, detail="self_update.sh not found")
        if host_exec_available():
            cmd = f"bash {path} >> /var/log/mcp-agents/self-update.log 2>&1"
            argv = _host_su_argv(cmd)
        else:
            argv = ["/bin/bash", path]
        try:
            proc = await asyncio.create_subprocess_exec(
                *argv,
                stdout=asyncio.subprocess.DEVNULL,
                stderr=asyncio.subprocess.DEVNULL,
                start_new_session=True,
            )
        except Exception as e:  # noqa: BLE001
            raise HTTPException(status_code=500, detail=f"Failed to launch self-update: {e}") from e
        return {"ok": True, "started": True, "pid": getattr(proc, "pid", None)}


@app.get("/api/schedules")
async def get_schedules(_: dict[str, Any] = Depends(auth.require_session)):
    return {"schedules": db.list_schedules()}


# ------------------------------------------------------------------ Automations Hub
@app.get("/api/automations")
async def get_automations(limit: int = Query(default=100, ge=1, le=500), _: dict[str, Any] = Depends(auth.require_session)):
    schedules = await asyncio.to_thread(db.list_schedules)
    runs = await asyncio.to_thread(db.list_schedule_runs, None, limit)
    runs_by_sched: dict[str, list[dict[str, Any]]] = {}
    for r in runs:
        runs_by_sched.setdefault(r["schedule_id"], []).append(r)
    enriched: list[dict[str, Any]] = []
    for s in schedules:
        s_runs = runs_by_sched.get(s["id"], [])
        item = dict(s)
        item["runs"] = s_runs
        item["run_count"] = len(s_runs)
        enriched.append(item)
    return {
        "schedules": enriched,
        "runs": runs,
        "summary": {
            "total_schedules": len(schedules),
            "enabled_schedules": sum(1 for s in schedules if s.get("enabled")),
            "total_runs": len(runs),
            "running_runs": sum(1 for r in runs if r.get("status") == "running"),
        },
    }


@app.get("/api/automations/runs")
async def get_automation_runs(
    schedule_id: str | None = Query(default=None),
    limit: int = Query(default=100, ge=1, le=500),
    _: dict[str, Any] = Depends(auth.require_session),
):
    runs = await asyncio.to_thread(db.list_schedule_runs, schedule_id, limit)
    return {"runs": runs}


# ------------------------------------------------------------------ Auto Resume Settings
@app.get("/api/settings/auto-resume")
async def get_auto_resume_setting(_: dict[str, Any] = Depends(auth.require_session)):
    return {"enabled": bool(db.get_setting("auto_resume_enabled", True))}


@app.patch("/api/settings/auto-resume")
async def set_auto_resume_setting(body: AutoResumeSettingRequest, _: dict[str, Any] = Depends(auth.require_session)):
    db.set_setting("auto_resume_enabled", bool(body.enabled))
    return {"ok": True, "enabled": bool(body.enabled)}


# ------------------------------------------------------------------ Shared Skills (Global across all projects)
@app.get("/api/skills")
async def list_shared_skills(_: dict[str, Any] = Depends(auth.require_session)):
    items = await asyncio.to_thread(skills.list_skills)
    return {
        "directory": str(skills.get_shared_skills_dir()),
        "skills": items,
    }


@app.post("/api/skills")
async def upsert_shared_skill(body: SkillUpsertRequest, _: dict[str, Any] = Depends(auth.require_session)):
    try:
        item = await asyncio.to_thread(
            skills.save_skill,
            body.name,
            description=body.description,
            content=body.content,
            enabled=body.enabled,
        )
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))
    return {"skill": item}


@app.patch("/api/skills/{name}")
async def patch_shared_skill(name: str, body: SkillToggleRequest, _: dict[str, Any] = Depends(auth.require_session)):
    existing = await asyncio.to_thread(skills.get_skill, name)
    if not existing:
        raise HTTPException(status_code=404, detail="Skill not found")
    if body.description is not None or body.content is not None:
        item = await asyncio.to_thread(
            skills.save_skill,
            existing["name"],
            description=body.description if body.description is not None else existing["description"],
            content=body.content if body.content is not None else existing["content"],
            enabled=body.enabled if body.enabled is not None else existing["enabled"],
        )
    elif body.enabled is not None:
        item = await asyncio.to_thread(skills.set_skill_enabled, existing["name"], body.enabled)
    else:
        item = existing
    return {"skill": item}


@app.delete("/api/skills/{name}")
async def delete_shared_skill(name: str, _: dict[str, Any] = Depends(auth.require_session)):
    if not await asyncio.to_thread(skills.delete_skill, name):
        raise HTTPException(status_code=404, detail="Skill not found")
    return {"ok": True}


@app.post("/api/schedules")
async def create_schedule(body: ScheduleCreateRequest, _: dict[str, Any] = Depends(auth.require_session)):
    try:
        nxt = _compute_next_run(body.cron_expr)
    except Exception as e:
        raise HTTPException(status_code=400, detail=f"Invalid cron expression: {e}")
    if not body.prompt and not body.steps:
        raise HTTPException(status_code=422, detail="A schedule needs either a prompt or workflow steps")
    sched = db.create_schedule(
        name=body.name, cron_expr=body.cron_expr, prompt=body.prompt,
        workspace=body.workspace, backend=body.backend, persona_id=body.persona_id,
        enabled=body.enabled, next_run_at=nxt,
        steps=[s.model_dump() for s in body.steps],
    )
    return {"schedule": sched}


@app.patch("/api/schedules/{sid}")
async def update_schedule(sid: str, body: ScheduleUpdateRequest, _: dict[str, Any] = Depends(auth.require_session)):
    fields = body.model_dump(exclude_none=True)
    if "steps" in fields:
        fields["steps_json"] = json.dumps(fields.pop("steps"), ensure_ascii=False)
    if "cron_expr" in fields:
        try:
            fields["next_run_at"] = _compute_next_run(fields["cron_expr"])
        except Exception as e:
            raise HTTPException(status_code=400, detail=f"Invalid cron expression: {e}")
    sched = db.update_schedule(sid, **fields)
    if not sched:
        raise HTTPException(status_code=404, detail="Schedule not found")
    return {"schedule": sched}


@app.delete("/api/schedules/{sid}")
async def delete_schedule(sid: str, _: dict[str, Any] = Depends(auth.require_session)):
    if not db.delete_schedule(sid):
        raise HTTPException(status_code=404, detail="Schedule not found")
    return {"ok": True}


@app.post("/api/schedules/{sid}/run")
async def run_schedule_now(sid: str, _: dict[str, Any] = Depends(auth.require_session)):
    sched = db.get_schedule(sid)
    if not sched:
        raise HTTPException(status_code=404, detail="Schedule not found")
    asyncio.create_task(_execute_schedule(sched))
    return {"ok": True, "started": sid}


@app.get("/api/backup/export")
async def export_backup(_: dict[str, Any] = Depends(auth.require_session)):
    buf = io.BytesIO()
    with tempfile.TemporaryDirectory() as td:
        db_copy = Path(td) / "agy_local.db"
        db.backup_sqlite_to_file(db_copy)
        cfg = copy.deepcopy(load_config())
        if cfg.get("strata", {}).get("api_key"):
            cfg["strata"]["api_key"] = "***REDACTED***"
        if cfg.get("provider", {}).get("api_key"):
            cfg["provider"]["api_key"] = "***REDACTED***"
        with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
            zf.write(db_copy, arcname="agy_local.db")
            zf.writestr("config.json", json.dumps(cfg, indent=2))
    buf.seek(0)
    stamp = time.strftime("%Y%m%d-%H%M%S")
    return Response(
        content=buf.getvalue(),
        media_type="application/zip",
        headers={"Content-Disposition": f'attachment; filename="agy-local-backup-{stamp}.zip"'},
    )


@app.get("/api/git/diff")
async def git_diff(path: str = "", _: dict[str, Any] = Depends(auth.require_session)):
    default_ws = get_default_workspace()
    cwd = path if (path and Path(path).is_dir()) else (default_ws if Path(default_ws).is_dir() else "/")
    p_check = await asyncio.create_subprocess_exec(
        "git", "rev-parse", "--is-inside-work-tree", cwd=cwd, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE
    )
    out, _ = await p_check.communicate()
    if p_check.returncode != 0 or out.strip() != b"true":
        return {"is_git_repo": False, "path": cwd, "status": "", "diff": ""}
    p_st = await asyncio.create_subprocess_exec("git", "status", "--short", cwd=cwd, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
    st_out, _ = await p_st.communicate()
    p_df = await asyncio.create_subprocess_exec("git", "diff", "HEAD", cwd=cwd, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
    df_out, _ = await p_df.communicate()
    if p_df.returncode != 0:
        p_df = await asyncio.create_subprocess_exec("git", "diff", cwd=cwd, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        df_out, _ = await p_df.communicate()
    return {"is_git_repo": True, "path": cwd, "status": st_out.decode("utf-8", errors="replace")[:20000], "diff": df_out.decode("utf-8", errors="replace")[:100000]}


@app.get("/api/logs/sources")
async def list_log_sources(_: dict[str, Any] = Depends(auth.require_session)):
    sources: list[dict[str, str]] = []
    if LOG_DIR.is_dir():
        for fp in sorted(LOG_DIR.glob("*.log")):
            if fp.is_file():
                sources.append({"id": f"file:{fp.name}", "label": str(fp), "kind": "file"})
    try:
        proc = await asyncio.create_subprocess_exec("docker", "ps", "--format", "{{.Names}}", stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        out, _ = await proc.communicate()
        if proc.returncode == 0:
            for cname in sorted(out.decode("utf-8", errors="replace").splitlines()):
                if cname.strip():
                    sources.append({"id": f"docker:{cname.strip()}", "label": f"docker: {cname.strip()}", "kind": "docker"})
    except Exception:
        pass
    return {"sources": sources}


@app.get("/api/logs/stream")
async def stream_logs(
    request: Request,
    source: str = Query(...),
    tail: int = Query(default=100, ge=10, le=500),
    _: dict[str, Any] = Depends(auth.require_session),
):
    if source.startswith("file:"):
        fname = source[5:]
        if not re.fullmatch(r"[a-zA-Z0-9._-]+\.log", fname):
            raise HTTPException(status_code=400, detail="Invalid log file name")
        fpath = LOG_DIR / fname
        if not fpath.exists():
            raise HTTPException(status_code=404, detail="Log file not found")
        cmd = ["tail", "-n", str(tail), "-F", str(fpath)]
    elif source.startswith("docker:"):
        cname = source[7:]
        if not re.fullmatch(r"[a-zA-Z0-9._-]+", cname):
            raise HTTPException(status_code=400, detail="Invalid container name")
        cmd = ["docker", "logs", "--tail", str(tail), "-f", cname]
    else:
        raise HTTPException(status_code=400, detail="Unknown log source")

    async def _gen():
        proc = await asyncio.create_subprocess_exec(*cmd, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.STDOUT)
        try:
            assert proc.stdout is not None
            while True:
                if await request.is_disconnected():
                    break
                try:
                    line = await asyncio.wait_for(proc.stdout.readline(), timeout=15.0)
                except asyncio.TimeoutError:
                    yield ": keep-alive\n\n"
                    continue
                if not line:
                    break
                yield f"event: line\ndata: {json.dumps({'line': line.decode('utf-8', errors='replace').rstrip(chr(10) + chr(13))})}\n\n"
        finally:
            if proc.returncode is None:
                proc.kill()
                await proc.communicate()

    return StreamingResponse(_gen(), media_type="text/event-stream", headers={"Cache-Control": "no-cache, no-transform", "X-Accel-Buffering": "no"})
