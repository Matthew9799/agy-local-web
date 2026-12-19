# agy-web Full-Stack & Security Audit Report

> **Resume point after compaction:** This file is the single source of truth for the
> 2026-12-19 full-stack audit. Read it first, then continue the first unchecked fix
> below. Standing rules: no full local test suites (targeted only, CI is the gate);
> never set `CARGO_TARGET_DIR` under `/tmp`; push + verify CI green before done;
> do NOT `docker compose up` inside the container (use the self-update script or host rebuild).
>
> **User exclusions (2026-12-19):** Do NOT fix F2 (root/unpinned Docker image) or
> F3 (privileged homelab compose). Fix all other findings: F1, F4, F5, F6, F7, F8, F9, F10.

## 1. Executive Summary
- **Production / Self-Hosting Readiness:** READY WITH HARDENING — no P0/P1 defects verified.
- **Finding Counts:** `P0: 0 | P1: 0 | P2: 6 | P3: 4`
- **Coverage:** Frontend + streaming + infra re-verified in full; config/DB/agent-tool internals covered in prior passes. F1/F2 of `AUDIT_2026-12-19.md` (load-earlier `before` alias, SSE terminal synthesis) recorded as fixed there.

## 2. Findings

### F1. P2 — Stop click can race turn creation and be a no-op
- **Layer / Category:** Proxy/Stream — Bug
- **Location:** `app/static/app.js:1018-1029`, `src/agent/runner.rs:250-262`
- **Evidence:**
  ```text
  // app.js cancelActiveTurn: optimistic UI settle, then POST /cancel, then abort fetch
  settleActiveCancelledUi();
  await api(`/api/conversations/${cid}/cancel`, { method: "POST" }).catch(() => {});
  if (state.abortController) state.abortController.abort();

  // runner.rs cancel_turn: only flags a turn that already exists in the map
  if let Some(t) = lock_unpoison(&self.turns).get(cid).cloned() {
      let mut g = lock_unpoison(&t);
      if !g.done { g.cancelled = true; g.cancel_notify.notify_waiters(); ... }
  }
  ```
- **Failure mode:** `setStreamingUi(true)` (composer.js:354) precedes the initial `/chat` fetch, so Stop is clickable before the server inserts the `LiveTurn`. A cancel landing in that window returns `cancelled: false` and the turn runs to completion despite the "Generation cancelled" toast. The client fetch abort alone never stops the server-side turn — only the `/cancel` flag + `cancel_notify` do (`llm.rs:314-326, 354-364`).
- **Fix plan:** Record a per-cid cancel tombstone in `cancel_turn`, checked at turn start in `start_or_queue` so a late insert self-cancels. Return the flag honestly from the handler (`conversations.rs:624-631` already returns `cancelled`).
- **Status:** [ ] OPEN

### F2. P2 — Runtime image runs as root; base images unpinned — DO NOT FIX (user exclusion)
- **Location:** `Dockerfile:7,46,83,107`
- **Evidence:** `FROM rust:1-slim-bookworm AS builder`, `FROM debian:bookworm-slim`, `COPY --from=docker:cli ...`, `CMD ["/usr/local/bin/agy-local-web"]` — no `USER` anywhere.
- **Status:** [x] EXCLUDED by user 2026-12-19

### F3. P2 — Homelab compose is host-root-equivalent (accepted-risk, documented) — DO NOT FIX (user exclusion)
- **Location:** `docker-compose.homelab.yml:18-19,50-56` — `pid: host`, `privileged: true`, `/home/matt` and `/var/run/docker.sock` mounts. Header documents this as the opt-in privileged stack; default `docker-compose.yml` is isolated.
- **Status:** [x] EXCLUDED by user 2026-12-19

### F4. P2 — PDF preview iframe unsandboxed
- **Layer / Category:** Frontend — Security
- **Location:** `app/static/js/attachments.js:107`
- **Evidence:** `body.innerHTML = \`<iframe class="uv-pdf-frame" src="${escapeHtml(viewUrl)}" title="${escapeHtml(name)}"></iframe>\`;`
- **Mitigating context:** `viewUrl` is gated by `isSafeAssetUrl` (same-origin only) and CSP `frame-src 'self'`. `[UNVERIFIED — CHECK: upload response Content-Type / Content-Disposition]`
- **Fix plan:** Add `sandbox="allow-same-origin"` (or stricter) to the iframe.
- **Status:** [ ] OPEN

