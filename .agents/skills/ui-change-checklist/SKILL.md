---
name: ui-change-checklist
description: >-
  Use this skill when adding, modifying, or removing UI controls, HTML elements,
  JS modules, CSS files, or service worker assets in app/static/. Enforces CSP,
  cache-buster lockstep, JS load order, and the static E2E button-coverage gate.
---

# UI Change Checklist (`app/static/`)

Follow these steps whenever you modify frontend assets under `app/static/`.

## 1. Authoring Guardrails

1. **Keep JS zero-build:** Write `app/static/js/*.js` as `"use strict"` IIFEs attaching onto `window.Agy`. Never use ES module `import`/`export` syntax or bundlers.
2. **Respect strict CSP (`script-src 'self'`):** Never add inline `<script>` tags or `on*=` attributes in `app/static/index.html` or HTML template strings. Always bind listeners via `addEventListener`.
3. **Preserve banner & scrollbar contracts:** The persistent `#stream-banner` above the composer was removed — do not reintroduce it. Keep `.compaction-banner` aligned to `860px`, and use `Agy.iconSvg(...)` instead of UI emojis.

## 2. Sync Asset Lists & Cache Version (If Adding/Renaming Files or Bumping `?v=`)

If you add, rename, or remove a JS/CSS file, or bump the cache version (`?v=<N>` / `agy-local-v<N>`):

1. Update `<link rel="stylesheet">` / `<script src="..." defer>` entries in `app/static/index.html` (maintaining dependency order: `core.js` first, `app.js` last).
2. Update `CACHE` and `SHELL` in `app/static/sw.js` to match identically.
3. Update `CSS_MODULES`, `JS_MODULES`, and the cache-version assertion test in `tests/test_ui.py` to match.
4. Update the cache version line in `app/static/AGENTS.md` to match.

## 3. Satisfy the Static E2E Coverage Gate

`tests/e2e/test_e2e_coverage.py` scans `app/static/index.html` for every `<button|input|select|textarea|form id="...">`.

1. If you added a new interactive element `id`, add an interaction test referencing `#<id>` in the matching `tests/e2e/test_e2e_*.py` suite (or, only if genuinely unreachable in mocked E2E, document why in `EXCLUDED` inside `tests/e2e/test_e2e_coverage.py`).
2. If you removed an HTML `id`, remove any stale entry from `EXCLUDED` in `tests/e2e/test_e2e_coverage.py`.
3. Add or update unit assertions in `tests/frontend/*.test.mjs` for new JS state/UI logic.

## 4. Verify Before Finishing

1. Run Node JSDOM tests:
   `npm test`
2. Run UI syntax, CSS, and asset-sync contracts:
   `.venv/bin/pytest tests/test_ui.py -v`
3. Run E2E coverage & affected Playwright suites (build release binary first if Rust changed):
   `.venv/bin/pytest tests/e2e/test_e2e_coverage.py -v`
