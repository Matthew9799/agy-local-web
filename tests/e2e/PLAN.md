# Antigravity Local Web — End-to-End UX Test Plan

Real-browser (headless Chromium via Playwright) UX tests against a **live**
`app.main` FastAPI server running on an isolated temp directory:

- **SQLite dummy DB**: fresh `agy_local.db` in a temp dir on every run, deleted after.
- **Mocked model, zero ML communication**: `agent_manager.Agent` is replaced with a
  `MockAgent` that streams canned `Text` / `Thought` / `ToolCall` / `ToolResult` /
  usage chunks. The real LLM endpoint is never contacted; provider status probes hit
  a local stub.
- **Every button** in `index.html` is exercised at least once (see coverage matrix
  below); core chat-area buttons are covered in happy + edge scenarios.

## Harness

| Piece | File | Role |
|---|---|---|
| Fixtures & server lifecycle | `tests/e2e/conftest.py` | temp DB per session, patched Agent, uvicorn on a free port, logged-in browser context |
| Mock model | `tests/e2e/mock_model.py` | `MockAgent` streaming scriptable chunk sequences (text/thought/tools/approvals/errors/queue) |
| Button coverage matrix | `tests/e2e/test_e2e_coverage.py` | asserts every interactive element got a real interaction, incl. popups |
| Suite 1: auth & shell | `tests/e2e/test_e2e_auth_shell.py` | login flow, logout, sidebar, topbar, status |
| Suite 2: chat core | `tests/e2e/test_e2e_chat_core.py` | send/stop/queue/approvals/stream recovery, chips, slash cmds |
| Suite 3: tools drawer | `tests/e2e/test_e2e_tools_drawer.py` | PTY, Docker, Ops, Files, Diff, Logs, Artifacts tabs |
| Suite 4: settings & modals | `tests/e2e/test_e2e_settings_modals.py` | connection, MCP, security, personas, palette, push |

## Chunk / commit order (commit + push each as CI goes green)

1. **Chunk 0 — harness**: conftest, mock model, smoke test (server boots, login works, page renders).
2. **Chunk 1** — auth & app shell.
3. **Chunk 2** — chat core (happy + edge).
4. **Chunk 3** — tools drawer tabs.
5. **Chunk 4** — settings modals & palette.
6. **Chunk 5** — button coverage matrix (meta-test proving 100% coverage).

## Button / control coverage matrix

Every `id`, `data-*` action, `.tab-btn`, `.settings-tab`, `.chip`, `.pty-key`,
`form` and dynamic control in `index.html`:

**Login view**: `#login-form` (submit), `#login-password`, `#login-totp`,
`#btn-passkey-login` (hidden-state click is a no-op guard; covered via unit tests).

**Sidebar**: `#btn-new-chat`, `#btn-close-sidebar`, `#workspace-select`,
`#workspace-custom`, `#backend-select`, `#persona-select`, `#proxy-select`,
`#idle-unload-select`, `#toggle-lightweight`, `#toggle-allow-all`,
`#toggle-outside-reads`, `#toggle-review-edits`, `#btn-open-mcp-settings`,
`#toggle-group-ws`, `#conv-search`, conversation rows (select/rename/pin/fork/delete
context actions), `#btn-security`, `#btn-logout`.

**Topbar**: `#btn-open-sidebar`, `#profile-switcher`, `#btn-cmd-palette`,
`#btn-wake`, `#btn-load`, `#btn-unload`, `#btn-notify`, `#btn-terminal`,
`#btn-refresh-status`.

**Chat**: quick `.chip`s (4), `#btn-jump-bottom`, `#btn-clear-queue`,
`#btn-toggle-live-thought`, `#btn-attach`, `#file-upload-input`, `#btn-templates`,
`#prompt-input` (Enter/Shift+Enter/ArrowUp history/slash popover), `#btn-stop`,
`#btn-send`, approval dock `.btn-allow`/`.btn-deny`, message action buttons
(copy/regenerate), tool-card `<details>` lazy-load toggle.

**Tools drawer**: 7 `.tab-btn`s + `#btn-close-tools`, PTY keys (`.pty-key` ×5),
`#btn-pty-reconnect`, `#btn-refresh-docker`, container restart action,
`#btn-refresh-ops`, schedule/fail2ban/run-script actions, `#btn-files-up`,
file rows, `#btn-preview-edit/save/cancel/ask/close`, `#btn-refresh-diff`,
`#log-source-select`, `#btn-log-toggle`, `#btn-refresh-artifacts`, artifact rows,
`#btn-artifact-copy/dl/close`.

**Command palette**: `#palette-input` (typing/filter/Enter/Escape/arrow nav).

**Settings modal**: `#btn-close-security`, 4 `.settings-tab`s,
`#conn-type`, `#btn-conn-fetch`, `#btn-conn-test`, `#btn-conn-save`,
`#btn-conn-save-profile`, `#btn-mcp-scan`, `#btn-mcp-add-toggle`,
`#mcp-search`, `#mcp-filter`, MCP add form, `#btn-mcp-add-close`,
`#btn-mcp-import-json`, `#btn-mcp-add-dir`, `#btn-passkey-register`,
`#btn-totp-setup/confirm/disable`, `#pw-form`, `#btn-revoke-others`,
`#btn-save-gemini-key`, `#persona-form`, `#btn-download-backup`,
`#btn-push-toggle`, `#btn-push-test`, template rows.

## Mock model scenarios

- Happy streaming: thought → text deltas → usage → done.
- Tool turn: ToolCall → approval_required → (allow) → ToolResult → text → done.
- Denial: ToolCall → approval → deny → assistant continues.
- Error turn: exception mid-stream → error event → message marked error.
- Queue/steering: long turn + queued follow-up → steering event → queue banner.
- Cancel: slow turn + Stop → cancelled status persisted.
- Slash commands served locally without model (`/help`, `/status`, `/context`,
  `/config`, `!<shell>` via one-shot terminal runner).

## CI integration

`ci.yml` gains a second job `e2e-ux` running
`pip install playwright && playwright install chromium --with-deps` then
`pytest tests/e2e` on the same self-hosted runner. Existing unit/JS suites are
untouched.