### F5. P2 — Shared-file thumbnails bypass the same-origin URL gate
- **Layer / Category:** Frontend — Security
- **Location:** `app/static/js/attachments.js:142-144` (vs. guarded `attachments.js:240` and `attachments.js:77-100`)
- **Evidence:**
  ```text
  const thumbUrl = f.preview_url || f.url || "";
  const visualHtml = (f.is_image && thumbUrl)
    ? `<img class="shared-file-thumb" src="${escapeHtml(thumbUrl)}" ... />`
  ```
- **Failure mode:** `escapeHtml` prevents attribute breakout, but this path accepts `data:`, `http(s):`, or `//` URLs verbatim, unlike `renderAttachments` (`attachments.js:240`, `isSafeAssetUrl`).
- **Fix plan:** Gate `thumbUrl` through `Agy.isSafeAssetUrl` before rendering.
- **Status:** [ ] OPEN

### F6. P2 — Global HTTP client 60 s timeout vs. long LLM streams [UNVERIFIED]
- **Layer / Category:** Backend — Performance
- **Location:** `src/main.rs:87-90`
- **Evidence:**
  ```text
  let http = reqwest::Client::builder()
      .timeout(Duration::from_secs(60))
      .build()...
  ```
- **Failure mode:** If the streaming client applies a *total* request timeout, any generation exceeding 60 s dies mid-stream; the idle timeouts in `llm.rs:349-353` (180 s / 600 s) would never be reached.
- **`[UNVERIFIED — CHECK: reqwest timeout vs read_timeout semantics for AgentManager::http and manager.http used by proxy.rs:87-103 and llm.rs:300-326, 541-556]`** — confirm streaming client sets `read_timeout` (per-chunk) and no total `timeout`; probe/status clients may keep 60 s.
- **Fix plan:** Verify, then split clients: streaming client with `read_timeout` only; probe client with total timeout.
- **Status:** [ ] OPEN

### F7. P3 — No focus trap on modals; Esc handling is popover-only
- **Layer / Category:** Frontend — a11y
- **Location:** `app/static/index.html:548,556,1002,1053,1076,1170` (`role="dialog" aria-modal="true"`); `app/static/app.js:171,922`
- **Evidence:** Modals declare `aria-modal="true"` but no `keydown` Tab-trap or Esc-close handler was found for them; only `Escape` handlers are for the slash popover (`app.js:922`) and a global key handler (`app.js:171`).
- **`[UNVERIFIED — CHECK: whether app.js:171 closes drawers/modals]`**
- **Fix plan:** Verify, then add a shared modal open/close helper with focus trap + Esc close + focus restore.
- **Status:** [ ] OPEN

### F8. P3 — Full Chart.js configs pass through unvalidated
- **Layer / Category:** Frontend — Design
- **Location:** `app/static/js/markdown.js:254,277-296`
- **Evidence:** `if (parsed.type && parsed.data) return { config: parsed, title: parsed.title || "" };`
- **Failure mode:** Model-supplied `type`, `options`, and `plugins` reach `new Chart(...)` verbatim (only `responsive`/`maintainAspectRatio`/legend defaults forced). JSON cannot carry functions, so not code execution, but arbitrary `type`/hostile `options` can throw or render unexpectedly. Compact shape already allowlists via `kindToType` (`markdown.js:262-264`).
- **Fix plan:** Apply the same type allowlist to the full-config branch.
- **Status:** [ ] OPEN

### F9. P3 — Visibility-change reader cancel fires inside the server ping interval
- **Layer / Category:** Frontend — Bug
- **Location:** `app/static/app.js:980-997` vs. `src/server/conversations.rs:460-461`
- **Evidence:**
  ```text
  // app.js: cancel if no byte for >6000ms on tab return
  if (reader && lastMs && Date.now() - lastMs > 6000) { try { reader.cancel(); } catch {} }
  // conversations.rs: server pings every 12s
  _ = tokio::time::sleep(Duration::from_secs(12)) => { yield ... .event("ping") ... }
  ```
- **Failure mode:** A healthy stream idle 6–12 s (waiting on a slow tool) gets cancelled on tab return, forcing the reconnect path (`composer.js:377-415`) for no reason.
- **Fix plan:** Raise threshold above 12 s (e.g., 20 s) or align with the 16 s watchdog in `streaming.js:1020-1024`.
- **Status:** [ ] OPEN

### F10. P3 — Cancelled-UI finalize assumes the last message is the live row
- **Layer / Category:** Frontend — Bug
- **Location:** `app/static/js/tools-ui.js:315-353`
- **Evidence:**
  ```text
  const asstMsg = [...state.messages].reverse().find((m) => m.role === "assistant");
  ...
  Agy.finalizeAssistantRow?.(lastRow, asstMsg, state.messages.length - 1);
  ```
