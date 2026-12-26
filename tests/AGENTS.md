# AGENTS.md (`tests/`)

Three-tier test architecture for `agy-local-web`: Rust integration tests, Node JSDOM frontend tests, and Python Playwright E2E tests.

## 1. Rust Integration Tests (`tests/*.rs`)

- **Command:** `export PATH="$HOME/.cargo/bin:$PATH" && cargo nextest run --locked` *(requires `AGY_PG_URL`/`AGY_PG_TEST_URL` pointing at Postgres 16)*
- **Why process-per-test (`nextest`):** `tests/common/mod.rs::TestEnv::new` clears and mutates process-wide environment variables (`AGY_WEB_*`, `LLM_*`, `IN_DOCKER`, `AGY_LOCAL_CONFIG`, etc.) under `ENV_LOCK` to isolate tests from host shell leaks.
- **Contract Enforcement (`tests/test_contracts.rs`):** Enforces zero untyped `Json<Value>` extractors, exact byte parity of auto-generated `contracts.js` / `types.d.ts`, live Postgres `information_schema.columns` parity, DTO round-trips, and HTTP `422` rejection on wrong types or unknown keys. Regenerate with `make gen-contracts`.
- **Pattern:** Use `TestEnv::new()` + `start_mock_http(...)` for hermetic router, DB, SSE, and security regression testing without external network or LLM calls.
- **KV-Prefix Invariance Framework (`tests/test_kv_prefix_invariance.rs`, `tests/kv_harness/mod.rs`):**
  - Runs 16 parallel process-isolated scenarios automatically in CI (`cargo nextest run --locked`) against a stateful Jinja-faithful Mock `llama.cpp` KV simulator (`/slots`, save/restore, `# Tools` inside system block, hybrid-checkpoint cliff detection, pinpoint token-diff failures).
  - Run standalone via `./scripts/run_kv_suite.sh` (mock parallel mode) or `./scripts/run_kv_suite.sh --live http://host:port/v1 [model]` against a dedicated real testing `llama-server`.

## 2. Frontend JS Unit Tests (`tests/frontend/*.test.mjs`)

- **Command:** `npm test` *(coverage: `npm run coverage`)*
- **Harness:** `tests/frontend/helpers.mjs` boots `index.html` in `jsdom`, injects all `<script src="/static/...">` files in `index.html` load order via `node:vm`, and stubs `fetch` / `EventSource` / `WebSocket`.
- **Service Worker:** `tests/frontend/sw.test.mjs` executes `app/static/sw.js` directly against mocked `caches` and `self` globals.
- **Rule:** When editing `app/static/js/*.js` or `app/static/sw.js`, add or update corresponding `tests/frontend/*.test.mjs` coverage.

## 3. Python UI Contracts & Playwright E2E (`tests/test_ui.py`, `tests/e2e/`)

- **UI contract suite (fast, no binary needed):** `.venv/bin/pytest tests/test_ui.py -v`
  Checks HTML element presence, CSS banner/scrollbar invariants, `node --check` on every JS file, and exact `?v=` cache-buster parity across `index.html`, `sw.js`, and `tests/test_ui.py`.
- **Playwright E2E suite:**
  1. Build the release binary first if Rust code changed: `cargo build --release --locked`
  2. Run: `.venv/bin/pytest tests/e2e -v --tb=short`
  3. Parallel (CI, 24-core runner): `.venv/bin/pytest tests/test_ui.py tests/e2e -v --tb=short -n 8` — safe because `e2e_env` is session-scoped and each xdist worker spawns its own server+DB on its own free port; do NOT raise past 8 workers without re-checking CPU headroom.
- **How E2E isolation works (`tests/e2e/conftest.py`):**
  - Launches `target/release/agy-local-web` on a free port with `AGY_STATIC_DIR` pointing at `app/static` and an isolated Postgres schema (`tests/e2e/db_helpers.py`).
  - Routes all LLM calls to an in-process fake OpenAI-compatible server scripted via `MockAgent` (`tests/e2e/mock_model.py`) — zero real ML traffic.
  - Shares one server/DB across the session while giving each test a fresh browser context; `_quiesce_running_turns` cancels any parked approval-gate turns and clears queues before each test, and `MockAgent.reset()` runs between tests.
- **Coverage matrix gate (`tests/e2e/test_e2e_coverage.py`):** Fails CI if any interactive element `id` in `app/static/index.html` is absent from `tests/e2e/test_e2e_*.py` (and not listed in `EXCLUDED`) or if `EXCLUDED` contains stale IDs.
