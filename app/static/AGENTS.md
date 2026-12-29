# AGENTS.md (`app/static/`)

Zero-build vanilla JS/CSS PWA frontend rules (`app/static/`).

## Frontend Architecture

- **No bundler, no ES modules in browser scripts:** `app/static/js/*.js` and `app/static/app.js` are classic `"use strict"` IIFEs attaching shared APIs onto `window.Agy` (`core.js` initializes `window.Agy`, `ICONS`, `iconSvg`, `state`).
- **Strict script load order:** `index.html` loads `js/*.js` with `defer` in dependency order (`core.js` first, `app.js` last). `tests/frontend/helpers.mjs` parses `<script src="/static/...">` directly from `index.html` and executes them in `jsdom` + `vm`. Adding or reordering a JS file requires updating `index.html`, `sw.js`, and `tests/test_ui.py`.
- **Modular CSS:** `css/` splits styles into `tokens.css`, `primitives.css`, `layout.css`, `chat.css`, `markdown.css`, `activity.css`, `composer.css`, `drawer.css`, `modals.css`, and `responsive.css`. Do not recreate a monolithic `styles.css` (`tests/test_ui.py` explicitly asserts `styles.css` does not exist).

## Non-Obvious UI & CI Contracts

- **Strict CSP (`script-src 'self'`):** Never add inline `<script>` tags or inline event attributes (`onclick=`, `onload=`, etc.) in `index.html` or dynamically constructed HTML strings. Bind listeners via `addEventListener` in JS.
- **Cache-buster lockstep (`?v=100` / `agy-local-v100`):** `tests/test_ui.py::test_ui_assets_cache_version_bumped_to_100` asserts exact `?v=` parity across `index.html`, `sw.js` (`CACHE` + `SHELL`), `CSS_MODULES`, `JS_MODULES`, and `app.js`. Whenever you bump the cache version or add/remove an asset, update `index.html`, `sw.js`, `tests/test_ui.py`, and this doc together.
- **Typed API contracts:** `js/contracts.js` and `js/types.d.ts` are auto-generated from `src/contracts.rs` (`make gen-contracts`). Do not edit them by hand. Prefer `Agy.typedApi(contractName, path, payload, opts)` for JSON mutations; `tests/frontend/contracts.test.mjs` ratchets raw untyped `api(... JSON.stringify)` call sites.
- **Interactive control E2E coverage gate:** `tests/e2e/test_e2e_coverage.py` scans `index.html` for every `<button|input|select|textarea|form id="...">` and fails CI if an ID is missing from `tests/e2e/test_e2e_*.py` (or justified in `EXCLUDED`). Any new UI control must include E2E test coverage in the same change.
- **Banner layout & collision invariants:** The persistent `#stream-banner` above the composer was removed — do not reintroduce it. `tests/test_ui.py` asserts `.compaction-banner` matches the `860px` chat column width; `startCompactionProgress` / `stopCompactionProgress` only toggle the compaction banner itself.
- **Scrollbars & icons:** Preserve the Antigravity palette scrollbar rules (`rgba(255, 255, 255, 0.12)`, `rgba(96, 165, 250, 0.4)`) verified by `test_ui_css_has_antigravity_style_scrollbars`. Use `Agy.iconSvg(...)` monoline SVG icons instead of UI emojis.
- **Context pill & SSE:** Context usage state is keyed per conversation ID and ranked by trust (`engine > usage_log > message > sdk > estimate`); reset transient UI state on conversation switch.

## Verification

- Syntax & asset contracts: `.venv/bin/pytest tests/test_ui.py -v`
- JSDOM unit suite: `npm test`
- Button matrix check: `.venv/bin/pytest tests/e2e/test_e2e_coverage.py -v` *(requires `target/release/agy-local-web`)*
