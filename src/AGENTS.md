# AGENTS.md (`src/`)

Rust backend rules for `agy-local-web` (Axum + Tokio + Postgres + `rust-embed`).

## Module Layout

- `agent/` — Turn runner (`runner.rs`, `runner_exec/`, `runner_approvals/`, `runner_state.rs`, `runner_context.rs`, `runner_bg.rs`, `runner_recovery.rs`), prompt/protocol modules (`prompt/`), KV-prefix transcript persistence (`transcript.rs`, `transcript/`), context hygiene & KV diagnostics (`context_hygiene.rs`, `kv_diag.rs`), LLM clients (`llm/`), SSE pubsub (`live_turn.rs`), `StreamMetaParser` & sanitization (`sanitize.rs`), loop detection (`loop_detector.rs`), summaries (`summaries.rs`), subagents (`subagents/`), workflow bridge (`workflows_bridge.rs`).
- `db/` — Postgres pool wrapper (`pg_pool.rs`, `mod.rs`), schema & idempotent migrations (`schema.rs`, v5.15.0+ Postgres-only), and domain queries (`auth`, `users`, `conversations`, `messages`, `kv_cache`, `workflows`, `subagents`, `schedules`, `library`, `recovery`, `agent_state`, `settings`, `backup`, `row_map`).
- `engines/` — Provider probing, model discovery, caps, dispatch, metrics, and lifecycle load/unload (`probe/`, `lifecycle/`).
- `llama_slots/` — `llama.cpp` KV slot save/restore/sweep and golden-prefill baking (`conversations/`, `golden/`).
- `contracts.rs` — Single source of truth for typed API request DTOs, core DB row DTOs, and `contract_specs()` (generates `app/static/js/contracts.js` and `app/static/js/types.d.ts`).
- `server/` — Axum router (`mod.rs`), CSP/headers (`middleware.rs`), static fallback (`static_assets.rs`), and domain handlers (`auth`, `conversations`, `library`, `ops`, `proxy`, `schedules`, `settings`, `subagents`, `uploads`, `workflows`, `workspace`).
- `tools/` — Native FS tools (`fs/`), path confinement (`path.rs`), approval & mutation policy (`policy.rs`), diffs (`diff/`), `update_steps`/`get_steps` state machine (`plan_steps.rs`), leaked tool-call stripping (`leaked_calls.rs`), persistent shell pool & background tasks (`shell.rs`, `shell/`).
- `auth/` — Password hashing, signed sessions, TOTP, WebAuthn RP/origin checks.
- `mcp/` — Registry, directory scanner, stdio/HTTP MCP client with TTL discovery cache (`client/`).
- Top-level: `config/`, `providers.rs`, `strata/`, `scheduler.rs`, `push.rs`, `pty.rs`, `skills.rs`, `backups/`, `extract.rs`, `workflows/`, `cache.rs`, `util/`.

## Critical Backend Invariants

- **Preserve KV-cache prefixes across turns:** `AgentManager` stores canonical OpenAI message arrays in `live_transcripts` + Postgres `live_transcript:{cid}` (`src/agent/transcript.rs`). Bookkeeping calls (`build_bookkeeping_request_body`) must keep identical `tools`, `tool_choice`, and template params as `stream_openai_step` to avoid evicting the engine's KV slot. Invalidate via `invalidate_live_transcript` on `/compact`, regenerate, reset, or delete.
- **Compaction anchors:** Never strip tool definitions, `INITIAL_REQUEST_MARKER` (`<initial_user_request>`), or later `<user_message>` blocks (`COMPACTION_PROTOCOL`).
- **Plan step indexing & drift guard:** `plan_steps.rs` uses 1-based indexes for `update_steps` operations, echoes `format_plan_status`, auto-advances `pending -> in_progress`, and injects a 1-line `[Plan sync]` nudge after 3 tool-calling steps without an `update_steps` call. Preserve backward-navigation semantics (`last_activated`).
- **Locking & panic resilience:** `Cargo.toml` sets `panic = "unwind"` in `[profile.release]`. Always lock `std::sync::Mutex` with `crate::util::lock_unpoison` rather than `.unwrap()` so a poisoned mutex never cascades. Serialize per-conversation turns and post-turn push bookkeeping via `conv_locks`.
- **Bounded memory caches:** Finished `LiveTurn` entries, background shell tasks (`BgCmdState`), session caches, uploads, and file backups rely on periodic sweeps in `src/main.rs` (`sweep_finished_turns`, `sweep_bg_tasks`, etc.). Any new in-memory map keyed by conversation/session ID must have an eviction or sweep path.
- **Security boundaries:**
  - Keep `resolve_workspace_path` confinement enforced across file read/write/list/log-stream routes (`tests/test_v537_security_fixes.rs`).
  - Maintain CSP in `src/server/middleware.rs` (`script-src 'self'`, `object-src 'none'`).
  - Compare proxy/internal secrets in constant time; keep WebAuthn `rp_id`/origin pinned.
  - Keep `server/mod.rs` compression disabled for `text/event-stream` and `application/octet-stream`.
- **Docker build constraint:** `Dockerfile` unsets `CARGO_BUILD_JOBS` because an empty inherited env var panics `cargo`.
