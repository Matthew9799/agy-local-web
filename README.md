# Antigravity Local Web (`agy-local-web`)

A self-hosted, mobile-friendly agentic web console for **llama.cpp (`llama-server`)**, **Ollama**, **LM Studio**, **vLLM / OpenAI / OpenRouter / any OpenAI-compatible endpoint**, **Strata**, and **Google Gemini** — with a native Rust backend and a zero-build vanilla JS/CSS PWA frontend.

> Current release: **v5.6.4** (CI speedup: cargo-nextest process-per-test in parallel, CI jobs run concurrently on the self-hosted runner, warm-runner dependency skips; Rust suite 78s → 9s wall) — prior: v5.6.2 (agent runner modularization: `runner.rs` split into `runner_common` / `runner_recovery` / `runner_context` / `runner_bg` / `runner_approvals` with 23 new unit tests, flaky trusted-proxy env-var test serialized) — screenshots below captured live from the shipped app with Playwright against a sandboxed instance (`scripts/capture_readme_screenshots_e2e.py`; 1440×900 @2x desktop, 390×844 mobile).

## Screenshots

| | |
| --- | --- |
| ![Login](docs/screenshots/01-login.jpg) | ![Chat](docs/screenshots/02-chat-main.jpg) |
| **Sign in** — session cookie, Passkeys, TOTP 2FA | **Chat** — sidebar, context meter, composer |
| ![Settings](docs/screenshots/04-settings.jpg) | ![Workflow builder](docs/screenshots/14-workflow-builder.jpg) |
| **Settings → LLM Connection** — provider switching | **Workflow builder** — level/subagent/on-error per step |
| ![Ops panel](docs/screenshots/11-ops.jpg) | ![MCP servers](docs/screenshots/13-mcp.jpg) |
| **Ops panel** — metrics, schedules, scripts | **MCP Servers** — registry with scan + import |
| ![Mobile chat](docs/screenshots/16-mobile-chat.jpg) | ![Command palette](docs/screenshots/15-command-palette.jpg) |
| **Mobile** — 390×844 phone viewport | **Command palette** — keyboard-first navigation |

<details>
<summary><b>Full tour — all 16 screenshots</b></summary>

### Login & chat

| Login | Chat |
| --- | --- |
| ![Login](docs/screenshots/01-login.jpg) | ![Chat](docs/screenshots/02-chat-main.jpg) |

Built-in auth with first-run credential generation, Passkeys (Face ID / Touch ID) and TOTP 2FA — see the Settings screenshot above.

A live conversation with the persisted plan-steps card, context-usage pill and per-turn file-changes cards:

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
| ![Terminal](docs/screenshots/06-terminal.jpg) | ![Files](docs/screenshots/05-files.jpg) |

| Git diff | Logs |
| --- | --- |
| ![Diff](docs/screenshots/09-diff.jpg) | ![Logs](docs/screenshots/07-logs.jpg) |

| Docker | Artifacts |
| --- | --- |
| ![Docker](docs/screenshots/08-docker.jpg) | ![Artifacts](docs/screenshots/10-artifacts.jpg) |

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

## Features

