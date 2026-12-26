#!/usr/bin/env python3
"""Zero-dependency repository standards, drift, secret, and ratchet gate.

Enforces (locally via `make check-fast` / `.githooks/pre-commit` and in CI):
  1. Version parity between Cargo.toml and package.json.
  2. AGENTS.md doc-drift checks (Postgres engine, cache-buster ?v=<N> parity).
  3. Secret-pattern scan across tracked text files (no leaked keys/tokens).
  4. Footgun ratchets (src/ .unwrap(), unsafe {, TIER1_CORE bytes, JS bundle bytes).
  5. audit.toml ignore entries carry a YYYY-MM-DD review date comment.
  6. No accidental root-skip / raw eval() regressions in frontend scripts.
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

# Ratchet ceilings (only lower these over time — never raise without justification).
MAX_SRC_UNWRAP = 71
MAX_SRC_UNSAFE = 20
MAX_TIER1_CORE_BYTES = 4500
MAX_JS_BUNDLE_BYTES = 525_000

SECRET_PATTERNS: list[tuple[str, re.Pattern[str]]] = [
    ("AWS Access Key", re.compile(r"\bAKIA[0-9A-Z]{16}\b")),
    ("GitHub Token", re.compile(r"\bgh[pousr]_[A-Za-z0-9_]{36,}\b")),
    ("GitHub Fine-Grained PAT", re.compile(r"\bgithub_pat_[A-Za-z0-9_]{22,}\b")),
    ("OpenAI Key", re.compile(r"\bsk-[A-Za-z0-9_-]{32,}\b")),
    ("Anthropic Key", re.compile(r"\bsk-ant-[A-Za-z0-9_-]{24,}\b")),
    ("Google API Key", re.compile(r"\bAIza[0-9A-Za-z_-]{35}\b")),
    ("Private Key Block", re.compile(r"-----BEGIN (?:RSA |EC |OPENSSH |DSA )?PRIVATE KEY-----")),
]

SECRET_SKIP_SUFFIXES = (".png", ".jpg", ".jpeg", ".gif", ".ico", ".woff2", ".pdf", ".lock")
SECRET_SKIP_PREFIXES = ("app/static/vendor/", ".git/", "target/", "target-agent/", "node_modules/", "data/")


def _errors_for_versions() -> list[str]:
    errs: list[str] = []
    cargo = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r'^version\s*=\s*"([^"]+)"', cargo, re.MULTILINE)
    if not m:
        return ["Cargo.toml: could not parse package version"]
    cargo_ver = m.group(1)

    pkg = json.loads((ROOT / "package.json").read_text(encoding="utf-8"))
    pkg_ver = str(pkg.get("version", ""))
    if pkg_ver != cargo_ver:
        errs.append(f"Version drift: Cargo.toml={cargo_ver} vs package.json={pkg_ver}")

    dockerfile = ROOT / "Dockerfile"
    if dockerfile.is_file():
        df_text = dockerfile.read_text(encoding="utf-8")
        dm = re.search(r'^ARG\s+VERSION\s*=\s*"?([^"\s]+)"?', df_text, re.MULTILINE)
        if dm and dm.group(1) != cargo_ver:
            errs.append(f"Version drift: Cargo.toml={cargo_ver} vs Dockerfile ARG VERSION={dm.group(1)}")

    cargo_lock = ROOT / "Cargo.lock"
    if cargo_lock.is_file():
        lock_text = cargo_lock.read_text(encoding="utf-8")
        lm = re.search(r'name = "agy-local-web"\nversion = "([^"]+)"', lock_text)
        if lm and lm.group(1) != cargo_ver:
            errs.append(f"Version drift: Cargo.toml={cargo_ver} vs Cargo.lock={lm.group(1)}")
    return errs


def _errors_for_docs() -> list[str]:
    errs: list[str] = []
    test_ui = (ROOT / "tests" / "test_ui.py").read_text(encoding="utf-8")
    vm = re.search(r'const CACHE = "agy-local-v(\d+)"', test_ui)
    if not vm:
        return ["tests/test_ui.py: could not parse CACHE version"]
    cache_ver = vm.group(1)

    static_agents = (ROOT / "app" / "static" / "AGENTS.md").read_text(encoding="utf-8")
    if f"?v={cache_ver}" not in static_agents or f"agy-local-v{cache_ver}" not in static_agents:
        errs.append(f"Doc drift: app/static/AGENTS.md does not reference current cache version ?v={cache_ver} / agy-local-v{cache_ver}")

    for rel in ("AGENTS.md", "src/AGENTS.md", "tests/AGENTS.md"):
        text = (ROOT / rel).read_text(encoding="utf-8")
        if re.search(r"\brusqlite\b", text, re.IGNORECASE):
            errs.append(f"Doc drift: {rel} still references removed 'rusqlite'")
        if re.search(r"\bSQLite\b", text):
            errs.append(f"Doc drift: {rel} still describes backend/test DB as SQLite instead of Postgres")
    return errs


def _tracked_files() -> list[Path]:
    res = subprocess.run(
        ["git", "ls-files"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=True,
    )
    out: list[Path] = []
    for line in res.stdout.splitlines():
        if not line or line.endswith(SECRET_SKIP_SUFFIXES) or line.startswith(SECRET_SKIP_PREFIXES):
            continue
        p = ROOT / line
        if p.is_file():
            out.append(p)
    return out


def _errors_for_secrets() -> list[str]:
    errs: list[str] = []
    self_path = Path(__file__).resolve()
    for p in _tracked_files():
        if p.resolve() == self_path:
            continue
        try:
            text = p.read_text(encoding="utf-8", errors="ignore")
        except OSError:
            continue
        rel = p.relative_to(ROOT)
        for idx, line in enumerate(text.splitlines(), 1):
            if "gitleaks:allow" in line or "secret-scan:allow" in line:
                continue
            for label, pat in SECRET_PATTERNS:
                if pat.search(line):
                    errs.append(f"Potential secret ({label}) in {rel}:{idx}")
    return errs


def _errors_for_ratchets() -> list[str]:
    errs: list[str] = []
    unwrap_count = 0
    unsafe_count = 0
    for p in (ROOT / "src").rglob("*.rs"):
        text = p.read_text(encoding="utf-8")
        unwrap_count += text.count(".unwrap(")
        unsafe_count += len(re.findall(r"\bunsafe\s*\{", text))

    if unwrap_count > MAX_SRC_UNWRAP:
        errs.append(f"Ratchet exceeded: src/ .unwrap( count is {unwrap_count} (ceiling: {MAX_SRC_UNWRAP})")
    if unsafe_count > MAX_SRC_UNSAFE:
        errs.append(f"Ratchet exceeded: src/ unsafe {{ count is {unsafe_count} (ceiling: {MAX_SRC_UNSAFE})")

    core_rs = (ROOT / "src" / "agent" / "prompt" / "core.rs").read_text(encoding="utf-8")
    m = re.search(r'pub const TIER1_CORE: &str = "(.*?)";', core_rs, re.DOTALL)
    if not m:
        errs.append("Prompt budget check: could not locate TIER1_CORE in src/agent/prompt/core.rs")
    else:
        tier1_bytes = len(m.group(1).encode("utf-8"))
        if tier1_bytes > MAX_TIER1_CORE_BYTES:
            errs.append(f"Prompt budget exceeded: TIER1_CORE is {tier1_bytes} bytes (ceiling: {MAX_TIER1_CORE_BYTES})")

    js_files = sorted((ROOT / "app" / "static" / "js").glob("*.js")) + [ROOT / "app" / "static" / "app.js"]
    total_js = sum(p.stat().st_size for p in js_files if p.is_file())
    if total_js > MAX_JS_BUNDLE_BYTES:
        errs.append(f"JS bundle budget exceeded: {total_js} bytes (ceiling: {MAX_JS_BUNDLE_BYTES})")
    return errs


def _errors_for_audit_toml() -> list[str]:
    errs: list[str] = []
    audit_path = ROOT / "audit.toml"
    if not audit_path.is_file():
        return errs
    lines = audit_path.read_text(encoding="utf-8").splitlines()
    for idx, line in enumerate(lines):
        m = re.search(r'"(RUSTSEC-\d{4}-\d+)"', line)
        if not m:
            continue
        window = "\n".join(lines[max(0, idx - 3) : idx + 1])
        if not re.search(r"\b20\d{2}-\d{2}-\d{2}\b", window):
            errs.append(f"audit.toml:{idx + 1}: ignore entry {m.group(1)} missing YYYY-MM-DD review date comment")
    return errs


def _errors_for_js_eval() -> list[str]:
    errs: list[str] = []
    js_files = sorted((ROOT / "app" / "static" / "js").glob("*.js")) + [ROOT / "app" / "static" / "app.js", ROOT / "app" / "static" / "sw.js"]
    for p in js_files:
        text = p.read_text(encoding="utf-8")
        if re.search(r"(?<![A-Za-z0-9_.$])eval\s*\(", text) or "new Function(" in text:
            errs.append(f"Security gate: forbidden eval()/new Function() in {p.relative_to(ROOT)}")
        if re.search(r"\b(?:setTimeout|setInterval)\s*\(\s*['\"`]", text):
            errs.append(f"Security gate: forbidden string-eval timer in {p.relative_to(ROOT)}")
    return errs


def main() -> int:
    checks = [
        ("versions", _errors_for_versions),
        ("docs", _errors_for_docs),
        ("secrets", _errors_for_secrets),
        ("ratchets", _errors_for_ratchets),
        ("audit_toml", _errors_for_audit_toml),
        ("js_eval", _errors_for_js_eval),
    ]
    all_errors: list[str] = []
    for name, fn in checks:
        errs = fn()
        status = "OK" if not errs else f"FAIL ({len(errs)})"
        print(f"[standards:{name}] {status}")
        all_errors.extend(errs)
    if all_errors:
        print("\nRepository standard violations:", file=sys.stderr)
        for e in all_errors:
            print(f"  - {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
