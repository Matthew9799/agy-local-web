# Antigravity Local Web (`agy-local-web`)

A self-hosted, mobile-friendly agentic web console for **llama.cpp (`llama-server`)**, **Ollama**, **LM Studio**, **vLLM / OpenAI / OpenRouter / any OpenAI-compatible endpoint**, **Strata**, and **Google Gemini**.

> Current release: **v5.1.1** — screenshots below captured live from the running app with Playwright (1440×900 @2x desktop, 390×844 mobile).

## Screenshots

| | |
| --- | --- |
| ![Login](docs/screenshots/01-login.jpg) | ![Chat](docs/screenshots/02-chat-main.jpg) |
| **Sign in** — session cookie, Passkeys, TOTP 2FA | **Chat** — sidebar, context meter, composer |
| ![Settings](docs/screenshots/04-settings.jpg) | ![Workflow builder](docs/screenshots/14-workflow-builder.jpg) |
| **Settings → LLM Connection** — provider switching | **Workflow builder** — level/subagent/on-error per step |
| ![Workflow list / Ops](docs/screenshots/11-ops.jpg) | ![MCP servers](docs/screenshots/13-mcp.jpg) |
| **Ops panel** — metrics, schedules, scripts | **MCP Servers** — registry with scan + import |
| ![Mobile chat](docs/screenshots/16-mobile-chat.jpg) | ![Command palette](docs/screenshots/15-command-palette.jpg) |
| **Mobile** — 390×844 phone viewport | **Command palette** — keyboard-first navigation |

<details>
<summary><b>Full tour — all 16 screenshots</b></summary>

### Login & chat

| Login | Chat |
| --- | --- |
| ![Login](docs/screenshots/01-login.jpg) | ![Chat](docs/screenshots/02-chat-main.jpg) |

Built-in auth with first-run credential generation, Passkeys (Face ID / Touch ID) and TOTP 2FA:

![Security settings](docs/screenshots/04b-settings-security.jpg)

A live conversation with the context-usage pill and per-turn file-changes cards:

![Conversation](docs/screenshots/03-conversation.jpg)

### Settings & providers

Settings → LLM Connection — switch providers, fetch models, test connectivity:

![Settings](docs/screenshots/04-settings.jpg)

MCP server registry — scan directories, import JSON, toggle per-server:

![MCP](docs/screenshots/13-mcp.jpg)

### Tools drawer

The right-side drawer packs a PTY web terminal, file browser, git diff viewer, log tail, Docker panel, artifacts and the subagent inspector:

| PTY terminal | Files |
| --- | --- |
| ![Terminal](docs/screenshots/05-terminal.jpg) | ![Files](docs/screenshots/06-files.jpg) |

| Git diff | Logs |
| --- | --- |
| ![Diff](docs/screenshots/07-diff.jpg) | ![Logs](docs/screenshots/08-logs.jpg) |

| Docker | Artifacts |
| --- | --- |
| ![Docker](docs/screenshots/09-docker.jpg) | ![Artifacts](docs/screenshots/10-artifacts.jpg) |

### Ops & agents

Ops panel — host metrics, fail2ban, cron schedules (including ⧉ workflow schedules) and script runner:

![Ops](docs/screenshots/11-ops.jpg)

Subagent Live Inspector — monitor, steer and retry delegated runs:

![Subagents](docs/screenshots/12-subagents.jpg)

### Workflows

Deterministic multi-step workflow builder — levels run in order, same-level steps run in parallel:

![Workflow builder](docs/screenshots/14-workflow-builder.jpg)

### Power features

Command palette (`Ctrl/Cmd+K`) — every action reachable from the keyboard:

![Command palette](docs/screenshots/15-command-palette.jpg)

Mobile — the full console on a 390×844 phone viewport:

![Mobile](docs/screenshots/16-mobile-chat.jpg)

</details>