- **Multi-Provider LLM Connection Settings**: Switch between `llama.cpp`, `Ollama`, `LM Studio`, `OpenAI-Compatible` (vLLM, OpenAI, OpenRouter, Groq, DeepSeek, LiteLLM, custom), `Strata`, and `Gemini Cloud` right from **Settings → LLM Connection** with live model discovery (`↻ Fetch`), connection testing (`⚡ Test Connection`), and dynamic reasoning levels probed from `/props`.
- **Native Rust Agent Runtime** (v5.0.0 rewrite): OpenAI-compatible + Gemini tool-calling loops with **parallel tool calls enabled by default** and concurrent tool execution, unlimited agent steps per turn, persistent shells for fast tool chaining, background command auto-wait, anti-looping detection for streamed output, and leaked `<tool_call>` XML/JSON auto-recovery.
- **Persistent Plan-Steps Task Cards**: The agent maintains a live, persisted task plan (persisted across restarts and compactions) rendered as a table card with auto-start first step, live stage updates, mid-turn overlay, and reconnect-safe state — settled cleanly even on interrupted turns.
- **Native Subagents & Live Inspector** (v5.4.x): Delegate work to parallel subagent runs with max-parallelism and orchestrator-only root tool delegation; a dedicated slim-line progress panel streams each subagent's stages live under the plan table, and the Live Inspector drawer lets you watch each run's thread, steer it mid-flight, retry, cancel, or synthesize results. Subagent chats stay out of your sidebar.
- **Interactive `ask_user` Prompts** (v5.4.2): The agent can pause mid-turn with a real question card in the chat UI (single/multi-select + free text), resolved in-turn with a push notification when you answer.
- **In-Chat File Sharing** (v5.4.4): Native `share_file` tool drops downloadable, previewable file cards directly into the conversation (reports, CSV/JSON exports, scripts, archives, images) with per-turn limits and sanitized filenames.
- **KV-Prefix-Stable Context** (v5.3.x–v5.4.x): Turn prompts preserve the canonical KV prefix across turns, push-summary bookkeeping, and cold resumes — finished turns summarize via the model itself without evicting the conversation's KV cache, so multi-turn chats stay fast. Compaction is threshold-only (no pruning or budget truncation), pins the root request, preserves later user messages verbatim, and never touches tool definitions; live compaction progress streams to the UI with real recorded-throughput ETAs.
- **Full Agent Workspace**: Interleaved thinking + tool calls, inline file-edit approval (`Review file edits`) with backup-before-write, terminal-style `/` slash commands & `!cmd` inline shell execution, PTY web terminal (`xterm.js`), file browser + editor, git diff viewer, Docker panel, uploaded-file cards (PDF/Office/code/images with text extraction + in-app viewer), one-click `.zip` backups.
- **Deterministic Agent Workflows (⧉ Workflow)**: Build 1–n step plans where same-level steps run in parallel and levels run in order. `{{prev}}` injects a previous step's result, each step can run in its own conversation or as a subagent, and per-step retries, `on-error: continue/stop`, cancel, and crash-resume-after-restart are all supported. Running steps can be **steered mid-flight** (💬 Steer in the list panel). Save any plan as a **reusable template**, re-launch it with one click, or put it on a **cron schedule** so it runs automatically.
- **Automations Hub**: Floating pill, auto-resume of interrupted work, large-file support, drag-drop conversations, and shared skills (v4.2.0).
- **Zero-Friction Security** (v5.1.1 + v5.3.7 + v5.4.9 hardening): Built-in login, Passkeys (Face ID / Touch ID), TOTP 2FA, per-IP rate limiting, agent approval defaults to **Review** (file-modifying tools and commands require human Allow/Deny via the Auto/Review pill), file APIs confined to configured workspaces, path-confinement on log streams and file listing, CSP `script-src 'self'`, SVG attachment sanitization, WebAuthn origin pinning, constant-time internal token comparison, upload size caps, session-cookie `Secure` flag via server config, `X-Forwarded-For` trusted only from `AGY_TRUSTED_PROXIES`, bounded caches (bg tasks/turns/sessions/uploads) and `panic=unwind` so a poisoned task can never take the server down.

  > **Escape hatch — `AGY_FILES_UNRESTRICTED`:** setting this env var disables file-API workspace confinement and serves any absolute path over HTTP. It exists only for fully trusted environments (the server logs a loud startup WARN when it is set). Do not enable it on anything internet-reachable or shared.
