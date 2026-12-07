# Antigravity Local Web (`agy-local-web`)

A self-hosted, mobile-friendly agentic web console for **llama.cpp (`llama-server`)**, **Ollama**, **LM Studio**, **vLLM / OpenAI / OpenRouter / any OpenAI-compatible endpoint**, **Strata**, and **Google Gemini**.

## Recent Changes & Improvements
- **Deterministic Multi-Step Agent Workflows (`app/workflows.py`, `app/main.py`, `app/static/app.js`)**: Plan 1–n agent runs as a small DAG — steps grouped into levels run in parallel, each level waits for the previous, and `{{prev}}` interpolates the prior step's result into later prompts. Each step runs directly in its own conversation or delegates to a subagent (falls back to direct turns when the Subagents feature is off), so 1-agent and n-agent plans share one code path. State lives in SQLite (`workflows` / `workflow_steps`) so running workflows survive restarts via `resume_workflows()`. Running steps can be steered mid-flight (💬 in the list panel → `POST /api/workflows/{wid}/steps/{n}/steer`), which redirects a live subagent or queues into a running direct turn, with `steer_text` persisted on the step row. The UI ships a workflow builder modal (level, subagent, on-error, retries per step), a live topbar chip with count, and a list panel with step drill-down plus steer / cancel / retry / delete actions. **Workflow templates & scheduled workflows (v4.1.32)**: save any builder plan as a reusable template (`workflow_templates` table, `/api/workflow-templates` CRUD + `/{tid}/launch`), re-launch it from the list panel's Saved templates section, or attach it to a cron schedule — a schedule carrying `steps_json` launches a fresh workflow per firing (`_execute_schedule`) and is badged ⧉ workflow in the Ops panel. Covered by `tests/test_workflows.py` (16 unit tests), `tests/test_workflow_templates.py` (9), `tests/frontend/app_workflows.test.mjs` (10), and `tests/e2e/test_e2e_workflows.py` (6).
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
- **Multi-Provider LLM Connection Settings**: Switch between `llama.cpp`, `Ollama`, `LM Studio`, `OpenAI-Compatible` (vLLM, OpenAI, OpenRouter, Groq, DeepSeek, LiteLLM, custom), `Strata`, and `Gemini Cloud` right from **Settings (⚙️) → LLM Connection** with live model discovery (`↻ Fetch`) and connection testing (`⚡ Test Connection`).
- **Built-in Auth & Header Proxy**: Works seamlessly with authenticated endpoints (`Authorization: Bearer ...` and custom headers like OpenRouter's `HTTP-Referer`/`X-Title`) without needing an external proxy.
- **Full Agent Workspace**: Interleaved thinking + tool calls, inline file-edit approval (`Review file edits`), terminal-style `/` slash commands & `!cmd` inline shell execution, PTY web terminal (`xterm.js`), file browser + editor, git diff viewer, Docker panel, and one-click `.zip` backups.
- **Deterministic Agent Workflows (⧉ Workflow)**: Build 1–n step plans where same-level steps run in parallel and levels run in order. `{{prev}}` injects a previous step's result, each step can run in its own conversation or as a subagent, and per-step retries, `on-error: continue/stop`, cancel, and crash-resume-after-restart are all supported. Running steps can be **steered mid-flight** (💬 Steer in the list panel) to redirect the agent without killing the run. Save any plan as a **reusable template**, re-launch it with one click, or put it on a **cron schedule** so it runs automatically. Monitor progress live via the topbar chip and the workflow list panel.
- **Zero-Friction Security**: Built-in login, Passkeys (Face ID / Touch ID), TOTP 2FA, per-IP rate limiting, and automatic first-boot credential generation if env vars aren't set.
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
4. Open **`http://localhost:8090`**, sign in, click **⚙️ Settings → LLM Connection**, pick your provider, click **⚡ Test Connection**, and **Save Connection**.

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