## Recent Changes & Improvements
- **LLM Sidebar Conversation Summaries + Resizable Sidebar (v4.1.33)** (`app/agent_manager.py`, `app/db.py`, `app/main.py`, `app/static/app.js`, `app/static/styles.css`): Conversation rows in the left pane now show a short LLM-written summary of the discussion instead of just the first message snippet. After each turn settles, `schedule_conversation_summary()` fires a throttled, best-effort background refresh (`refresh_conversation_summary`) that builds a compact user/assistant transcript from the DB tail (`db.get_messages_for_summary` — role+content only, no JSON blob deserialization), asks the *active* provider (OpenAI-compatible or Gemini, same resolution path as push summaries) for ONE plain-text sentence capped at 160 chars, folds in the previous summary, and persists it to a new `conversations.summary` / `summary_updated_at` column. Summary-only writes deliberately do **not** bump `updated_at`, so sidebar ordering never jumps under the user. The refresh skips when fewer than 2 new messages landed since the last summary, falls back to a cleaned last-exchange line when the LLM is unreachable (the pane is never stuck on the first-message snippet), and live-pushes an SSE `summary` event to open streams (plus a post-turn list re-sync) so previews update without a reload. New `POST /api/conversations/{cid}/summary` forces a refresh. Frontend renders the preview as a 2-line clamped `.conv-summary` (tooltip = full text) under the title. The sidebar itself is now **drag-resizable**: a `#sidebar-resizer` edge handle (220–560px, double-click resets to 292px) sets a `--sidebar-w` CSS variable persisted in localStorage; below 260px the pane switches to a compact `is-narrow` mode (single-line summaries, hidden age labels), text wraps with `overflow-wrap: anywhere` + hyphenation so nothing overflows at any width, and mobile keeps its fixed overlay width. Covered by `tests/test_conversation_summaries.py` (18), `tests/frontend/app_sidebar_summary.test.mjs` (7), and `tests/e2e/test_e2e_sidebar_summary.py` (8).
- **Workflow templates & scheduled workflows (v4.1.32)** (`app/workflows.py`, `app/main.py`): save any builder plan as a reusable template (`workflow_templates` table, `/api/workflow-templates` CRUD + `/{tid}/launch`), re-launch it from the list panel's Saved templates section, or attach it to a cron schedule — a schedule carrying `steps_json` launches a fresh workflow per firing (`_execute_schedule`) and is badged ⧉ workflow in the Ops panel. Covered by `tests/test_workflows.py` (16 unit tests), `tests/test_workflow_templates.py` (9), `tests/frontend/app_workflows.test.mjs` (10), and `tests/e2e/test_e2e_workflows.py` (6).
- **Deterministic Multi-Step Agent Workflows (`app/workflows.py`, `app/main.py`, `app/static/app.js`)**: Plan 1–n agent runs as a small DAG — steps grouped into levels run in parallel, each level waits for the previous, and `{{prev}}` interpolates the prior step's result into later prompts. Each step runs directly in its own conversation or delegates to a subagent (falls back to direct turns when the Subagents feature is off), so 1-agent and n-agent plans share one code path. State lives in SQLite (`workflows` / `workflow_steps`) so running workflows survive restarts via `resume_workflows()`. Running steps can be steered mid-flight (💬 in the list panel → `POST /api/workflows/{wid}/steps/{n}/steer`), which redirects a live subagent or queues into a running direct turn, with `steer_text` persisted on the step row. The UI ships a workflow builder modal (level, subagent, on-error, retries per step), a live topbar chip with count, and a list panel with step drill-down plus steer / cancel / retry / delete actions.
- **Premium favicon / Home Screen icons + LLM-summarized push notifications (v4.1.31)**: monoline Antigravity app icons for every platform plus push notifications that summarize the finished turn with the model itself instead of raw truncation.
- **Antigravity monoline SVG icon system (v4.1.28–v4.1.30)**: every UI emoji replaced with a consistent inline-SVG icon set, including the Load/Unload model controls and per-turn file-changes cards.
- **Per-turn file-changes card & Review diff code viewer (`app/static/app.js`)**: each assistant turn gets an expandable card of the files it touched, and **Review** opens a syntax-highlighted unified-diff viewer with per-file expand/collapse and totals.
- **Stable, Source-Ranked Context Pill (`app/static/app.js`, `app/agent_manager.py`)**: The context usage bar no longer hops between messages. The pill now ranks its three writers by trust (engine > usage_log > message > sdk > estimate): lower-trust sources can't override fresher higher-trust readings, mid-turn char-based estimates only fill forward and are capped at 2× the last real reading, estimates render with a `~` prefix, compaction completion resets the anchor so the bar can legitimately drop, and sub-0.75pp width jitter plus same-band repaints are suppressed (color-band hysteresis). All state is keyed by conversation id and reset on switch/new-chat so conversations never bleed into each other. SSE `usage` events now carry an explicit `source` tag (`usage_log`/`estimate`) so the frontend can rank them. Covered by a new 5-test frontend suite (`tests/frontend/app_context_pill.test.mjs`).
- **Self-Update & Resume-Safe Container Updates (`POST /api/ops/self-update`, `scripts/self_update.sh`)**: The agent can rebuild and restart its own container after landing changes. The endpoint spawns `scripts/self_update.sh` detached on the *host* (via `nsenter` when host-exec is enabled) so the update script survives the container restart it causes. The script waits until `/api/health` reports `active_turns == 0` (so the triggering agent turn finishes first), pulls ff-only, rebuilds, recreates the container, and polls health until green. Progress is logged to `/var/log/mcp-agents/self-update.log`.
- **Persistent Shells for Faster Tool Chaining (`app/agent_manager.py`, `app/config.py`)**: Agents are now instructed to use `run_command` with `RunPersistent=true` and reuse the returned `TerminalID` via `RequestedTerminalID`, so shell env/variables survive between calls and per-call process-spawn overhead drops on multi-step tasks. A live status event reminds the UI when a persistent terminal is in play, and host-namespace routing (`nsenter`) applies to one-shot commands as before. Toggle with `agent.tool_usage_guidance` in the config.
- **Agent Notes & Secrets MCP (`/home/matt/agent_notes_mcp.py`)**: SQLite-backed durable memory for agent sessions — see feature list below.
- **Accurate Preprocessing & Compaction ETAs (`app/agent_manager.py`)**: Added `_estimate_prefill_eta` and `_estimate_compaction_eta` backed by real recorded throughput from `usage.jsonl` instead of fixed estimates.
- **Fast, Non-Bloated Manual `/compact` & Context-Drop Fix (`app/agent_manager.py`)**:
  - Cold `/compact` now uses `compact_digest` mode (capped at `min(12000, 25% of compaction_limit)`) with concise 1-line tool summaries rather than reprocessing the entire conversation history just to summarize.
  - Persists `compaction_anchor:<conversation_id>` in the DB so continuing a conversation after compaction resumes from the compacted anchor and actually reduces active context usage.
