# Threat Model — agy-local-web

Companion to the security hardening notes in `AGENTS.md`. This documents what the app
is designed to defend against, what it explicitly does NOT defend against, and where
the remaining attack surface lives. Keep this file updated whenever a new tool,
provider, or execution mode is added.

## Deployment Assumptions

| Mode | Trust boundary | Notes |
| --- | --- | --- |
| Default Docker (`docker-compose.yml`, isolated) | Container is the boundary. Agent file/shell work is confined to `/workspace` and configured workspaces. | Recommended. |
| Homelab mode (`pid: host` + `privileged: true` + `AGY_HOST_USER`) | **No boundary.** `nsenter --target 1` gives the agent and web terminal root-equivalent host execution. | Opt-in footgun. Only enable on machines you would fully entrust to an autonomous shell operator. There is no command allowlist in this mode — treat any prompt-injection success as host compromise. |

## Asset Inventory

- Session cookies (HMAC-SHA256 signed, `HttpOnly`, `SameSite=Lax`, optional `Secure`), TOTP secrets, passkey credentials, VAPID keys, push subscriptions, and provider API keys (AES-256-GCM encrypted at rest in Postgres `settings`, keyed via HKDF from `AGY_WEB_SECRET` / `.agy_web_secret`; secrets in the notes MCP are Fernet-encrypted). Protect the `/data` volume, Postgres, and `AGY_WEB_SECRET` accordingly.
- Workspace files (protected by pre-write backups and the approval gate).
- The host itself in Homelab mode (see above).
- Conversation history and live transcripts (contain whatever the LLM saw, including fetched web content).

## Primary Threat: Prompt Injection → Tool Execution

The dominant realistic attack is not network-level; it is untrusted text steering the
agent into harmful tool calls. Vectors, in rough order of severity:

1. **Fetched web content** (`web_search`/`web_fetch` MCP, attachments, uploaded PDFs/Office docs). Fetched text is marked `"untrusted": true` and sanitized by the MCP, and private/loopback fetches are refused unless `ALLOW_LOCAL_FETCH=1` — but sanitization does not neutralize instructions embedded for the model.
2. **Workspace file contents** the agent reads (a repo containing adversarial comments/READMEs is an injection source).
3. **MCP server responses** (third-party servers are effectively remote code + remote prompt sources).

### Current mitigations

- File-modifying tools and shell commands require human **Allow/Deny** under the default `standard` approval mode (`src/tools/policy.rs`); `Review file edits` adds diff review with backup-before-write.
- File APIs and agent tools are confined to configured workspaces (`src/tools/path.rs`, strict partial canonicalization with symlink traversal limits, regression-tested).
- Subagents cannot `ask_user` or `share_file` directly; orchestrator-only mode strips direct tools.
- `web_fetch` refuses private/loopback hosts by default.

### Known residual risks (accepted, documented)

- `allow_all_tools` / `allow_outside_reads` are per-conversation booleans (`allow_all_tools` switches the turn into `yolo` approval mode). They are only settable by an authenticated user via the conversations API — they are **not** exposed as agent tools — but any future tool that can flip them would dissolve the approval gate. Do not add such a tool without re-reviewing this document.
- `invoke_subagent` is classified read-only in `policy.rs` (a read-only subagent auto-approves). A read-only worker still executes shell/read tools inside its workspace; it cannot edit files, prompt the user, or share files. Revisit if subagent tool surface grows.
- Approval prompts time out to **deny** after 300s (questions: 600s, skipped with guidance). Deny-by-default is intentional.
- In Homelab mode the approval gate is the only line of defense; a user inattentive to prompts is the weak link.
- CSP `connect-src` allows the bare `ws:`/`wss:` schemes so the terminal WebSocket keeps working across browsers (CSP3 `'self'` is not reliably matched against same-host `ws://` URLs). The practical attack path — injecting script that opens such a socket — is already blocked by `script-src 'self'`; re-tighten if the terminal ever moves off `location.host`.

## Network & Web Surface

- Multi-user built-in auth (`root` and `user` roles): first-run generated password, PBKDF2-SHA256 hashes (600,000 iterations; plaintext `AGY_WEB_PASSWORD` promoted to hash in DB), per-IP rate limiting, constant-time token comparison, WebAuthn origin pinning, TOTP.
- CSRF: mutating methods are gated by `Sec-Fetch-Site` + `Origin` checks (`src/server/middleware.rs`); `X-Forwarded-For` is honored only from `AGY_TRUSTED_PROXIES`.
- CSP `script-src 'self'`; no inline scripts; SVG attachment sanitization; upload size caps; `DefaultBodyLimit` 4 MiB; bounded caches; `panic=unwind` so a panicking task cannot take the server down. Version/build metadata is only exposed via the authenticated `/api/build`; the unauthenticated `/api/health` liveness probe carries no version info (v5.5.9).
- Session token format is bespoke (base64url JSON + HMAC). This is a deliberate zero-dependency choice; if it ever needs audit bandwidth, migrate to a maintained session crate rather than extending the format.

## Explicit Non-Goals

- Malicious-MCP-server containment (registry is root-curated; enabling a server is an act of trust).
- Defense against a compromised host or a hostile reverse proxy in front of the app.
- Full multi-tenant OS/kernel sandboxing (multi-user app-level ownership isolation is enforced for conversations, messages, artifacts, workflows, subagents, uploads, shared files, and ShellPool).