"""Authentication, per-IP rate limiting, SQLite-backed sessions, and RFC 6238 TOTP 2FA."""

from __future__ import annotations

import base64
import hashlib
import hmac
import io
import json
import os
import secrets
import struct
import threading
import time
import urllib.parse
from collections import defaultdict, deque
from typing import Any

from fastapi import Cookie, HTTPException, Request, status

from . import db

SESSION_COOKIE_NAME = "agy_local_session"
SESSION_TTL_SECONDS = 7 * 24 * 3600  # 7 days
LOGIN_WINDOW_SECONDS = 300  # 5 minutes
LOGIN_MAX_FAILURES = 5

_RATE_LOCK = threading.Lock()
_LOGIN_FAILURES: dict[str, deque[float]] = defaultdict(deque)


def _is_trusted_proxy(host: str) -> bool:
    if host in ("127.0.0.1", "::1", "localhost"):
        return True
    extra = os.environ.get("AGY_TRUSTED_PROXIES", "").strip()
    if extra:
        allowed = {x.strip() for x in extra.split(",") if x.strip()}
        if host in allowed:
            return True
    return False


def get_client_ip(request: Request) -> str:
    peer = request.client.host if (request.client and request.client.host) else ""
    xff = request.headers.get("x-forwarded-for", "")
    if xff and (not peer or _is_trusted_proxy(peer)):
        return xff.split(",")[0].strip()
    if peer:
        return peer
    return "unknown"


def check_login_rate_limit(ip: str) -> None:
    now = time.monotonic()
    cutoff = now - LOGIN_WINDOW_SECONDS
    with _RATE_LOCK:
        q = _LOGIN_FAILURES.get(ip)
        if not q:
            return
        while q and q[0] < cutoff:
            q.popleft()
        if not q:
            _LOGIN_FAILURES.pop(ip, None)
            return
        if len(q) >= LOGIN_MAX_FAILURES:
            retry_after = max(1, int(LOGIN_WINDOW_SECONDS - (now - q[0])))
            raise HTTPException(
                status_code=status.HTTP_429_TOO_MANY_REQUESTS,
                detail=f"Too many failed login attempts. Try again in {retry_after}s.",
                headers={"Retry-After": str(retry_after)},
            )


def record_login_failure(ip: str) -> None:
    now = time.monotonic()
    cutoff = now - LOGIN_WINDOW_SECONDS
    with _RATE_LOCK:
        _LOGIN_FAILURES[ip].append(now)
        if len(_LOGIN_FAILURES) > 512:
            for k in [k for k, dq in _LOGIN_FAILURES.items() if not dq or dq[-1] < cutoff]:
                _LOGIN_FAILURES.pop(k, None)


def clear_login_failures(ip: str) -> None:
    with _RATE_LOCK:
        _LOGIN_FAILURES.pop(ip, None)


_CACHED_SECRET: bytes | None = None


def _get_secret() -> bytes:
    global _CACHED_SECRET
    if _CACHED_SECRET is not None:
        return _CACHED_SECRET
    secret = os.environ.get("AGY_WEB_SECRET", "").strip()
    if secret:
        _CACHED_SECRET = secret.encode("utf-8")
        return _CACHED_SECRET
    from pathlib import Path
    secret_file = Path(os.environ.get("AGY_WEB_DB_PATH", "/data/agy_local.db")).parent / ".agy_web_secret"
    secret_file.parent.mkdir(parents=True, exist_ok=True)
    if secret_file.exists():
        secret = secret_file.read_text(encoding="utf-8").strip()
    if not secret:
        secret = secrets.token_hex(32)
        secret_file.write_text(secret, encoding="utf-8")
        try:
            os.chmod(secret_file, 0o600)
        except OSError:
            pass
    _CACHED_SECRET = secret.encode("utf-8")
    return _CACHED_SECRET


def get_default_username() -> str:
    return os.environ.get("AGY_WEB_USERNAME", "admin").strip() or "admin"


def _get_credentials() -> tuple[str, str]:
    user = get_default_username()
    db_hash = db.get_setting("password_hash")
    if isinstance(db_hash, str) and db_hash:
        return user, db_hash
    pw_hash = os.environ.get("AGY_WEB_PASSWORD_HASH", "")
    pw_plain = os.environ.get("AGY_WEB_PASSWORD", "")
    return user, pw_hash or pw_plain