- **Live Compaction Progress & Banner UI Fixes (`app/static/index.html`, `app/static/app.js`, `app/static/styles.css`, `app/static/sw.js`)**:
  - Wired `@hooks_mod.on_compaction` (`live_compaction_hook`) to stream live compaction progress and ETA events to the UI.
  - Matched `.stream-banner` width to the chat column (`860px`), fixed text overflow inside `.compaction-banner`, and fixed vertical stacking so simultaneous prompt-processing and compaction banners never collide.

## Features
- **Multi-Provider LLM Connection Settings**: Switch between `llama.cpp`, `Ollama`, `LM Studio`, `OpenAI-Compatible` (vLLM, OpenAI, OpenRouter, Groq, DeepSeek, LiteLLM, custom), `Strata`, and `Gemini Cloud` right from **Settings → LLM Connection** with live model discovery (`↻ Fetch`) and connection testing (`⚡ Test Connection`).
- **Built-in Auth & Header Proxy**: Works seamlessly with authenticated endpoints (`Authorization: Bearer ...` and custom headers like OpenRouter's `HTTP-Referer`/`X-Title`) without needing an external proxy.
- **Full Agent Workspace**: Interleaved thinking + tool calls, inline file-edit approval (`Review file edits`), terminal-style `/` slash commands & `!cmd` inline shell execution, PTY web terminal (`xterm.js`), file browser + editor, git diff viewer, Docker panel, and one-click `.zip` backups.
- **Deterministic Agent Workflows (⧉ Workflow)**: Build 1–n step plans where same-level steps run in parallel and levels run in order. `{{prev}}` injects a previous step's result, each step can run in its own conversation or as a subagent, and per-step retries, `on-error: continue/stop`, cancel, and crash-resume-after-restart are all supported. Running steps can be **steered mid-flight** (💬 Steer in the list panel) to redirect the agent without killing the run. Save any plan as a **reusable template**, re-launch it with one click, or put it on a **cron schedule** so it runs automatically. Monitor progress live via the topbar chip and the workflow list panel.
- **Subagents & Live Inspector**: Delegate work to parallel subagent runs with max-parallelism and orchestrator-only controls; the Live Inspector drawer lets you watch each run's thread, steer it mid-flight, retry, cancel, or synthesize results.
- **Zero-Friction Security**: Built-in login, Passkeys (Face ID / Touch ID), TOTP 2FA, per-IP rate limiting, and automatic first-boot credential generation if env vars aren't set. v5.1.1 hardening: agent approval defaults to **Review** (file-modifying tools and commands require human Allow/Deny, surfaced by the Auto/Review pill in the topbar), the file browser/editor APIs are confined to configured workspaces (opt out with `AGY_FILES_UNRESTRICTED=1`), session cookies use a server-side `AGY_FORCE_SECURE_COOKIE` flag instead of the spoofable `X-Forwarded-Proto`, reverse-proxy client IP rate limiting trusts `X-Forwarded-For` only from `AGY_TRUSTED_PROXIES`, and internal proxy tokens are compared in constant time.
- **Gmail Emailer MCP**: The `emailer` server (`/home/matt/emailer_mcp.py`) exposes `send_email`, `preview_email`, `mailer_status` and `mailer_log` to agent conversations. Seeded into the MCP registry when `AGY_ENABLE_EMAILER=1`; credentials come from the host env file (`~/bin/.env` → `~/.config/audit-mailer.env`), so no secrets are stored in this repo. Not part of the portable compose file, since it depends on host-local paths.
- **Web Search MCP**: The `web_search` server (`/home/matt/web_search_mcp.py`) exposes `web_search`, `web_fetch`, `search_engines` and `search_history`, backed by a local SearXNG instance (no outbound API keys). Seeded when `AGY_ENABLE_WEB_SEARCH=1`. It resolves SearXNG per runtime context — `http://localhost:8080` on the host, `http://searxng:8080` (Docker embedded DNS) inside the container — override with `AGY_SEARXNG_URL` / `SEARXNG_URL`. Fetched web text is sanitized and marked `"untrusted": true`, and private/loopback fetches are refused unless `ALLOW_LOCAL_FETCH=1`.
- **Agent Notes & Secrets MCP**: The `agent_notes` server (`/home/matt/agent_notes_mcp.py`) gives agent conversations durable SQLite-backed memory in the same database as the app (`/data/agy_local.db`). Tools: `note_store`, `note_search` (FTS5), `note_recent`, `note_delete` for learnings and environment gotchas, plus `secret_store`, `secret_list`, `secret_get`, `secret_delete` for API keys and DB credentials — secret values are encrypted at rest with Fernet (key file `~/.config/agy-notes/secret.key`, mode 600, auto-generated; never exposed via tools) and `secret_list` reports names only. Seeded when `AGY_ENABLE_AGENT_NOTES=1`.

---

## Quick Start (60 seconds)

### Option A: `docker compose` (Recommended)
1. Save `docker-compose.portable.yml` as `docker-compose.yml` (and optionally copy `.env.example` to `.env`).
2. Start the container:
   ```bash
   docker compose up -d
   ```
3. Check the generated first-run login password (if you didn't set `AGY_WEB_PASSWORD`):
   ```bash
   docker logs agy-local-web
   ```
4. Open **`http://localhost:8090`**, sign in, click **Settings → LLM Connection**, pick your provider, click **⚡ Test Connection**, and **Save Connection**.

### Option B: Single `docker run`
```bash
docker run -d \
  --name agy-local-web \
  --restart unless-stopped \
  -p 8090:8090 \
  --add-host=host.docker.internal:host-gateway \
  -v agy_data:/data \
  -v "$PWD:/workspace" \
  -e LLM_PROVIDER=llama_cpp \
  -e LLM_BASE_URL=http://host.docker.internal:8080/v1 \
  mattlew42/agy-local-web:latest
```

---

## Provider Setup Tips

| Provider | Connection Type | Typical Base URL (from Docker) | Notes |
| --- | --- | --- | --- |
| **llama.cpp** | `llama_cpp` | `http://host.docker.internal:8080/v1` | Start `llama-server --host 0.0.0.0 --port 8080`. Supports `--api-key` and auto-detects `n_ctx` from `/props`. |
| **Ollama** | `ollama` | `http://host.docker.internal:11434/v1` | Bind Ollama with `OLLAMA_HOST=0.0.0.0`. Click **↻ Fetch** to list installed models. |
| **LM Studio** | `lm_studio` | `http://host.docker.internal:1234/v1` | Enable **Local Server** and **Serve on Local Network**. |
| **OpenAI / OpenRouter / vLLM / Groq** | `openai_compat` | `https://openrouter.ai/api/v1` | Enter your Bearer API key (and optional Extra Headers JSON). |
| **Google Gemini** | `gemini` | *(built-in)* | Enter your `GEMINI_API_KEY`. |

## Optional: Full Host Execution (Homelab Mode)
By default the container runs safely isolated against `/workspace`. If you want the agent and web terminal to run commands directly on the Linux host via `nsenter`, add `pid: host`, `privileged: true`, and `-e AGY_HOST_USER=<your-linux-user>` to your compose file.

---

## Development

- **Tests**: Rust integration tests (`cargo test`, `tests/*.rs`), Playwright e2e (`pytest tests/e2e/`, chromium — runs against the compiled Rust binary), node frontend tests (`npm test`), and a meta-test that fails CI when new interactive controls ship without e2e coverage (`tests/e2e/test_e2e_coverage.py`). The Python backend was removed in the v5.0.0 Rust rewrite; the only Python that remains is the e2e harness plus the `app/{db,auth,cache,config}` helper modules it uses to seed the test database.
- **CI**: GitHub Actions workflow `AGY Local Web CI` runs `cargo test` + the release build, the node frontend suite, and the Playwright e2e suite on every push.
- **Screenshots**: regenerate the README gallery with `scripts/capture_readme_screenshots.py` (requires a running instance and a valid `agy_local_session` cookie in `/tmp/agy_session_token.txt`), then downscale to `docs/screenshots/*.jpg`.
- **Deploy**: `POST /api/ops/self-update` (or `scripts/self_update.sh` on the host) rebuilds and recreates the container once active turns drain; `/api/build` reports the live `version` + `build_id` for verification.