- **Failure mode:** If `state.messages` was re-rendered or a newer assistant row exists, the finalize targets the wrong index; can duplicate or misplace the regenerate/copy footer.
- **Fix plan:** Derive the index from the DOM row's position instead of `length - 1`.
- **Status:** [ ] OPEN

## 3. Clean — No Actionable Defects Found
- **Markdown/XSS:** `markdown.js` escapes before formatting, restricts links to `https?://`, escapes mermaid/code/chart sources, Mermaid `securityLevel: "strict"`. Locked by `tests/frontend/markdown_xss.test.mjs`.
- **SSE transport:** `core.js:204-256` streaming `TextDecoder`, comment/`event:`/multi-line `data:` handling, tail drain. Server `X-Accel-Buffering: no` + `Cache-Control: no-cache` (`common.rs:70-82`), SSE excluded from compression (`mod.rs:30-31`), terminal-event synthesis on trimmed history / Lagged (`conversations.rs:427-456, 472-506`).
- **Auth/CSRF:** `AuthSession` extractor on every protected handler (`common.rs:30-38`); Origin/`Sec-Fetch-Site` gate (`middleware.rs:38-72`); CSP/nosniff/frame headers (`middleware.rs:76-105`).
- **Proxy:** `/internal/llm/:token/...` loopback + constant-time token, path validation, server-side auth re-issue (`proxy.rs:49-68, 87-102`). `GET /api/health` intentionally unauthenticated and minimal.
- **Streaming cancellation (server side):** `cancel_turn` flags turn, notifies `cancel_notify`, kills background shells (`runner.rs:250-262`); OpenAI/Gemini streams select on `cancel_notify` returning `finish_reason: "cancelled"` (`llm.rs:314-326, 354-364, 546-556, 581-590`). Client `AbortController` wired through `composer.js:352-364` and `streaming.js:1406-1407`; chat-switch aborts (`conversations.js:267,343,492`).
- **Infra:** Default compose binds `127.0.0.1:8090`, drops all caps, `no-new-privileges`, `AGY_HOST_EXEC=0`; `.dockerignore` excludes `.env`, `data/`, `target/`, `tests/`; `main.rs:346-358` SIGTERM graceful shutdown + WAL checkpoint.
- **Secrets in frontend:** API keys write-only via settings (`settings.js:215-216,250-251` `has_api_key` boolean only); no `localStorage` secret storage found.

## 4. Fix Log

- **v5.10.10 (2026-12-19)** — All non-excluded findings fixed (F2/F3 excluded per user):
  - **F1 Stop race:** cancel tombstone in `AgentManager::cancel_tombstones` (`src/agent/mod.rs`, `src/agent/runner.rs`); `cancel_turn` records a 10s tombstone when no unfinished turn exists, `start_or_queue` consumes it and pre-cancels the fresh turn, `execute_single_turn` short-circuits before model load/LLM call. Regression: `tests/test_cancel_tombstone.rs`.
  - **F4 PDF sandbox:** `sandbox="allow-same-origin"` on the upload PDF preview iframe (`app/static/js/attachments.js`).
  - **F5 Thumbnail gate:** shared-file thumbnails now pass through `Agy.isSafeAssetUrl` (`app/static/js/attachments.js`).
  - **F6 HTTP timeout:** verified `AgentManager::http` uses only `connect_timeout(20s)` with no total timeout (`src/agent/mod.rs:107-110`); the 60s client in `src/main.rs` is probe/status-only, now with `connect_timeout(5s)` added for fail-fast.
  - **F7 Focus trap:** Tab cycles within the topmost `.modal-overlay` (`app/static/app.js`); Esc already closed modals (`app.js:171-193`).
  - **F8 Chart allowlist:** full Chart.js configs now require an allowlisted `type` (`app/static/js/markdown.js`); regression in `tests/frontend/app_chart_blocks.test.mjs`.
  - **F9 Visibility threshold:** tab-return reader cancel raised 6s → 20s, above the 12s server ping (`app/static/app.js`).
  - **F10 Cancelled finalize index:** `settleActiveCancelledUi` now uses `state.messages.lastIndexOf(asstMsg)` (`app/static/js/tools-ui.js`).
  - Targeted verification: `cargo fmt --check` clean; `cargo clippy --all-targets -- -D warnings` clean; `cargo test --test test_cancel_tombstone` 1 passed; full frontend `node --test tests/frontend/*.test.mjs` 120 passed.
