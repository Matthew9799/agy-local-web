import test from "node:test";
import assert from "node:assert/strict";
import { mountApp, sseBody } from "./helpers.mjs";

const okJson = (obj, status = 200) => ({
  ok: status >= 200 && status < 300,
  status,
  headers: { get: () => "application/json" },
  json: async () => obj,
  text: async () => JSON.stringify(obj),
});

test("login view, TOTP step, and passkey login", async () => {
  const ctx = mountApp({ authed: false });
  try {
    await ctx.flush();
    const doc = ctx.document;
    assert.equal(doc.getElementById("login-view").classList.contains("hidden"), false);

    // Trigger TOTP step
    ctx.setRoute("POST /api/auth/login", () => okJson({ detail: "2FA code required", totp_required: true }, 401));
    doc.getElementById("login-user").value = "matt";
    doc.getElementById("login-pass").value = "secret";
    doc.getElementById("login-form").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush();
    assert.equal(doc.getElementById("login-totp-wrap").classList.contains("hidden"), false);

    // Passkey login
    ctx.setRoute("POST /api/auth/passkey/login/options", () => okJson({ challenge: "AAEC", challenge_id: "ch1", allowCredentials: [{ id: "AQID", type: "public-key" }] }));
    ctx.setRoute("POST /api/auth/passkey/login/verify", () => okJson({ ok: true }));
    ctx.setRoute("GET /api/auth/me", () => okJson({ authenticated: true, username: "matt", totp_enabled: false, gemini_configured: true }));
    doc.getElementById("btn-passkey-login").click();
    await ctx.flush(20);
    assert.equal(doc.getElementById("login-error").classList.contains("hidden"), true);
    assert.equal(doc.getElementById("app-view").classList.contains("hidden"), false);
  } finally {
    ctx.cleanup();
  }
});

test("boot, conversations, SSE streaming, tool approval, and prompt actions", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    assert.equal(doc.getElementById("app-view").classList.contains("hidden"), false);
    assert.ok(doc.getElementById("messages").textContent.includes("Done"));

    // Send prompt with full SSE stream including approval_required
    let chatDone = false;
    ctx.setRoute("POST /api/conversations/c1/chat", () => {
      chatDone = true;
      return {
        ok: true,
        status: 200,
        headers: { get: () => "text/event-stream" },
        body: sseBody([
          ["start", { user_message_id: "u9", assistant_message_id: "a9", prompt: "Test" }],
          ["title", { title: "Updated Title" }],
          ["status", { stage: "connecting", detail: "Connecting...", progress: 20, eta_secs: 2 }],
          ["compaction", { active: true, mode: "auto", eta_secs: 5, detail: "Compacting..." }],
          ["compaction", { active: false, mode: "auto", done: true, old_tokens: 50000, new_tokens: 1200 }],
          ["thought", { delta: "Thinking..." }],
          ["tool_call", { id: "tc1", name: "write_file", args: { path: "/workspace/a.txt" }, status: "running" }],
          ["approval_required", { approval_id: "ap1", name: "write_file", args: { path: "/workspace/a.txt" }, kind: "file_edit", diff: "@@ -1 +1 @@\n-old\n+new" }],
          ["approval_resolved", { approval_id: "ap1", approved: true }],
          ["tool_result", { id: "tc1", name: "write_file", status: "done", result: "ok" }],
          ["usage", { prompt_tokens: 2400, completion_tokens: 80, context_native: 65536, predicted_per_second: 50, secs: 0.9 }],
          ["text", { delta: "Hello from **agent**!" }],
          ["done", { message_id: "a9", stop_reason: "end_turn" }],
        ]),
      };
    });
    ctx.setRoute("GET /api/conversations/c1", () =>
      okJson({
        conversation: { id: "c1", title: chatDone ? "Updated Title" : "First Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] },
        messages: chatDone
          ? [{ id: "u9", role: "user", content: "Build tests", status: "done", tools: [] }, { id: "a9", role: "assistant", content: "Hello from **agent**!", status: "done", tools: [] }]
          : [{ id: "m1", role: "user", content: "Hello", status: "done", tools: [] }],
        total_messages: 2, has_more: false, running: false, queue: [], artifacts: [], pending_approvals: [],
      })
    );

    const promptInput = doc.getElementById("prompt-input");
    promptInput.value = "Build tests";
    promptInput.dispatchEvent(new ctx.window.Event("input"));
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(40);

    assert.ok(doc.getElementById("messages").textContent.includes("Hello from"));
    assert.ok(ctx.fetchCalls.some((c) => c.path === "/api/conversations/c1/chat"));

    // Create new conversation
    ctx.setRoute("POST /api/conversations", () => okJson({ conversation: { id: "c2", title: "New conversation", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] } }));
    ctx.setRoute("GET /api/conversations/c2", () => okJson({ conversation: { id: "c2", title: "New conversation", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] }, messages: [], total_messages: 0, has_more: false, running: false, queue: [], artifacts: [], pending_approvals: [] }));
    doc.getElementById("btn-new-chat").click();
    await ctx.flush();
    assert.ok(ctx.fetchCalls.some((c) => c.method === "POST" && c.path === "/api/conversations"));
  } finally {
    ctx.cleanup();
  }
});