def ensure_initial_credentials() -> None:
    """Ensure a secret and initial login password exist on fresh container installs."""
    _get_secret()
    user, stored = _get_credentials()
    if stored:
        return
    initial_pw = secrets.token_urlsafe(16)
    db.set_setting("password_hash", hash_password(initial_pw))
    pw_file = db.DB_PATH.parent / "initial_password.txt"
    try:
        pw_file.parent.mkdir(parents=True, exist_ok=True)
        fd = os.open(str(pw_file), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(f"username={user}\npassword={initial_pw}\n")
    except Exception:
        pass
    print(
        "\n"
        "============================================================\n"
        "  agy-local-web: First-run credentials generated\n"
        f"  Username: {user}\n"
        f"  Password saved to: {pw_file} (mode 0600)\n"
        "  (Delete that file and change your password in Settings -> Security)\n"
        "============================================================\n",
        flush=True,
    )


def hash_password(password: str, salt: bytes | None = None) -> str:
    salt = salt or os.urandom(16)
    dk = hashlib.pbkdf2_hmac("sha256", password.encode("utf-8"), salt, 200_000)
    return f"pbkdf2_sha256:200000:{base64.b64encode(salt).decode()}:{base64.b64encode(dk).decode()}"


def verify_password(username: str, password: str) -> bool:
    expected_user, stored = _get_credentials()
    if not hmac.compare_digest(username.strip(), expected_user):
        return False
    if not stored:
        return False
    if stored.startswith("pbkdf2_sha256$") or stored.startswith("pbkdf2_sha256:"):
        sep = ":" if stored.startswith("pbkdf2_sha256:") else "$"
        try:
            _, iters_s, salt_b64, dk_b64 = stored.split(sep, 3)
            salt = base64.b64decode(salt_b64)
            expected_dk = base64.b64decode(dk_b64)
            actual_dk = hashlib.pbkdf2_hmac("sha256", password.encode("utf-8"), salt, int(iters_s))
            return hmac.compare_digest(actual_dk, expected_dk)
        except Exception:
            return False
    return hmac.compare_digest(password, stored)


def set_new_password(new_password: str) -> None:
    if len(new_password) < 8:
        raise ValueError("Password must be at least 8 characters")
    db.set_setting("password_hash", hash_password(new_password))


# ------------------------------------------------------------------ TOTP (RFC 6238)
def generate_totp_secret() -> str:
    return base64.b32encode(secrets.token_bytes(20)).decode("ascii").rstrip("=")


def _totp_at(secret_b32: str, counter: int) -> str:
    padded = secret_b32.upper() + "=" * ((8 - len(secret_b32) % 8) % 8)
    key = base64.b32decode(padded, casefold=True)
    msg = struct.pack(">Q", counter)
    digest = hmac.new(key, msg, hashlib.sha1).digest()
    offset = digest[-1] & 0x0F
    code = (struct.unpack(">I", digest[offset : offset + 4])[0] & 0x7FFFFFFF) % 1_000_000
    return f"{code:06d}"


_USED_TOTP_STEPS: dict[str, float] = {}


def verify_totp_code(secret_b32: str, code: str, window: int = 1, *, consume: bool = False) -> bool:
    clean = "".join(ch for ch in (code or "") if ch.isdigit())
    if len(clean) != 6:
        return False
    now = time.time()
    step = int(now // 30)
    secret_tag = hashlib.sha256(secret_b32.encode("utf-8")).hexdigest()[:16]
    for delta in range(-window, window + 1):
        cand_step = step + delta
        if hmac.compare_digest(_totp_at(secret_b32, cand_step), clean):
            if consume:
                key = f"{secret_tag}:{cand_step}"
                with _RATE_LOCK:
                    cutoff = now - 120.0
                    for k in [k for k, ts in _USED_TOTP_STEPS.items() if ts < cutoff]:
                        _USED_TOTP_STEPS.pop(k, None)
                    if key in _USED_TOTP_STEPS:
                        return False
                    _USED_TOTP_STEPS[key] = now
            return True
    return False


def is_totp_enabled() -> bool:
    return bool(db.get_setting("totp_enabled", False)) and bool(db.get_setting("totp_secret", ""))


def get_totp_secret() -> str:
    return str(db.get_setting("totp_secret", "") or "")


def build_totp_uri(username: str, secret_b32: str, issuer: str = "Antigravity Local") -> str:
    label = urllib.parse.quote(f"{issuer}:{username}")
    iss = urllib.parse.quote(issuer)
    return f"otpauth://totp/{label}?secret={secret_b32}&issuer={iss}&algorithm=SHA1&digits=6&period=30"


def render_qr_svg(data: str) -> str:
    import segno

    qr = segno.make(data, error="M")
    buf = io.BytesIO()
    qr.save(buf, kind="svg", scale=5, border=2, xmldecl=False, dark="#e6edf7", light="#111622")
    return buf.getvalue().decode("utf-8")


# ------------------------------------------------------------------ Signed Sessions
def create_session_token(username: str, *, ip: str = "", user_agent: str = "") -> tuple[str, str]:
    sid = secrets.token_hex(16)
    now = int(time.time())
    exp = now + SESSION_TTL_SECONDS
    db.create_session(sid, username=username, ip=ip, user_agent=user_agent, expires_at=float(exp))
    payload = {"sid": sid, "u": username, "iat": now, "exp": exp}
    raw = base64.urlsafe_b64encode(json.dumps(payload, separators=(",", ":")).encode("utf-8")).decode("ascii")
    sig = hmac.new(_get_secret(), raw.encode("ascii"), hashlib.sha256).hexdigest()
    return f"{raw}.{sig}", sid


def verify_session_token(token: str | None) -> dict[str, Any] | None:
    if not token or "." not in token:
        return None
    try:
        raw, sig = token.rsplit(".", 1)
        expected_sig = hmac.new(_get_secret(), raw.encode("ascii"), hashlib.sha256).hexdigest()
        if not hmac.compare_digest(sig, expected_sig):
            return None
        payload = json.loads(base64.urlsafe_b64decode(raw.encode("ascii")).decode("utf-8"))
        if int(payload.get("exp", 0)) < int(time.time()):
            return None
        sid = payload.get("sid")
        if sid:
            sess = db.touch_session(sid)
            if not sess:
                return None
        return payload
    except Exception:
        return None


def require_session(
    request: Request,
    agy_local_session: str | None = Cookie(default=None),
) -> dict[str, Any]:
    token = agy_local_session
    if not token:
        auth_hdr = request.headers.get("Authorization", "")
        if auth_hdr.startswith("Bearer "):
            token = auth_hdr[7:].strip()
    payload = verify_session_token(token)
    if not payload:
        raise HTTPException(
            status_code=status.HTTP_401_UNAUTHORIZED,
            detail="Authentication required",
        )
    return payload


def require_auth(sess: dict[str, Any] = Cookie(default=None), request: Request = None) -> str:  # type: ignore[assignment]
    # Note: FastAPI injects via Depends(require_session) below
    return str(sess["u"])


def get_current_user(request: Request, agy_local_session: str | None = Cookie(default=None)) -> str:
    return str(require_session(request, agy_local_session)["u"])


# ------------------------------------------------------------------ WebAuthn / Passkeys (Face ID / Touch ID)
_WEBAUTHN_CHALLENGES: dict[str, tuple[bytes, float]] = {}
_WEBAUTHN_LOCK = threading.Lock()
_CHALLENGE_TTL = 300.0


def _b64u_encode(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).decode("ascii").rstrip("=")


def _b64u_decode(data: str) -> bytes:
    pad = "=" * ((4 - len(data) % 4) % 4)
    return base64.urlsafe_b64decode(data + pad)


def get_rp_info(request: Request) -> tuple[str, str]:
    host = request.headers.get("x-forwarded-host") or request.headers.get("host") or request.url.hostname or "localhost"
    rp_id = host.split(":")[0].strip().lower()
    proto = request.headers.get("x-forwarded-proto") or request.url.scheme or "https"
    origin = f"{proto}://{host}"
    return rp_id, origin


def _store_challenge(key: str, challenge: bytes) -> None:
    now = time.time()
    with _WEBAUTHN_LOCK:
        # Prune expired
        for k, (_, ts) in list(_WEBAUTHN_CHALLENGES.items()):
            if now - ts > _CHALLENGE_TTL:
                _WEBAUTHN_CHALLENGES.pop(k, None)
        _WEBAUTHN_CHALLENGES[key] = (challenge, now)


def _pop_challenge(key: str) -> bytes | None:
    with _WEBAUTHN_LOCK:
        item = _WEBAUTHN_CHALLENGES.pop(key, None)
    if not item:
        return None
    chal, ts = item
    if time.time() - ts > _CHALLENGE_TTL:
        return None
    return chal


def begin_passkey_registration(username: str, request: Request) -> dict[str, Any]:
    from webauthn import generate_registration_options, options_to_json
    from webauthn.helpers.structs import AuthenticatorSelectionCriteria, PublicKeyCredentialDescriptor, ResidentKeyRequirement, UserVerificationRequirement

    rp_id, _ = get_rp_info(request)
    existing = db.list_passkeys(username)
    exclude = [PublicKeyCredentialDescriptor(id=_b64u_decode(p["id"])) for p in existing]
    opts = generate_registration_options(
        rp_id=rp_id,
        rp_name="Antigravity Local",
        user_id=username.encode("utf-8"),
        user_name=username,
        user_display_name=username,
        exclude_credentials=exclude,
        authenticator_selection=AuthenticatorSelectionCriteria(
            resident_key=ResidentKeyRequirement.PREFERRED,
            user_verification=UserVerificationRequirement.PREFERRED,
        ),
    )
    _store_challenge(f"reg:{username}", opts.challenge)
    return json.loads(options_to_json(opts))


def complete_passkey_registration(username: str, name: str, credential: dict[str, Any], request: Request) -> dict[str, Any]:
    from webauthn import verify_registration_response

    expected_chal = _pop_challenge(f"reg:{username}")
    if not expected_chal:
        raise ValueError("Registration challenge expired; try again.")
    rp_id, origin = get_rp_info(request)
    verification = verify_registration_response(
        credential=credential,
        expected_challenge=expected_chal,
        expected_rp_id=rp_id,
        expected_origin=origin,
        require_user_verification=False,
    )
    cred_id = _b64u_encode(verification.credential_id)
    pub_key = _b64u_encode(verification.credential_public_key)
    transports = (credential.get("response") or {}).get("transports") or []
    return db.add_passkey(
        cred_id=cred_id,
        username=username,
        name=name or "Face ID / Passkey",
        public_key=pub_key,
        sign_count=verification.sign_count,
        transports=transports,
    )


def begin_passkey_login(username: str, request: Request) -> dict[str, Any]:
    from webauthn import generate_authentication_options, options_to_json
    from webauthn.helpers.structs import PublicKeyCredentialDescriptor, UserVerificationRequirement

    rp_id, _ = get_rp_info(request)
    creds = db.list_passkeys(username)
    if not creds:
        raise ValueError("No passkeys registered for this account yet.")
    allow = [PublicKeyCredentialDescriptor(id=_b64u_decode(p["id"])) for p in creds]
    opts = generate_authentication_options(
        rp_id=rp_id,
        allow_credentials=allow,
        user_verification=UserVerificationRequirement.PREFERRED,
    )
    chal_id = secrets.token_hex(12)
    _store_challenge(f"auth:{chal_id}", opts.challenge)
    data = json.loads(options_to_json(opts))
    data["challenge_id"] = chal_id
    return data


def complete_passkey_login(username: str, challenge_id: str, credential: dict[str, Any], request: Request) -> str:
    from webauthn import verify_authentication_response

    expected_chal = _pop_challenge(f"auth:{challenge_id}")
    if not expected_chal:
        raise ValueError("Login challenge expired; try again.")
    cred_id = str(credential.get("id") or "")
    stored = db.get_passkey(cred_id)
    if not stored or stored["username"] != username:
        raise ValueError("Unknown passkey credential.")
    rp_id, origin = get_rp_info(request)
    verification = verify_authentication_response(
        credential=credential,
        expected_challenge=expected_chal,
        expected_rp_id=rp_id,
        expected_origin=origin,
        credential_public_key=_b64u_decode(stored["public_key"]),
        credential_current_sign_count=int(stored["sign_count"]),
        require_user_verification=False,
    )
    db.update_passkey_usage(cred_id, verification.new_sign_count)
    return stored["username"]
