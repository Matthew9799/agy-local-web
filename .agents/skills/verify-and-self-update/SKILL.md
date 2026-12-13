---
name: verify-and-self-update
description: >-
  Use this skill when preparing a release, verifying full CI parity across Rust,
  Node, and Playwright E2E suites, syncing package versions, or rebuilding and
  restarting the live agy-local-web Docker container via self_update.sh.
---

# Full Verification & Self-Update Runbook

Use this procedure to verify full CI parity and safely deploy local changes to the running `agy-local-web` container.

## 1. Version Sync Check (When Bumping Version)

Verify the version string matches identically across:
- `Cargo.toml` (`[package].version`)
- `Cargo.lock` (`name = "agy-local-web"`)
- `Dockerfile` (`org.opencontainers.image.version` label)

## 2. Full CI-Parity Verification

Match `.github/workflows/ci.yml` locally:

1. **Rust tests + release build:**
   ```bash
   export PATH="$HOME/.cargo/bin:$PATH"
   cargo test --locked -- --test-threads=1
   cargo build --release --locked
   ```
2. **Frontend JS tests:**
   ```bash
   npm test
   ```
3. **UI contract + Playwright E2E suite:**
   ```bash
   .venv/bin/pytest tests/test_ui.py -v
   .venv/bin/pytest tests/e2e -v --tb=short
   ```
   *(All E2E tests run hermetically against `target/release/agy-local-web` and `MockAgent`; the live `/data` volume and real LLM endpoints are never touched.)*

## 3. Container Rebuild & Self-Update (`scripts/self_update.sh`)

Only deploy after all verification checks pass and the working tree reflects the intended build:

1. Understand how `scripts/self_update.sh` (also invoked by `POST /api/ops/self-update`) operates:
   - Acquires a `flock` lock at `/var/log/mcp-agents/.self-update.lock` so overlapping triggers exit cleanly.
   - Waits for `http://127.0.0.1:8090/api/health` to report `active_turns == 0` for 2 consecutive checks.
   - Builds from the **local tree by default** (`AGY_SELF_UPDATE_PULL=0`); only pulls `origin/main` when `AGY_SELF_UPDATE_PULL=1` is explicitly set.
   - Stamps `app/static/BUILD_ID` (gitignored), runs `docker compose build` (up to 2 attempts), runs `docker compose up -d`, and verifies `/api/health` recovers after recreate.
2. When triggering from inside a live agent turn, spawn `POST /api/ops/self-update` or detached `scripts/self_update.sh` at the **very end** of the turn so the active turn drains cleanly before container replacement.
3. Verify deployment via `/var/log/mcp-agents/self-update.log` and `curl -fsS http://127.0.0.1:8090/api/build`.
