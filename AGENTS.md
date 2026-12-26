# AGENTS.md

Canonical agent instructions for `agy-local-web` (Antigravity Local Web Console: Rust + Axum + Postgres backend, zero-build vanilla JS/CSS PWA frontend, Playwright E2E harness).

## Build, Test & Run Commands

Ensure Cargo is on `PATH` (`export PATH="$HOME/.cargo/bin:$PATH"`). Use `make` targets for canonical workflows:

- **Fast local compliance check:** `make check-fast` *(repo standards, secret scan, `rustfmt --check`, strict `clippy`, `node --check`, `eslint`, JS tests, Python syntax & unit tests)*
- **Rust integration & unit tests (nextest, parallel, Postgres required):**
  `cargo nextest run --locked` *(process-per-test scheduling across all cores; env-mutating tests serialize on `ENV_LOCK`/`ENV_TEST_LOCK` in `tests/common/mod.rs`. Requires `AGY_PG_URL`/`AGY_PG_TEST_URL` pointing at a Postgres 16 test instance.)*
- **Regenerate JS/TS API contracts from Rust source of truth:**
  `make gen-contracts` *(runs `UPDATE_CONTRACTS=1 cargo test --locked --test test_contracts test_generated_contracts_js_and_dts_are_up_to_date`)*
- **Release binary build (required before E2E tests):**
  `cargo build --release --locked`
- **Frontend JS unit tests & coverage (`node --test` + `jsdom` + `c8`):**
  `npm test` *(coverage check: `npm run coverage:check`, lint: `npm run lint`)*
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
- `scripts/` — Operational & verification scripts (`check_repo_standards.py`, `test_salvage.py`, `run_kv_suite.sh`, `audit_ui.py`, `capture_readme_screenshots.py`, `capture_readme_screenshots_e2e.py`).
- `.github/workflows/ci.yml` — Self-hosted CI (single `ci` job: fmt/clippy, nextest, release build shared by E2E, frontend, Playwright).

## Repeatable Process Skills

Load these on-demand skills from `.agents/skills/` for multi-step workflows:

- `.agents/skills/ui-change-checklist/SKILL.md` — Modifying `app/static/*`, keeping `sw.js` / `index.html` / `tests/test_ui.py` cache versions synced, and satisfying the static E2E button-coverage gate.

## Non-Obvious Global Guardrails

- **No Python backend:** FastAPI was removed in v5.0.0. Python is used only for the optional stdio MCP helper (`web_search_mcp.py`), legacy offline recovery (`salvage.py`), `scripts/*.py`, `tests/test_ui.py`, and `tests/e2e/`. Do not add runtime Python server dependencies.
- **Static assets are embedded AND disk-backed:** `src/server/static_assets.rs` reads `AGY_STATIC_DIR` on disk first and falls back to `rust-embed` (`app/static/`). Rebuild Rust (`cargo build --release`) when shipping binary/Docker updates.
- **E2E static coverage gate:** `tests/e2e/test_e2e_coverage.py` parses `app/static/index.html` for every interactive control `id` (`button`, `input`, `select`, `textarea`, `form`) and fails CI if any control lacks coverage in `tests/e2e/test_e2e_*.py` (or a documented entry in `EXCLUDED`).
- **Cache-buster lockstep:** `tests/test_ui.py` asserts exact version parity (`?v=<N>` / `agy-local-v<N>`) across `index.html`, `sw.js`, `tests/test_ui.py`, and `app/static/AGENTS.md`. Update all four if adding/renaming assets or bumping the cache version.
- **Strict CSP:** `src/server/middleware.rs` enforces `script-src 'self'`. Never introduce inline `<script>` tags or `on*=` attributes in HTML or JS templates.
- **Typed API/DB contracts (single source of truth):** `src/contracts.rs` defines all request DTOs (strict `#[serde(deny_unknown_fields)]` on non-`flatten` structs), core DB row DTOs, and `contract_specs()`. Never use raw `Json<Value>` or `Option<Json<Value>>` extractors in `src/server/` (use `OptionalJson<T>` in `src/server/common/mod.rs` so invalid JSON returns `422`). Never edit `app/static/js/contracts.js` or `app/static/js/types.d.ts` by hand — run `make gen-contracts`. Use `Agy.typedApi(...)` for new frontend JSON mutations.
- **Version sync:** Release versions must match across `Cargo.toml`, `Cargo.lock`, `package.json`, and `ARG VERSION` in `Dockerfile`. Enforced by `scripts/check_repo_standards.py`.
- **Strict Clippy & safety comments:** CI enforces `-D clippy::dbg_macro -D clippy::todo -D clippy::unimplemented -D clippy::undocumented_unsafe_blocks -D clippy::await_holding_lock`. Every `unsafe` block requires a preceding `// SAFETY:` comment.
- **Secret scanning & standards check:** Run `python3 scripts/check_repo_standards.py` (also wired into `.githooks/pre-commit` via `make install-hooks` and CI).
- **Vendored frontend assets:** `app/static/vendor/*` are committed with pinned SHA-256 checksums in `app/static/vendor/VENDOR_CHECKSUMS.sha256`; the Dockerfile verifies them at build time (`sha256sum -c`). Never re-introduce CDN `curl` downloads of frontend assets, and update the checksum manifest whenever a vendor file changes.
- **Never commit runtime artifacts:** Leave `.env`, `data/`, `target/`, `reports/`, `coverage/`, and `app/static/BUILD_ID` untracked/ignored.
- **Renderer-safe Mermaid in chat/docs:** When emitting `mermaid` blocks (chat responses, docs, diagrams), the app renderer fails on: `<br/>` line breaks inside node labels, `&` multi-target edge chains (`A --> B & C`), `{{ }}` braces in labels, middot/exotic punctuation in labels, nested parentheses inside labels, and unquoted labels. Always quote every node label, keep one edge per statement, keep labels single-line and plain, and use `subgraph ID [Simple Title]` without parentheses.

## Verification Checklist (Before Finishing)

1. Run `make check-fast` (or the suites matching your touched layers: `cargo nextest run --locked` against Postgres, `npm run lint && npm test`, `.venv/bin/pytest tests/test_ui.py`).
2. If you modified `src/contracts.rs`, run `make gen-contracts` and verify `tests/test_contracts.rs` passes.
3. If you modified Rust code and plan to run E2E, rebuild the binary (`cargo build --release --locked`; `tests/e2e/conftest.py` honors `AGY_E2E_BIN` or picks the newest binary across `target/ci/`, `target/release/`, and `target-agent/release/`).
4. If you added or renamed interactive HTML IDs or static JS/CSS files, run `.venv/bin/pytest tests/test_ui.py tests/e2e/test_e2e_coverage.py -v`.
