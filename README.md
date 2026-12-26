<div align="center">

# Antigravity Local Web (`agy-local-web`)

**Your self-hosted, mobile-friendly cockpit for running real autonomous agents against local or cloud LLMs.**

Fast Rust runtime · Postgres state · Zero-build PWA · KV-cache-faithful prompting · Strict end-to-end contracts

[![CI](https://github.com/Matthew9799/agy-local-web/actions/workflows/ci.yml/badge.svg)](https://github.com/Matthew9799/agy-local-web/actions/workflows/ci.yml)
[![Docker Publish](https://github.com/Matthew9799/agy-local-web/actions/workflows/docker-publish.yml/badge.svg)](https://github.com/Matthew9799/agy-local-web/actions/workflows/docker-publish.yml)
[![Version](https://img.shields.io/badge/version-5.24.1-3b82f6)](https://github.com/Matthew9799/agy-local-web/releases)
[![Backend](https://img.shields.io/badge/backend-Rust%20%2B%20Axum%20%2B%20Postgres-orange)](Cargo.toml)
[![Frontend](https://img.shields.io/badge/frontend-Zero--build%20PWA-22c55e)](app/static/)
[![Tests](https://img.shields.io/badge/tests-285%20Rust%20%7C%20168%20JS%20%7C%20112%20E2E-10b981)](#testing-coverage--quality-gates)
[![JS Coverage](https://img.shields.io/badge/JS%20line%20coverage-86.9%25-16a34a)](#testing-coverage--quality-gates)

[Quick Start](#quick-start-60-seconds) · [Screenshots](#screenshots) · [Why It Exists](#why-this-exists) · [How It Works](#how-it-works) · [Testing & Coverage](#testing-coverage--quality-gates) · [Security](#security-by-default)

</div>

---

## Why This Exists

Running capable coding and ops agents shouldn't mean choosing between a locked-down cloud SaaS, a fragile Python wrapper, or squinting at a terminal over SSH from your phone.

**`agy-local-web`** gives you one cohesive, self-hosted workspace that works equally well on a local `llama.cpp` server, Ollama, LM Studio, vLLM, OpenRouter, any OpenAI-compatible endpoint, Strata, or Google Gemini:

- **Actually fast on local hardware:** Multi-turn conversations keep a byte-stable KV-cache prefix across turns, bookkeeping calls, compaction, and cold resumes — backed by a 16-scenario KV-prefix invariance test harness so regressions fail CI instead of quietly tanking your prompt-processing speed.
- **Built like a real ops console, not just a chat box:** Persistent plan cards, parallel subagents with a live inspector, deterministic multi-level workflows, interactive `ask_user` prompts, in-chat file sharing, PTY web terminal, file editor, git diffs, Docker controls, log tailing, and cron schedules all live in one installable PWA.
- **Zero-build simplicity, serious engineering underneath:** A single Rust binary (~53.6k LOC) backed by Postgres serves a vanilla JS/CSS frontend (~11.3k LOC JS + ~2.7k LOC CSS, no bundler, no transpiler) with strict CSP, vendored & checksum-pinned assets, and auto-generated typed API contracts bridging Rust, Postgres, and JavaScript.

---

## Screenshots

Captured directly from the live app via Playwright against a sandboxed instance (`1440×900` desktop @2x, `390×844` mobile).

| | |
| :---: | :---: |
| ![Chat Console](docs/screenshots/02-chat-main.jpg) | ![Active Conversation](docs/screenshots/03-conversation.jpg) |
| **Chat Console** — sidebar summaries, context pill, composer | **Active Conversation** — live plan steps & file-change cards |
| ![Workflow Builder](docs/screenshots/14-workflow-builder.jpg) | ![Subagent Inspector](docs/screenshots/12-subagents.jpg) |
| **Workflow Builder** — staged DAG steps, retries, cron schedules | **Subagent Live Inspector** — parallel workers, steer & retry |
| ![Ops Panel](docs/screenshots/11-ops.jpg) | ![MCP Registry](docs/screenshots/13-mcp.jpg) |
| **Ops Panel** — metrics, fail2ban, scripts, scheduled jobs | **MCP Servers** — directory scan, JSON import, toggles |
| ![Command Palette](docs/screenshots/15-command-palette.jpg) | ![Mobile View](docs/screenshots/16-mobile-chat.jpg) |
| **Command Palette** — `Ctrl/Cmd+K` keyboard-first nav | **Mobile PWA** — full console on a `390×844` viewport |

<details>
<summary><b>Browse the full 16-screenshot tour</b></summary>

### Auth & Core Chat
| Sign In | Chat Main |
| :---: | :---: |
| ![Login](docs/screenshots/01-login.jpg) | ![Chat](docs/screenshots/02-chat-main.jpg) |

Built-in auth with first-boot random password generation, Passkeys (Face ID / Touch ID), and TOTP 2FA.

![Conversation](docs/screenshots/03-conversation.jpg)

### Providers & MCP Tooling
| LLM Connection Settings | MCP Server Registry |
| :---: | :---: |
| ![Settings](docs/screenshots/04-settings.jpg) | ![MCP](docs/screenshots/13-mcp.jpg) |

### Right-Side Workspace Drawer
| PTY Web Terminal | File Browser & Editor |
| :---: | :---: |
| ![Terminal](docs/screenshots/06-terminal.jpg) | ![Files](docs/screenshots/05-files.jpg) |

| Git Diff Viewer | Live Log Tail |
| :---: | :---: |
| ![Diff](docs/screenshots/09-diff.jpg) | ![Logs](docs/screenshots/07-logs.jpg) |

| Docker Controls | Saved Artifacts |
| :---: | :---: |
| ![Docker](docs/screenshots/08-docker.jpg) | ![Artifacts](docs/screenshots/10-artifacts.jpg) |

### Automation, Delegation & Power Features
| Ops & Cron Schedules | Subagent Inspector |
| :---: | :---: |
| ![Ops](docs/screenshots/11-ops.jpg) | ![Subagents](docs/screenshots/12-subagents.jpg) |

| Workflow Builder | Command Palette | Mobile Chat |
| :---: | :---: | :---: |
| ![Workflow builder](docs/screenshots/14-workflow-builder.jpg) | ![Command palette](docs/screenshots/15-command-palette.jpg) | ![Mobile](docs/screenshots/16-mobile-chat.jpg) |

</details>

---

## What You Get

### Agent Runtime That Actually Finishes Work
- **Multi-provider freedom:** Switch between `llama.cpp`, `Ollama`, `LM Studio`, `OpenAI-Compatible` (vLLM, OpenAI, OpenRouter, Groq, DeepSeek, LiteLLM, custom), `Strata`, and `Google Gemini` live in **Settings → LLM Connection** with model discovery (`↻ Fetch`), live connection tests, and probed reasoning levels.
- **Parallel tool execution & persistent shells:** Concurrent tool calling, persistent shell sessions for snappy chaining, bounded blocking-pool concurrency, background command auto-wait, loop detection, and leaked `<tool_call>` recovery.
- **Tiered, KV-cache-safe prompting:** Static immutable core prefix, conditional semi-static capability modules, and late-bound volatile envelope — paired with model-class profiles for frontier reasoning, fast non-reasoning, and quantized local models.
- **Threshold-only compaction:** Never quietly drops tool definitions or your root prompt. Keeps later user messages verbatim, tracks real compaction throughput for live ETAs, and preserves warm KV state across post-turn title/summary bookkeeping.
- **Plan steps, `ask_user`, and `share_file`:** Persisted task plan cards survive restarts and compactions; `ask_user` pauses mid-turn for crisp single/multi-select or free-text input; `share_file` drops downloadable, previewable artifacts directly in chat.

### Subagents & Deterministic Workflows
- **Parallel subagents:** Delegate scoped tasks to background worker runs with configurable parallelism and an orchestrator-only mode. Watch every worker live in the inspector, steer it mid-flight, retry, cancel, or synthesize results — without cluttering your sidebar.
- **Multi-level workflows:** Define steps grouped into sequential levels where same-level steps run in parallel. Pass prior outputs with `{{prev}}`, choose per-step retries and `on-error` policies (`stop` / `continue`), steer running steps live, save reusable templates, and attach cron schedules.

### Complete Self-Hosted Workspace
- **Built-in tooling:** Slash commands, inline `!cmd` shell execution, `xterm.js` PTY terminal, confined file browser & editor, git diff viewer, Docker container panel, live log tailing, PDF/Office/code/image upload viewers, charts & Mermaid rendering, and one-click `.zip` backups.
- **Out-of-band UX polish:** Sidebar titles and summaries are generated out-of-band without polluting chat history or busting KV cache. Finished turns send deduplicated Web Push notifications with one-sentence LLM summaries.
- **Zero-touch auto-updates:** Pushes to `main` flow through CI → Docker Hub (`mattlew42/agy-local-web:latest` + version tag) → Watchtower polling every 5 minutes, with live version/build verification at `/api/health` and `/api/build`.

### Optional Built-In MCP Integrations
| Server | Env Gate | What It Adds |
| --- | --- | --- |
| **Web Search** (`web_search_mcp.py`) | `AGY_ENABLE_WEB_SEARCH=1` | `web_search`, `web_fetch`, `search_engines`, `search_history` over Tavily and/or local SearXNG (`docs/searxng-settings.yml`). Marks external content `"untrusted": true`, strips control chars, restricts URLs to `http(s)`, and blocks private/loopback fetches by default. |
| **Agent Notes & Secrets** | `AGY_ENABLE_AGENT_NOTES=1` | Persistent notes (`note_store`, `note_search`, `note_recent`, `note_delete`) and encrypted-at-rest secret storage (`secret_*`). |
| **Gmail Emailer** | `AGY_ENABLE_EMAILER=1` | `send_email`, `preview_email`, `mailer_status`, `mailer_log` wired via host env credentials (zero secrets in repo). |

---

## How It Works

```mermaid
flowchart LR
    UI["Vanilla JS PWA (Zero-Build)"] -->|HTTP + SSE + WebSocket| API["Rust / Axum Server"]
    API --> Contracts["Typed DTOs (contracts.rs)"]
    Contracts --> DB["Postgres Pool (20 Tables)"]
    API --> Runtime["Agent Runtime (Tools, Plans, Subagents, Workflows)"]
    Runtime --> Prompt["Tiered Prompt Assembler (KV-Prefix Safe)"]
    Prompt --> LLM["llama.cpp / Ollama / LM Studio / OpenAI / Gemini / Strata"]
    Runtime --> MCP["MCP Clients (stdio / HTTP)"]
    Runtime --> Shell["Confined FS & PTY / Shell Pool"]
```

- **One source of truth for contracts:** `src/contracts.rs` defines **38 canonical API & DB specs** (request DTOs with `#[serde(deny_unknown_fields)]`, `OptionalJson<T>` for empty-vs-invalid JSON distinction, and core row DTOs). Both `app/static/js/contracts.js` and `app/static/js/types.d.ts` are **auto-generated** from Rust and checked byte-for-byte in CI (`make gen-contracts`).
- **Predictable state & concurrency:** Postgres stores all 20 application tables with idempotent startup migrations verified against frozen legacy schema snapshots. Global turn caps (`AGY_MAX_CONCURRENT_TURNS`), bounded blocking-tool semaphores, `PgPool` queue-saturation metrics, and periodic memory sweeps keep the server steady under load.

---

## Quick Start (60 seconds)

### Option A: `docker compose` (Recommended)
```bash
docker compose up -d
```
If you didn't set `AGY_WEB_PASSWORD` (or `AGY_WEB_PASSWORD_HASH`), a random password is generated on first boot:
```bash
docker exec agy-local-web cat /data/initial_password.txt
```
Open **`http://localhost:8090`**, sign in, head to **Settings → LLM Connection**, pick a provider, hit **⚡ Test Connection**, and save.

*(For privileged host execution via `nsenter`, see `docker-compose.homelab.yml` — the default `docker-compose.yml` stays isolated to `/workspace`.)*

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

### Provider Quick Reference

| Provider | Connection Type | Typical Base URL (from Docker) | Notes |
| --- | --- | --- | --- |
| **llama.cpp** | `llama_cpp` | `http://host.docker.internal:8080/v1` | Auto-detects `n_ctx` and reasoning options via `/props`. |
| **Ollama** | `ollama` | `http://host.docker.internal:11434/v1` | Bind with `OLLAMA_HOST=0.0.0.0`; click **↻ Fetch** for models. |
| **LM Studio** | `lm_studio` | `http://host.docker.internal:1234/v1` | Enable **Local Server** + **Serve on Local Network**. |
| **OpenAI / OpenRouter / vLLM / Groq** | `openai_compat` | `https://openrouter.ai/api/v1` | Supports Bearer API keys and custom extra headers JSON. |
| **Google Gemini** | `gemini` | *(built-in)* | Supply `GEMINI_API_KEY`. |
| **Strata** | `strata` | *(configured in UI)* | Supports wake/load/unload lifecycle hooks. |

---

## Security by Default

- **Auth & sessions:** Built-in credentials, Passkeys (WebAuthn with origin pinning), TOTP 2FA, PBKDF2 password hashing, HMAC-signed cookies, per-IP rate limiting, and `AGY_TRUSTED_PROXIES` CIDR validation.
- **Browser & content safety:** Strict CSP (`script-src 'self'`, `object-src 'none'`), vendored **DOMPurify 3.2.4** with fail-closed `sanitizeHtml`, SHA-256 `VENDOR_CHECKSUMS.sha256` verification, and SVG hardening.
- **Backend & agent guardrails:** Default **Review** approval mode for mutations/commands, canonicalized path confinement across file/log routes, SSRF DNS-pinning for outbound fetches, constant-time loopback-only internal proxy tokens, `process_group(0)` timeout kills, and `panic = "unwind"` resilience.
- **Observability:** Root-gated `GET /api/metrics` exposing turn saturation, blocking-pool permits, `PgPool` queue pressure, and uptime; static assets serve SHA-256 `ETag` with conditional `304 Not Modified`.

See [`docs/THREAT_MODEL.md`](docs/THREAT_MODEL.md) for the full threat model and trust boundaries.

> **Heads up on `AGY_FILES_UNRESTRICTED`:** Enabling it disables workspace path confinement over HTTP. Only ever use it on a private, fully trusted single-user host.

---

## Testing, Coverage & Quality Gates

This repo takes automated verification seriously — both locally (`make check-fast` / `make check-full`) and on every push in [`.github/workflows/ci.yml`](.github/workflows/ci.yml).

| Layer | Current Suite | What It Enforces |
| --- | --- | --- |
| **Rust Integration & Unit** | **285 passing** (`23` suites, `cargo nextest`) | Router, auth, multi-user isolation, Postgres pool/queries, prompt hygiene, **16 parallel KV-prefix invariance tests** (Mock `llama.cpp`), legacy schema upgrade migrations, and strict API/DB contracts (`422` on wrong types & unknown keys). |
| **Frontend JS Unit & Coverage** | **168 passing** (`28` suites, `node --test` + `jsdom`) | **86.9% lines · 75.3% functions · 64.9% branches** (`c8` enforced floor: `80% / 70% / 60%`), real DOMPurify XSS tests, `innerHTML` sink tripwire, `Agy.typedApi` adoption ratchet, and full Service Worker coverage. |
| **UI & Playwright E2E** | **112 E2E** (`15` suites) + **18 Python unit/UI** | Live Rust binary + isolated Postgres + scripted mock LLM. Global assertions fail on any uncaught `pageerror` or **CSP violation**, plus static button-coverage gate (`test_e2e_coverage.py`) and cache-buster parity (`?v=99`). |
| **Static, Supply-Chain & Standards** | `check_repo_standards.py` + strict `clippy` + `eslint` | Zero-dep secret scan, version parity (`Cargo.toml` ↔ `package.json`), `AGENTS.md` doc-drift checks, `audit.toml` review-date stamps, `unwrap`/`unsafe`/prompt/JS-bundle ceilings, `60 MiB` binary ceiling, `cargo-audit`, `npm audit --audit-level=high`, and `// SAFETY:` enforcement on every `unsafe` block. |

### Measured JS Coverage (`app/static/js/`)
| Metric | Current | Enforced CI Floor |
| --- | :---: | :---: |
| **Lines / Statements** | **86.89%** | `80%` |
| **Functions** | **75.28%** | `70%` |
| **Branches** | **64.86%** | `60%` |

### Releases & Deployment
- **Current version:** **`v5.24.1`** (version-synced across `Cargo.toml` and `package.json`; published Docker tags carry both `:<version>` and `:latest`).
- **Release flow:** Push to `main` → `AGY Local Web CI` (full suite + `ci` release build) → `Publish Docker Image` (tarball export + mandatory Trivy CRITICAL scan before push + isolated Buildx push + registry-side `:latest` promotion) → Watchtower polls every 5 minutes and swaps the live container cleanly.
- Browse past milestones in [GitHub Releases](https://github.com/Matthew9799/agy-local-web/releases).

---

## Developer Workflows

```bash
make install-hooks   # enable .githooks/pre-commit (standards, secrets, fmt, JS/Py syntax)
make check-fast      # standards + fmt + strict clippy + eslint + JS tests/coverage + Python checks
make check-full      # check-fast + parallel cargo nextest (requires AGY_PG_URL / AGY_PG_TEST_URL)
make gen-contracts   # regenerate app/static/js/contracts.js & types.d.ts from src/contracts.rs
```

### Other Useful Commands
- **KV-prefix test harness:** `./scripts/run_kv_suite.sh` (parallel mock) or `./scripts/run_kv_suite.sh --live http://host:port/v1 [model]` against a dedicated test `llama-server`.
- **Regenerate README screenshots:** `.venv/bin/python scripts/capture_readme_screenshots_e2e.py` (boots a sandboxed app + mock LLM — zero prod credentials needed).
- **Agent instructions:** See [`AGENTS.md`](AGENTS.md) (`CLAUDE.md` symlinked) plus scoped guides in [`src/AGENTS.md`](src/AGENTS.md), [`app/static/AGENTS.md`](app/static/AGENTS.md), and [`tests/AGENTS.md`](tests/AGENTS.md).

---

<div align="center">
<sub>Built with Rust, Postgres, vanilla web standards, and an unhealthy respect for green CI.</sub>
</div>
