# AGENTS.md

Canonical agent instructions for `agy-local-web` (Antigravity Local Web Console: Rust + Axum + SQLite backend, zero-build vanilla JS/CSS PWA frontend, Playwright E2E harness).

## Build, Test & Run Commands

Ensure Cargo is on `PATH` (`export PATH="$HOME/.cargo/bin:$PATH"`).

- **Rust integration & unit tests (nextest, parallel):**
  `cargo nextest run --locked` *(process-per-test scheduling across all cores; env-mutating tests serialize on `ENV_LOCK`/`ENV_TEST_LOCK` in `tests/common/mod.rs`. Legacy fallback: `cargo test --locked -- --test-threads=1`.)*
  *(CI installs cargo-nextest on demand; same 149 tests, ~7x faster wall time.)*
- **Release binary build (required before E2E tests):**
  `cargo build --release --locked`
- **Frontend JS unit tests (`node --test` + `jsdom`):**
  `npm test` *(coverage: `npm run coverage`)*
- **UI contract, CSS & JS syntax tests:**
  `.venv/bin/pytest tests/test_ui.py -v`
- **Playwright E2E suite (runs against `target/release/agy-local-web` + mock LLM):**
  `.venv/bin/pytest tests/e2e -v --tb=short`
  *(Single suite: `.venv/bin/pytest tests/e2e/test_e2e_chat_core.py -v`)*

## Repository Map & Scoped Instructions

Load the nearest scoped `AGENTS.md` when editing inside a subsystem:

- `src/` — Rust backend (`agent/`, `auth/`, `db/`, `mcp/`, `server/`, `tools/`, `workflows/`). See [src/AGENTS.md](src/AGENTS.md).
- `app/static/` — Vanilla JS (`js/*.js`, `app.js`, `sw.js`), modular CSS (`css/*.css`), and `index.html`. See [app/static/AGENTS.md](app/static/AGENTS.md).
- `tests/` — Rust integration suites (`tests/*.rs`), Node JSDOM tests (`tests/frontend/`), Python UI & Playwright E2E (`tests/e2e/`). See [tests/AGENTS.md](tests/AGENTS.md).
- `scripts/` — Operational scripts (`capture_readme_screenshots.py`).
- `.github/workflows/ci.yml` — Self-hosted CI (single `ci` job: fmt/clippy, nextest, release build shared by E2E, frontend, Playwright).

## Repeatable Process Skills

Load these on-demand skills from `.agents/skills/` for multi-step workflows:

- `.agents/skills/ui-change-checklist/SKILL.md` — Modifying `app/static/*`, keeping `sw.js` / `index.html` / `tests/test_ui.py` cache versions synced, and satisfying the static E2E button-coverage gate.
- `.agents/skills/` — Shared agent skills for repo workflows.

## Non-Obvious Global Guardrails

- **No Python backend:** FastAPI was removed in v5.0.0. Python exists only for `tests/test_ui.py`, `tests/e2e/`, and `scripts/capture_readme_screenshots.py`. Do not add runtime Python server dependencies.
- **Static assets are embedded AND disk-backed:** `src/server/static_assets.rs` reads `AGY_STATIC_DIR` on disk first and falls back to `rust-embed` (`app/static/`). Rebuild Rust (`cargo build --release`) when shipping binary/Docker updates.
- **E2E static coverage gate:** `tests/e2e/test_e2e_coverage.py` parses `app/static/index.html` for every interactive control `id` (`button`, `input`, `select`, `textarea`, `form`) and fails CI if any control lacks coverage in `tests/e2e/test_e2e_*.py` (or a documented entry in `EXCLUDED`).
- **Cache-buster lockstep:** `tests/test_ui.py` asserts exact version parity (`?v=<N>` / `agy-local-v<N>`) across `index.html`, `sw.js`, and `tests/test_ui.py`. Update all three if adding/renaming assets or bumping the cache version.
- **Strict CSP:** `src/server/middleware.rs` enforces `script-src 'self'`. Never introduce inline `<script>` tags or `on*=` attributes in HTML or JS templates.
- **Version sync:** Release versions must match across `Cargo.toml`, `Cargo.lock`, and the `org.opencontainers.image.version` label in `Dockerfile`.
- **Vendored frontend assets:** `app/static/vendor/*` are committed with pinned SHA-256 checksums in `app/static/vendor/VENDOR_CHECKSUMS.sha256`; the Dockerfile verifies them at build time (`sha256sum -c`). Never re-introduce CDN `curl` downloads of frontend assets, and update the checksum manifest whenever a vendor file changes.
- **Never commit runtime artifacts:** Leave `.env`, `data/`, `target/`, `reports/`, `coverage/`, and `app/static/BUILD_ID` untracked/ignored.
- **Renderer-safe Mermaid in chat/docs:** When emitting `mermaid` blocks (chat responses, docs, diagrams), the app renderer fails on: `<br/>` line breaks inside node labels, `&` multi-target edge chains (`A --> B & C`), `{{ }}` braces in labels, middot/exotic punctuation in labels, nested parentheses inside labels, and unquoted labels. Always quote every node label, keep one edge per statement, keep labels single-line and plain, and use `subgraph ID [Simple Title]` without parentheses.

## Verification Checklist (Before Finishing)

1. Run the suites matching your touched layers (`cargo test --locked -- --test-threads=1`, `npm test`, `.venv/bin/pytest tests/test_ui.py`).
2. If you modified Rust code and plan to run E2E, run `cargo build --release --locked` first (`tests/e2e/conftest.py` executes `target/release/agy-local-web`).
3. If you added or renamed interactive HTML IDs or static JS/CSS files, run `.venv/bin/pytest tests/test_ui.py tests/e2e/test_e2e_coverage.py -v`.