- **Out-of-Band Chat Titles**: Conversation titles and summaries are generated by a hidden one-shot LLM call rendered live in the sidebar — no inline metadata tags in chat, no stray post-turn calls evicting KV, and sidebar rows show LLM-written summaries with a drag-resizable pane.
- **LLM-Summarized Push Notifications**: Finished turns notify with a model-written one-sentence summary (thinking disabled, think-tags stripped, warm KV prefix reused) instead of raw truncation; duplicate PWA notifications deduplicated.
- **Automatic Container Updates**: The `agy-local-web` container reloads automatically — scoped Watchtower polls the Docker Hub image on a 5-minute interval and recreates the container when a newer image is published by CI. `/api/build` and `/api/health` report the live `version` + `build_id`.
- **Gmail Emailer MCP**: The `emailer` server (`/home/matt/emailer_mcp.py`) exposes `send_email`, `preview_email`, `mailer_status` and `mailer_log` to agent conversations. Seeded into the MCP registry when `AGY_ENABLE_EMAILER=1`; credentials come from the host env file, so no secrets are stored in this repo.
- **Web Search MCP**: The `web_search` server (`/home/matt/web_search_mcp.py`) exposes `web_search`, `web_fetch`, `search_engines` and `search_history`. Seeded when `AGY_ENABLE_WEB_SEARCH=1`. Two backends, selected per call with `backend="auto"|"tavily"|"searxng"` (or `WEB_SEARCH_DEFAULT`): local SearXNG (no outbound API keys, curated engine pool `brave,bing,wikipedia` — callers can override per call or via `SEARXNG_ENGINES`; engines suspended from this egress IP (google, google cse, qwant) or `inactive` upstream (mojeek, startpage) are excluded; see [`docs/searxng-settings.yml`](docs/searxng-settings.yml) for the matching SearXNG `settings.yml` overrides) and the Tavily Search/Extract API. The default backend is Tavily, configured via `TAVILY_API_KEY` env (forwarded into the MCP child by the registry seed) or `~/.tavily/config.json` (the `tvly login` location) when that file is visible on the mounted home dir; `backend=auto` selects Tavily when a key is configured and SearXNG otherwise, `backend=searxng` forces the local instance, and `WEB_SEARCH_DEFAULT` changes the default without a code change. Fetched web text is sanitized and marked `"untrusted": true`, and private/loopback fetches are refused unless `ALLOW_LOCAL_FETCH=1`.
- **Agent Notes & Secrets MCP**: The `agent_notes` server (`/home/matt/agent_notes_mcp.py`) gives agent conversations durable SQLite-backed memory in the same database as the app. Tools: `note_store`, `note_search` (FTS5), `note_recent`, `note_delete`, plus `secret_store`, `secret_list`, `secret_get`, `secret_delete` — secret values are encrypted at rest with Fernet (auto-generated 0600 key file, never exposed via tools). Seeded when `AGY_ENABLE_AGENT_NOTES=1`.

---

## Quick Start (60 seconds)

### Option A: `docker compose` (Recommended)
1. `docker compose up -d` (the default `docker-compose.yml` is the safe, isolated portable stack; for the privileged homelab deployment use `docker compose -f docker-compose.homelab.yml up -d`).
2. Start the container:
   ```bash
   docker compose up -d
   ```
3. If you did not set `AGY_WEB_PASSWORD` (or `AGY_WEB_PASSWORD_HASH`), a random password is generated on first boot and written to `initial_password.txt` inside the data volume — read it with:
   ```bash
   docker exec agy-local-web cat /data/initial_password.txt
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

The `mattlew42/agy-local-web` image on Docker Hub is published automatically by CI (`.github/workflows/docker-publish.yml`) on every push to `main` — tagged with the `Cargo.toml` version and `latest`.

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

## API Compatibility Notes

- The legacy `/api/security/*` and `/api/auth/passkey/*` routes are **deprecated v4.2.7 compatibility shims**. The canonical surface is `/api/auth/*` (sessions, password, TOTP) and `/api/auth/passkeys/*` (passkeys). The shims exist only for old bookmarks/scripts and are scheduled for removal in a future major release — do not build new integrations against them.

---

## Development

- **Tests**: Rust integration tests (`cargo test --locked -- --test-threads=1`), Playwright e2e (`pytest tests/e2e/`, chromium — runs against the compiled Rust binary with a scripted mock LLM), node frontend tests (`npm test`), and a meta-test that fails CI when new interactive controls ship without e2e coverage (`tests/e2e/test_e2e_coverage.py`).
- **CI**: GitHub Actions on the self-hosted runner — `AGY Local Web CI` runs clippy + tests + release build and the Playwright e2e suite on every push; `Publish Docker Image` builds and pushes the Docker Hub image on every push to `main`.
- **Screenshots**: regenerate the README gallery with `scripts/capture_readme_screenshots_e2e.py` (boots a sandboxed instance + mock LLM, seeds a demo conversation, captures all 16 surfaces — no production instance or credentials needed), then convert PNG → JPG.
- **Deploy**: The container updates automatically via scoped Watchtower (5-minute poll of the Docker Hub image published by CI); `/api/build` reports the live `version` + `build_id` for verification.