test("slash commands, drawer tabs (ops/docker/files/git/logs/terminal), settings, and palette", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const doc = ctx.document;

    // Slash popover & /help, /status, /sh
    const input = doc.getElementById("prompt-input");
    input.value = "/";
    input.dispatchEvent(new ctx.window.Event("input"));
    assert.equal(doc.getElementById("slash-popover").classList.contains("hidden"), false);

    ctx.setRoute("POST /api/terminal/run", () => okJson({ exit_code: 0, stdout: "ran ok", stderr: "" }));
    for (const cmd of ["/help", "/status", "/sh echo hi", "/clear"]) {
      input.value = cmd;
      doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
      await ctx.flush();
    }

    // Drawer tabs
    ctx.setRoute("GET /api/ops/summary", () => okJson({ load: [0.5, 0.4, 0.3], ram: { used_gb: 8, total_gb: 32 }, disks: [{ path: "/", used_gb: 20, total_gb: 100, pct: 20 }], fail2ban: [{ name: "sshd", banned_count: 1, banned_ips: ["1.2.3.4"] }], scripts: [{ script: "server_audit.sh", label: "Audit", log_source: "file:audit.log" }] }));
    ctx.setRoute("GET /api/docker/containers", () => okJson({ containers: [{ name: "web", image: "nginx", state: "running", status: "Up", ports: "80/tcp" }] }));
    ctx.setRoute("GET /api/files", () => okJson({ path: "/workspace", parent: "/", entries: [{ name: "README.md", path: "/workspace/README.md", is_dir: false, size: 120 }] }));
    ctx.setRoute("GET /api/files/read", () => okJson({ path: "/workspace/README.md", size: 120, binary: false, truncated: false, content: "# Readme" }));
    ctx.setRoute("GET /api/git/diff", () => okJson({ is_git_repo: true, path: "/workspace", status: "M README.md", diff: "diff --git a/README.md b/README.md\n+hi\n-lo" }));
    ctx.setRoute("GET /api/logs/sources", () => okJson({ sources: [{ id: "file:app.log", label: "app.log", kind: "file" }] }));
    ctx.setRoute("GET /api/schedules", () => okJson({ schedules: [{ id: "s1", name: "Audit", cron_expr: "0 * * * *", prompt: "check", enabled: true, last_status: "done", last_output: "ok" }] }));

    doc.getElementById("btn-terminal").click();
    for (const tab of doc.querySelectorAll(".tab-btn")) {
      tab.click();
      await ctx.flush();
    }
    assert.ok(ctx.fetchCalls.some((c) => c.path === "/api/ops/summary"));
    assert.ok(ctx.fetchCalls.some((c) => c.path === "/api/docker/containers"));
    assert.ok(ctx.fetchCalls.some((c) => c.path === "/api/git/diff"));
    assert.ok(ctx.fetchCalls.some((c) => c.path === "/api/logs/sources"));

    // Settings / Security modal tabs & actions
    ctx.setRoute("GET /api/security/sessions", () => okJson({ sessions: [{ id: "s1", ip: "127.0.0.1", user_agent: "pytest", last_seen: 1700000000, is_current: true }] }));
    ctx.setRoute("GET /api/security/passkeys", () => okJson({ passkeys: [{ id: "pk1", name: "TouchID", created_at: 1700000000 }] }));
    ctx.setRoute("GET /api/mcp/servers", () => okJson({ servers: [{ id: "audit", name: "Audit", transport: "stdio", command: "python3", args: [], enabled: true }], scan_dirs: ["/workspace"] }));
    ctx.setRoute("POST /api/settings/connection/test", () => okJson({ ok: true, models: ["llama3"], context_native: 65536, latency_ms: 12 }));
    ctx.setRoute("PUT /api/settings/connection", () => okJson({ ok: true, connection: { type: "ollama", base_url: "http://127.0.0.1:11434/v1", model: "llama3" }, status: { desktop_reachable: true, loaded: true, model: "llama3" } }));

    doc.getElementById("btn-security").click();
    await ctx.flush();
    for (const st of doc.querySelectorAll(".settings-tab")) {
      st.click();
      await ctx.flush();
    }
    doc.getElementById("btn-conn-test").click();
    await ctx.flush();
    doc.getElementById("btn-conn-save").click();
    await ctx.flush();

    // Command palette (Ctrl+K)
    doc.dispatchEvent(new ctx.window.KeyboardEvent("keydown", { key: "k", ctrlKey: true, bubbles: true }));
    await ctx.flush();
    assert.equal(doc.getElementById("cmd-palette").classList.contains("hidden"), false);
    doc.dispatchEvent(new ctx.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  } finally {
    ctx.cleanup();
  }
});
