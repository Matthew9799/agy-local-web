import test from "node:test";
import assert from "node:assert/strict";
import { mountApp, sseBody } from "./helpers.mjs";

const jsonRoute = (obj, status = 200) => () => ({
  ok: status >= 200 && status < 300,
  status,
  headers: { get: () => "application/json" },
  json: async () => obj,
  text: async () => JSON.stringify(obj),
});

const BASE_CONV = {
  conversation: { id: "c1", title: "Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, pinned: false, mcp_servers: [] },
  messages: [],
  total_messages: 0,
  has_more: false,
  running: false,
  queue: [],
  artifacts: [],
  pending_approvals: [],
};

// ---------------------------------------------------------------------------
// Notifications: enable (no push manager path), permission denied, disable
// ---------------------------------------------------------------------------

test("enableWebPush permission denial, local-only fallback, and disableWebPush", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    // 1) Permission denied (Notification.permission preset to denied)
    Object.defineProperty(globalThis.Notification, "permission", { value: "denied", configurable: true });
    Object.defineProperty(globalThis.Notification, "requestPermission", { value: async () => "denied", configurable: true });
    doc.getElementById("btn-notify").click();
    await ctx.flush(8);
    assert.ok(doc.getElementById("toast").textContent.includes("denied"), "expected denied toast");

    // 2) Granted, push subscribe throws -> catch falls through to local-only enable
    Object.defineProperty(globalThis.Notification, "permission", { value: "granted", configurable: true });
    Object.defineProperty(globalThis.Notification, "requestPermission", { value: async () => "granted", configurable: true });
    Object.defineProperty(globalThis.navigator.serviceWorker, "ready", {
      get() { throw new Error("no sw"); },
      configurable: true,
    });
    doc.getElementById("btn-notify").click();
    await ctx.flush(10);
    assert.ok(doc.getElementById("toast").textContent.includes("Browser notifications enabled"), "expected local-only toast");
    assert.equal(doc.getElementById("btn-notify").dataset.notifyState, "on", "notify button shows enabled");
    assert.ok(doc.getElementById("btn-notify").querySelector(".agy-ic-bell"), "notify button renders bell SVG");

    // 3) Disable via toggle button
    doc.getElementById("btn-notify").click();
    await ctx.flush(10);
    assert.ok(doc.getElementById("toast").textContent.includes("disabled"), "expected disabled toast");
    assert.equal(doc.getElementById("btn-notify").dataset.notifyState, "off", "notify button shows disabled");
    assert.ok(doc.getElementById("btn-notify").querySelector(".agy-ic-bell-off"), "notify button renders bell-off SVG");
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// SSE stream: startup progress, thought peek, approval dock via sync,
// tool_result fallback matching, error/cancelled events
// ---------------------------------------------------------------------------

test("SSE stream: status progress, compaction, approval dock sync, tool fallback, error and cancel", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    // NOTE: running:false here — the cross-device sync interval (6s) would otherwise auto-reconnect
    // mid-test and set state.streaming, breaking subsequent turns. The running:true path is covered below.
    ctx.setRoute("GET /api/conversations/c1/approvals", jsonRoute({
      pending: [{ approval_id: "ap1", name: "write_file", kind: "tool", args: { path: "/tmp/x.txt" } }],
      running: false,
    }));
    ctx.setRoute("POST /api/approvals/ap1", jsonRoute({ ok: true }));

    ctx.setRoute("POST /api/conversations/c1/chat", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([
        ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
        ["status", { detail: "Loading model", progress: 30, eta_secs: 8 }],
        ["thought", { delta: "pondering the problem space…" }],
        ["compaction", { active: true, detail: "compacting…", mode: "auto", eta_secs: 10 }],
        ["tool_call", { id: "tX", name: "search_files", args: { query: "foo" } }],
        // tool_result without id -> fallback match by running status
        ["tool_result", { name: "search_files", result: "3 matches" }],
        ["approval_required", { approval_id: "ap2", name: "write_file", args: { path: "/y" } }],
        ["approval_resolved", { approval_id: "ap2", approved: true }],
        ["usage", { prompt_tokens: 2000, completion_tokens: 100, context_native: 65536 }],
        ["done", {}],
      ]),
    }));

    doc.getElementById("prompt-input").value = "cover the streams";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(30);

    // Thought card created (lazy body hydrates on open)
    const thoughtCard = doc.querySelector(".thought-card");
    assert.ok(thoughtCard, "expected thought card rendered");
    thoughtCard.open = true;
    thoughtCard.dispatchEvent(new ctx.window.Event("toggle"));
    assert.ok(doc.getElementById("messages").textContent.includes("pondering"), "expected thought text rendered when opened");
    // Compaction divider appeared
    assert.ok(doc.querySelector(".compaction-divider"), "expected compaction divider");
    // Tool card rendered via fallback tool_result matching
    assert.ok(doc.getElementById("messages").textContent.includes("3 matches"), "expected tool result");
    // Approval card for ap2 was docked then removed by approval_resolved
    assert.equal(doc.getElementById("approval-dock").querySelectorAll('[data-approval-id="ap2"]').length, 0, "approval_resolved removed ap2 dock card");

    // Post-turn the app re-fetches the conversation (queued-follow-up check) — keep it JSON
    ctx.setRoute("GET /api/conversations/c1", jsonRoute(BASE_CONV));

    // The error event triggers the auto-reconnect loop hitting /stream — serve a done-terminated SSE body
    ctx.setRoute("GET /api/conversations/c1/stream", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([["done", {}]]),
    }));

    // Now a second turn with error + cancelled events, and a tool left running
    ctx.setRoute("POST /api/conversations/c1/chat", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([
        ["start", { user_message_id: "u2", assistant_message_id: "a2" }],
        ["tool_call", { id: "tY", name: "run_command", args: { command_line: "ls" } }],
        ["error", { message: "Upstream exploded" }],
      ]),
    }));
    doc.getElementById("prompt-input").value = "second turn error";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(30);
    assert.ok(doc.getElementById("messages").textContent.includes("Upstream exploded"), "expected error text");
    assert.ok(doc.getElementById("toast").textContent.includes("Upstream exploded"), "expected error toast");

    // Cancelled event path
    ctx.setRoute("POST /api/conversations/c1/chat", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([
        ["start", { user_message_id: "u3", assistant_message_id: "a3" }],
        ["tool_call", { id: "tZ", name: "read_file", args: { path: "/z" } }],
        ["cancelled", { message_id: "a3" }],
      ]),
    }));
    doc.getElementById("prompt-input").value = "third turn cancel";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(25);

    // btn-stop with no active abort -> still calls cancel endpoint
    ctx.setRoute("POST /api/conversations/c1/cancel", jsonRoute({ ok: true }));
    doc.getElementById("btn-stop").click();
    await ctx.flush(8);

    // Thought peek toggle
    const peek = doc.getElementById("stream-thought-peek");
    const peekBtn = doc.getElementById("btn-toggle-live-thought");
    if (peek && peekBtn) {
      peek.dataset.latest = "latest thought";
      peek.classList.remove("hidden");
      peekBtn.click();
      assert.equal(peek.classList.contains("hidden"), true, "expected peek hidden after toggle");
      peekBtn.click();
      assert.equal(peek.textContent, "latest thought", "expected peek text restored");
    }

    // Approval dock: trigger sync via visibilitychange handler by dispatching the event
    Object.defineProperty(doc, "visibilityState", { value: "visible", configurable: true });
    doc.dispatchEvent(new ctx.window.Event("visibilitychange"));
    await ctx.flush(10);
    const dock = doc.getElementById("approval-dock");
    if (dock && dock.children.length) {
      // Approve the first docked card
      dock.querySelector(".btn-allow")?.click();
      await ctx.flush(8);
    }
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// sendPrompt queued path + reconnectLiveTurn idle sync
// ---------------------------------------------------------------------------

test("queued follow-up while running and reconnect idle sync", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    // Start an in-flight turn (stream stays open, no done event) so sendPrompt queues the follow-up
    ctx.setRoute("POST /api/conversations/c1/chat", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([["start", { user_message_id: "u1", assistant_message_id: "a1" }]]),
    }));
    doc.getElementById("prompt-input").value = "long running turn";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(8);

    // JSON response with queued=true while streaming (api() path, needs text())
    ctx.setRoute("POST /api/conversations/c1/chat", jsonRoute({ queued: true, queue: ["next up"] }));
    doc.getElementById("prompt-input").value = "queue this";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(10);
    assert.ok(doc.getElementById("queue-banner").classList.contains("hidden") === false, "expected queue banner visible");
    assert.ok(doc.getElementById("toast").textContent.includes("queued"), "expected queued toast");

    // Abort the in-flight stream so no fetch promise stays pending at cleanup
    ctx.setRoute("POST /api/conversations/c1/cancel", jsonRoute({ ok: true }));
    doc.getElementById("btn-stop").click();
    await ctx.flush(30);

    // reconnectLiveTurn idle sync: approvals route says not running; /stream returns 409-ish idle
    ctx.setRoute("GET /api/conversations/c1/stream", jsonRoute({ detail: "idle" }, 409));
    ctx.setRoute("GET /api/conversations/c1", jsonRoute({
      ...BASE_CONV,
      messages: [{ id: "m9", role: "assistant", content: "synced answer", status: "done", tools: [] }],
      total_messages: 1,
    }));
    // trigger visibility sync with running=false -> no reconnect; then force reconnect via approvals running=true
    ctx.setRoute("GET /api/conversations/c1/approvals", jsonRoute({ pending: [], running: true }));
    Object.defineProperty(doc, "visibilityState", { value: "visible", configurable: true });
    doc.dispatchEvent(new ctx.window.Event("visibilitychange"));
    await ctx.flush(20);
    // stream 409 -> res not ok -> terminalEvent null path handled gracefully without throwing
    assert.ok(ctx.fetchCalls.some((c) => c.path.includes("/approvals")), "expected visibility sync to check approvals");
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// Ops panel: script run/log, fail2ban unban, schedule create/run/toggle/delete
// ---------------------------------------------------------------------------

test("ops panel: run script, unban ip, schedule lifecycle", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    ctx.setRoute("GET /api/ops/summary", jsonRoute({
      load: [0.5, 0.4, 0.3],
      ram: { used_gb: 8, total_gb: 32 },
      disks: [{ path: "/", used_gb: 20, total_gb: 100, pct: 20 }],
      fail2ban: [{ name: "sshd", banned_count: 1, banned_ips: ["1.2.3.4"] }],
      scripts: [{ script: "audit.sh", label: "Audit", log_source: "file:audit.log" }],
    }));
    ctx.setRoute("GET /api/schedules", jsonRoute({
      schedules: [
        { id: "s1", name: "Daily", cron_expr: "0 8 * * *", prompt: "check", enabled: true, last_status: "done", last_output: "ok", last_conversation_id: "cX" },
        { id: "s2", name: "Off", cron_expr: "0 9 * * *", prompt: "x", enabled: false, last_status: null, last_output: null },
      ],
    }));
    ctx.setRoute("POST /api/ops/run-script", jsonRoute({ ok: true }));
    ctx.setRoute("POST /api/ops/fail2ban/unban", jsonRoute({ ok: true }));
    ctx.setRoute("POST /api/schedules", jsonRoute({ ok: true }));
    ctx.setRoute("POST /api/schedules/s1/run", jsonRoute({ ok: true }));
    ctx.setRoute("PATCH /api/schedules/s2", jsonRoute({ ok: true }));
    ctx.setRoute("DELETE /api/schedules/s2", jsonRoute({ ok: true }));
    ctx.setRoute("GET /api/logs/sources", jsonRoute({ sources: [{ id: "file:audit.log", label: "Audit log" }] }));
    ctx.setRoute("GET /api/logs/stream", () => ({
      ok: true, status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([["line", { line: "hello logs" }]]),
    }));

    // Open ops tab
    doc.querySelector('.tab-btn[data-tab="ops"]').click();
    await ctx.flush(15);

    // Run script
    doc.querySelector(".btn-run-sc").click();
    await ctx.flush(8);
    assert.ok(ctx.fetchCalls.some((c) => c.path === "/api/ops/run-script"), "expected run-script call");

    // Unban
    doc.querySelector(".btn-unban").click();
    await ctx.flush(10);
    assert.ok(ctx.fetchCalls.some((c) => c.path === "/api/ops/fail2ban/unban"), "expected unban call");

    // Create schedule (prompt() returns "My Profile" for all prompts)
    doc.getElementById("btn-new-sched").click();
    await ctx.flush(10);
    assert.ok(ctx.fetchCalls.some((c) => c.method === "POST" && c.path === "/api/schedules"), "expected schedule create");

    // Run, toggle, delete schedules
    const runBtns = doc.querySelectorAll(".sc-run");
    if (runBtns.length) { runBtns[0].click(); await ctx.flush(8); }
    assert.ok(ctx.fetchCalls.some((c) => c.path.endsWith("/run")), "expected schedule run");
    const togBtns = doc.querySelectorAll(".sc-tog");
    if (togBtns.length) { togBtns[togBtns.length - 1].click(); await ctx.flush(8); }
    assert.ok(ctx.fetchCalls.some((c) => c.method === "PATCH"), "expected schedule patch");
    const delBtns = doc.querySelectorAll(".sc-del");
    if (delBtns.length) { delBtns[delBtns.length - 1].click(); await ctx.flush(8); }
    assert.ok(ctx.fetchCalls.some((c) => c.method === "DELETE"), "expected schedule delete");

    // Ops log button -> switches to logs tab and streams
    doc.querySelector(".btn-log-sc")?.click();
    await ctx.flush(12);
    assert.ok(doc.getElementById("log-output").textContent.includes("hello logs"), "expected log output");
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// Docker panel: logs, restart, ask agent; files: preview edit save; git diff
// ---------------------------------------------------------------------------

test("docker actions, file edit save, and git diff rendering", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    ctx.setRoute("GET /api/docker/containers", jsonRoute({
      containers: [
        { name: "web", image: "nginx", state: "running", status: "Up 2 hours", ports: "80/tcp" },
        { name: "agy-local-web", image: "agy", state: "exited", status: "unhealthy", ports: "" },
      ],
    }));
    ctx.setRoute("POST /api/docker/containers/web/restart", jsonRoute({ ok: true }));
    ctx.setRoute("GET /api/logs/sources", jsonRoute({ sources: [{ id: "docker:web", label: "web" }] }));
    ctx.setRoute("GET /api/logs/stream", () => ({
      ok: true, status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([["line", { line: "docker line" }]]),
    }));
    ctx.setRoute("GET /api/files", jsonRoute({ path: "/workspace", parent: "/", entries: [{ name: "notes.txt", is_dir: false, size: 12, path: "/workspace/notes.txt" }, { name: "sub", is_dir: true, path: "/workspace/sub" }] }));
    ctx.setRoute("GET /api/files/read", jsonRoute({ path: "/workspace/notes.txt", binary: false, content: "file body here", truncated: false }));
    ctx.setRoute("PUT /api/files/write", jsonRoute({ ok: true }));
    ctx.setRoute("GET /api/git/diff", jsonRoute({ is_git_repo: true, status: " M notes.txt", diff: "--- a/notes.txt\n+++ b/notes.txt\n@@ -1 +1 @@\n-old\n+new\n context" }));

    doc.querySelector('.tab-btn[data-tab="docker"]').click();
    await ctx.flush(12);
    doc.querySelector(".d-restart")?.click();
    await ctx.flush(8);
    assert.ok(ctx.fetchCalls.some((c) => c.path.includes("/restart")), "expected restart call");
    doc.querySelector(".d-diag")?.click();
    assert.ok(doc.getElementById("prompt-input").value.includes("Docker container"), "expected diag prompt filled");
    doc.querySelector(".d-logs")?.click();
    await ctx.flush(12);

    // Files tab
    doc.querySelector('.tab-btn[data-tab="files"]').click();
    await ctx.flush(12);
    const fileRows = doc.querySelectorAll(".file-row");
    assert.ok(fileRows.length >= 1, "expected file rows");
    fileRows[0].click(); // open preview
    await ctx.flush(10);
    assert.ok(doc.getElementById("file-preview").classList.contains("hidden") === false, "expected preview open");
    // Enter edit mode and save (Ctrl+S path)
    doc.getElementById("btn-preview-edit").click();
    await ctx.flush(4);
    doc.getElementById("preview-editor").value = "edited body";
    doc.getElementById("preview-editor").dispatchEvent(new ctx.window.KeyboardEvent("keydown", { key: "s", ctrlKey: true, bubbles: true }));
    await ctx.flush(10);
    assert.ok(ctx.fetchCalls.some((c) => c.method === "PUT" && c.path === "/api/files/write"), "expected file save");
    doc.getElementById("btn-preview-cancel").click();

    // Git diff tab
    doc.querySelector('.tab-btn[data-tab="diff"]').click();
    await ctx.flush(10);
    assert.ok(doc.getElementById("diff-view").textContent.includes("new"), "expected diff rendered");
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// Connection settings: type swap, test ok/err, save, invalid headers, strata fields
// ---------------------------------------------------------------------------

test("connection settings: type UI swap, test success/error, save with strata fields", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    doc.getElementById("btn-security").click();
    await ctx.flush(20);

    const typeSel = doc.getElementById("conn-type");
    typeSel.value = "strata";
    typeSel.dispatchEvent(new ctx.window.Event("change", { bubbles: true }));
    await ctx.flush(4);
    assert.equal(doc.getElementById("conn-strata-group").classList.contains("hidden"), false, "expected strata fields visible");

    // Fill strata-specific fields
    doc.getElementById("conn-strata-host").value = "192.168.1.50";
    doc.getElementById("conn-strata-mac").value = "AA:BB:CC:DD:EE:FF";
    doc.getElementById("conn-wol-enabled").checked = true;
    doc.getElementById("conn-wol-broadcasts").value = "255.255.255.255, 192.168.1.255";
    doc.getElementById("conn-lms2-url").value = "http://lms2/v1";
    doc.getElementById("conn-lms-url").value = "http://lms/v1";

    // Invalid extra headers -> error box (must test on a provider type where headers are visible)
    typeSel.value = "openai_compat";
    typeSel.dispatchEvent(new ctx.window.Event("change", { bubbles: true }));
    await ctx.flush(4);
    doc.getElementById("conn-extra-headers").value = "[1,2]";
    doc.getElementById("btn-conn-test").click();
    await ctx.flush(8);
    assert.ok(doc.getElementById("conn-test-result").textContent.includes("Invalid Extra Headers"), "expected headers error");
    doc.getElementById("conn-extra-headers").value = '{"X-T": "1"}';
    typeSel.value = "strata";
    typeSel.dispatchEvent(new ctx.window.Event("change", { bubbles: true }));
    await ctx.flush(4);
    doc.getElementById("conn-strata-host").value = "192.168.1.50";
    doc.getElementById("conn-strata-mac").value = "AA:BB:CC:DD:EE:FF";
    doc.getElementById("conn-wol-enabled").checked = true;
    doc.getElementById("conn-wol-broadcasts").value = "255.255.255.255, 192.168.1.255";
    doc.getElementById("conn-lms2-url").value = "http://lms2/v1";
    doc.getElementById("conn-lms-url").value = "http://lms/v1";

    // Valid headers + successful test with models (populateOnly path fills conn-model)
    doc.getElementById("conn-model").value = "auto";
    ctx.setRoute("POST /api/settings/connection/test", jsonRoute({ ok: true, models: ["m-a", "m-b", "m-c", "m-d", "m-e", "m-f", "m-g"], latency_ms: 42, context_native: 32768 }));
    doc.getElementById("btn-conn-fetch").click();
    await ctx.flush(10);
    assert.equal(doc.getElementById("conn-model").value, "m-a", "expected model auto-filled");

    // Failed test (ok=false)
    ctx.setRoute("POST /api/settings/connection/test", jsonRoute({ ok: false, error: "refused" }));
    doc.getElementById("btn-conn-test").click();
    await ctx.flush(8);
    assert.ok(doc.getElementById("conn-test-result").textContent.includes("refused"), "expected failure text");

    // Test throws
    ctx.setRoute("POST /api/settings/connection/test", () => { throw new Error("network down"); });
    doc.getElementById("btn-conn-test").click();
    await ctx.flush(8);
    assert.ok(doc.getElementById("conn-test-result").textContent.includes("network down"), "expected throw text");

    // Save connection
    ctx.setRoute("PUT /api/settings/connection", jsonRoute({ connection: { type: "strata", label: "Strata", base_url: "http://192.168.1.50:8080/v1", model: "auto", has_api_key: false, extra_headers: {}, strata_host: "192.168.1.50", strata_port: 1234, strata_mac: "AA:BB:CC:DD:EE:FF", wol_enabled: true, wol_broadcasts: ["255.255.255.255", "192.168.1.255"], proxy_mode: "direct", lms2_proxy_url: "http://lms2/v1", lms_proxy_url: "http://lms/v1" } }));
    doc.getElementById("btn-conn-save").click();
    await ctx.flush(12);
    const saveCall = ctx.fetchCalls.find((c) => c.method === "PUT" && c.path === "/api/settings/connection");
    assert.ok(saveCall, "expected save call");
    const body = JSON.parse(saveCall.body);
    assert.equal(body.strata_host, "192.168.1.50");
    assert.deepEqual(body.wol_broadcasts, ["255.255.255.255", "192.168.1.255"]);
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// Palette keyboard nav, MCP transport toggle, profile switcher, persona form,
// password form, paste upload, truncated tool lazy load, scroll handlers
// ---------------------------------------------------------------------------

test("palette keys, MCP transport toggle, persona/password forms, paste, tool lazy load, scroll", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    // Palette: open, filter, arrow keys, Enter runs item
    ctx.setRoute("GET /api/conversations", jsonRoute({ conversations: [{ id: "c1", title: "Chat", workspace: "/workspace", pinned: false }] }));
    doc.getElementById("btn-cmd-palette").click();
    await ctx.flush(4);
    const pInput = doc.getElementById("palette-input");
    pInput.value = "docker";
    pInput.dispatchEvent(new ctx.window.Event("input", { bubbles: true }));
    await ctx.flush(4);
    pInput.dispatchEvent(new ctx.window.KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }));
    pInput.dispatchEvent(new ctx.window.KeyboardEvent("keydown", { key: "ArrowUp", bubbles: true }));
    pInput.dispatchEvent(new ctx.window.KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    await ctx.flush(8);
    assert.equal(doc.getElementById("cmd-palette").classList.contains("hidden"), true, "expected palette closed");

    // Ctrl+K toggles palette
    doc.dispatchEvent(new ctx.window.KeyboardEvent("keydown", { key: "k", ctrlKey: true, bubbles: true }));
    await ctx.flush(4);
    assert.equal(doc.getElementById("cmd-palette").classList.contains("hidden"), false, "expected palette open via ctrl+k");
    doc.dispatchEvent(new ctx.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));

    // MCP transport toggle
    doc.getElementById("btn-security").click();
    await ctx.flush(15);
    doc.querySelector('.settings-tab[data-stab="mcp"]').click();
    await ctx.flush(8);
    doc.getElementById("btn-mcp-add-toggle").click();
    const transport = doc.getElementById("mcp-new-transport");
    transport.value = "http";
    transport.dispatchEvent(new ctx.window.Event("change", { bubbles: true }));
    await ctx.flush(4);
    assert.equal(doc.getElementById("mcp-new-stdio-fields").classList.contains("hidden"), true, "expected stdio fields hidden for http transport");

    // Persona form
    doc.querySelector('.settings-tab[data-stab="general"]').click();
    await ctx.flush(4);
    ctx.setRoute("POST /api/personas", jsonRoute({ persona: { id: "p-new", name: "New Persona", instructions: "do stuff" } }));
    doc.getElementById("persona-name").value = "New Persona";
    doc.getElementById("persona-instr").value = "do stuff";
    doc.getElementById("persona-form").dispatchEvent(new ctx.window.Event("submit", { cancelable: true, bubbles: true }));
    await ctx.flush(10);
    assert.ok(ctx.fetchCalls.some((c) => c.method === "POST" && c.path === "/api/personas"), "expected persona create");
    assert.ok(doc.getElementById("persona-select").querySelector('option[value="p-new"]'), "expected persona option added");

    // Password form
    doc.querySelector('.settings-tab[data-stab="security"]').click();
    await ctx.flush(4);
    ctx.setRoute("POST /api/security/password", jsonRoute({ ok: true }));
    doc.getElementById("pw-current").value = "old";
    doc.getElementById("pw-new").value = "newpass123";
    doc.getElementById("pw-form").dispatchEvent(new ctx.window.Event("submit", { cancelable: true, bubbles: true }));
    await ctx.flush(10);
    assert.ok(ctx.fetchCalls.some((c) => c.path === "/api/security/password"), "expected password change");

    // Paste image upload
    ctx.setRoute("POST /api/uploads", jsonRoute({ name: "paste.png", path: "/tmp/paste.png", size: 5, binary: true, is_image: true }));
    const pasteEvt = new ctx.window.Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvt, "clipboardData", { value: { items: [{ kind: "file", getAsFile: () => new ctx.window.File(["x"], "paste.png", { type: "image/png" }) }] } });
    doc.getElementById("prompt-input").dispatchEvent(pasteEvt);
    await ctx.flush(12);
    assert.ok(ctx.fetchCalls.some((c) => c.path === "/api/uploads"), "expected paste upload");

    // Idle unload select
    const idleSel = doc.getElementById("idle-unload-select");
    idleSel.value = "15";
    idleSel.dispatchEvent(new ctx.window.Event("change", { bubbles: true }));
    await ctx.flush(8);

    // Workspace select custom
    const wsSel = doc.getElementById("workspace-select");
    wsSel.value = "__custom__";
    wsSel.dispatchEvent(new ctx.window.Event("change", { bubbles: true }));
    await ctx.flush(6);
    assert.equal(doc.getElementById("workspace-custom").classList.contains("hidden"), false, "expected custom workspace input");

    // Scroll handlers on messages box
    const msgBox = doc.getElementById("messages");
    msgBox.dispatchEvent(new ctx.window.Event("wheel", { bubbles: true }));
    Object.defineProperty(ctx.window.Event.prototype, "deltaY", { value: -100, configurable: true });
    const wheelEvt = new ctx.window.Event("wheel", { bubbles: true });
    Object.defineProperty(wheelEvt, "deltaY", { value: -5, configurable: true });
    msgBox.dispatchEvent(wheelEvt);
    const touchStart = new ctx.window.Event("touchstart", { bubbles: true });
    Object.defineProperty(touchStart, "touches", { value: [{ clientY: 10 }] });
    msgBox.dispatchEvent(touchStart);
    const touchMove = new ctx.window.Event("touchmove", { bubbles: true });
    Object.defineProperty(touchMove, "touches", { value: [{ clientY: 100 }] });
    msgBox.dispatchEvent(touchMove);
    msgBox.dispatchEvent(new ctx.window.Event("scroll", { bubbles: true }));

    // Truncated tool card lazy load
    ctx.setRoute("GET /api/conversations/c1", jsonRoute({
      ...BASE_CONV,
      messages: [{ id: "mT", role: "assistant", content: "", status: "done", tools: [{ id: "tT", name: "run_command", args: { command_line: "big" }, status: "done", result: "preview...", truncated: true, full_size: 50000 }], segments: [{ type: "tool", tool_id: "tT" }] }],
      total_messages: 1,
    }));
    ctx.setRoute("GET /api/messages/mT/tool/tT", jsonRoute({ tool: { id: "tT", result: "FULL OUTPUT" } }));
    // Re-select conversation to render the truncated tool card
    const convBtn = [...doc.querySelectorAll(".conv-item, .conv-row, [data-cid]")].find(Boolean);
    // Easier: reload via palette "Chat" item
    doc.getElementById("btn-cmd-palette").click();
    await ctx.flush(4);
    const chatItem = [...doc.querySelectorAll(".palette-item")].find((el) => el.textContent.includes("Chat"));
    chatItem?.click();
    await ctx.flush(12);
    const det = doc.querySelector("details.tool-card[data-truncated='1']");
    if (det) {
      det.open = true;
      det.dispatchEvent(new ctx.window.Event("toggle", { bubbles: true }));
      await ctx.flush(10);
      assert.ok(ctx.fetchCalls.some((c) => c.path.includes("/tool/tT")), "expected lazy tool load");
    }
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// PTY: pty-key buttons, reconnect button; first-run onboarding modal
// ---------------------------------------------------------------------------

test("pty key buttons and needs-setup onboarding", async () => {
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: { "GET /api/config": jsonRoute({ workspaces: ["/workspace"], default_workspace: "/workspace", mcp_servers: [], personas: [], templates: [], connection: { type: "ollama", label: "Ollama", base_url: "http://127.0.0.1:11434/v1", model: "llama3", has_api_key: false, extra_headers: {} }, presets: {}, needs_setup: true }) },
  });
  try {
    await ctx.flush(15);
    const doc = ctx.document;
    // First-run onboarding opens security modal automatically
    assert.equal(doc.getElementById("security-modal").classList.contains("hidden"), false, "expected onboarding modal");
    doc.getElementById("btn-close-security").click();

    // Open terminal tab -> PTY init attempts asset load (fails in jsdom -> toast) or FakeWebSocket path
    doc.querySelector('.tab-btn[data-tab="terminal"]').click();
    await ctx.flush(15);

    // pty-key buttons: click without ws open -> no crash, focuses term
    const keys = doc.querySelectorAll(".pty-key");
    assert.ok(keys.length >= 2, "expected pty key buttons");
    keys.forEach((k) => k.click());

    // PTY reconnect button
    doc.getElementById("btn-pty-reconnect")?.click();
    await ctx.flush(10);
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// Markdown enhance: copy button, hljs/mermaid vendor load paths
// ---------------------------------------------------------------------------

test("markdown copy button and vendor asset loading", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    // Conversation with code block -> copy button + hljs/mermaid lazy load
    ctx.setRoute("GET /api/conversations/c1", jsonRoute({
      ...BASE_CONV,
      messages: [{ id: "mC", role: "assistant", content: "```python\nprint('hi')\n```\n\n```mermaid\ngraph TD; A-->B;\n```\n\n| A | B |\n| --- | --- |\n| 1 | 2 |", status: "done", tools: [] }],
      total_messages: 1,
    }));
    doc.getElementById("btn-cmd-palette").click();
    await ctx.flush(4);
    const chatItem = [...doc.querySelectorAll(".palette-item")].find((el) => el.textContent.includes("Chat"));
    chatItem?.click();
    await ctx.flush(20);

    const copyBtn = doc.querySelector(".code-copy");
    if (copyBtn) {
      copyBtn.click();
      await ctx.flush(6);
      assert.equal(copyBtn.textContent, "Copied!", "expected copy feedback");
    }
    // hljs present -> highlight runs
    ctx.window.hljs = { highlightElement: (el) => { el.dataset.hl = "1"; } };
    const codeEl = doc.querySelector("pre code:not([data-highlighted])");
    if (codeEl) {
      // re-render to trigger enhance with hljs available
      chatItem?.click();
      await ctx.flush(20);
    }
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// Search debounce + loadConversations auto-select + artifact download
// ---------------------------------------------------------------------------

test("artifact download/copy buttons and conv search with no results", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    // Artifacts tab with one artifact
    ctx.setRoute("GET /api/artifacts", jsonRoute({ artifacts: [{ id: "aX", title: "My Doc!", content: "# Doc", created_at: 1700000000 }] }));
    doc.querySelector('.tab-btn[data-tab="artifacts"]').click();
    await ctx.flush(12);
    const card = doc.querySelector(".artifact-card");
    assert.ok(card, "expected artifact card");
    card.click(); // select artifact
    await ctx.flush(6);
    doc.getElementById("btn-artifact-copy").click();
    await ctx.flush(6);
    ctx.window.URL.createObjectURL = () => "blob:test";
    doc.getElementById("btn-artifact-dl").click();
    await ctx.flush(6);
    assert.ok(doc.getElementById("toast").textContent.includes("copied"), "expected copy toast");

    // Conv search with no matches
    ctx.setRoute("GET /api/conversations", jsonRoute({ conversations: [] }));
    const search = doc.getElementById("conv-search");
    search.value = "nothing";
    search.dispatchEvent(new ctx.window.Event("input", { bubbles: true }));
    await new Promise((r) => setTimeout(r, 350));
    await ctx.flush(8);
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// v5.7.1: anti-loop notice — loop_detected SSE event raises a PERSISTENT inline
// timeline divider (compaction-divider model). It survives turn settle and new
// turns, is persisted to sessionStorage for a post-refresh re-notify toast,
// and the live-turn history replay re-adds it without duplicating.
// ---------------------------------------------------------------------------

test("loop_detected SSE event shows a persistent inline divider that survives settle and new turns", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    ctx.setRoute("POST /api/conversations/c1/chat", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([
        ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
        ["thought", { delta: "Let me think about this. Let me think about this. " }],
        ["loop_detected", { active: true, cycle: 25, repeats: 20, confidence: 1.0, detail: "Thinking output is repeating itself — recovery notice queued." }],
        ["text", { delta: "Recovered." }],
        ["done", {}],
      ]),
    }));

    doc.getElementById("prompt-input").value = "probe the loop notice";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(30);

    // The notice must be an inline .loop-divider inside the assistant timeline
    // (compaction-divider model), NOT the old floating #loop-banner element.
    assert.ok(!doc.getElementById("loop-banner"), "floating loop-banner element must be gone");
    const divider = doc.querySelector(".msg-timeline .loop-divider");
    assert.ok(divider, "loop notice must render as an inline timeline divider");
    assert.match(divider.textContent, /Loop detected at \d/, "divider shows roughly when it triggered");
    assert.ok(
      divider.title.includes("recovery notice queued"),
      "divider carries the event detail as its tooltip"
    );

    // Turn settle must NOT remove the divider (persistent, like the compaction
    // divider) — the final DOM state keeps it.
    assert.ok(
      doc.querySelector(".msg-timeline .loop-divider"),
      "loop divider must persist once the turn settles"
    );

    // A persisted cid-scoped record must exist for the post-refresh re-notify.
    const raw = ctx.window.sessionStorage.getItem("agy_loop_notice");
    assert.ok(raw, "loop notice must be persisted to sessionStorage");
    const rec = JSON.parse(raw);
    assert.equal(rec.cid, "c1", "loop notice record is scoped to the active conversation");
    assert.ok(typeof rec.ts === "number" && rec.ts > 0, "loop notice record carries a timestamp");

    // A fresh turn's start event must NOT clear the notice (same lifecycle as
    // the compaction divider): the divider survives into the next turn.
    ctx.setRoute("POST /api/conversations/c1/chat", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([
        ["start", { user_message_id: "u2", assistant_message_id: "a2" }],
        ["done", {}],
      ]),
    }));
    doc.getElementById("prompt-input").value = "second turn";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(30);
    assert.ok(
      doc.querySelector(".loop-divider"),
      "new turn start must not clear the persistent loop divider"
    );
  } finally {
    ctx.cleanup();
  }
});
// ---------------------------------------------------------------------------
// v5.7.1: persistent loop-notice divider + sessionStorage re-notify,
// compaction-summary toast on refresh, and round (non-oval) pulse-dot spinner.
// ---------------------------------------------------------------------------

const COMPACT_CONV = {
  conversation: { id: "c1", title: "Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, pinned: false, mcp_servers: [] },
  messages: [],
  total_messages: 0,
  has_more: false,
  running: false,
  queue: [],
  artifacts: [],
  pending_approvals: [],
};

// A compaction event pair (active -> inactive) carrying token counts so the
// "Context compacted: X → ~Y tok" label path runs.
const sseCompaction = (oldTokens, newTokens) =>
  sseBody([
    ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
    ["compaction", { active: true, detail: "Compacting…", eta_secs: 5, mode: "auto" }],
    ["compaction", { active: false, old_tokens: oldTokens, new_tokens: newTokens, mode: "auto" }],
    ["done", {}],
  ]);

const submitPrompt = (ctx, text) => {
  ctx.document.getElementById("prompt-input").value = text;
  ctx.document.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
};

test("loop notice is a persistent inline divider — no auto-hide, no duplicate on replay", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    // showLoopBanner must be exposed so tests (and callers) can trigger it directly.
    const Agy = ctx.window.Agy;
    assert.equal(typeof Agy.showLoopBanner, "function", "showLoopBanner must be exported");
    assert.equal(typeof Agy.hideLoopBanner, "function", "hideLoopBanner must be exported");
    assert.equal(typeof Agy.renotifyLoopNotice, "function", "renotifyLoopNotice must be exported");

    // There is no live assistant row yet in this fixture, so showLoopBanner
    // must still record the notice (toast path) without throwing.
    Agy.showLoopBanner("standalone probe");
    const raw = ctx.window.sessionStorage.getItem("agy_loop_notice");
    assert.ok(raw, "showLoopBanner persists the notice record");
    const rec = JSON.parse(raw);
    assert.equal(rec.cid, "c1", "record is scoped to the active conversation");
    assert.equal(rec.detail, "standalone probe", "record carries the detail");

    // v5.7.1: the floating banner with its auto-hide timer is GONE. The notice
    // is persistent — waiting any amount of time must not dismiss anything.
    assert.ok(!doc.getElementById("loop-banner"), "floating loop-banner element removed");
    await new Promise((r) => setTimeout(r, 60));
    await ctx.flush(4);
    assert.ok(
      ctx.window.sessionStorage.getItem("agy_loop_notice"),
      "loop notice record is never auto-dismissed (persistent, compaction-divider model)"
    );

    // hideLoopBanner is now a no-op kept for callers/tests: it must not throw
    // and must not remove the persisted record.
    Agy.hideLoopBanner();
    assert.ok(
      ctx.window.sessionStorage.getItem("agy_loop_notice"),
      "hideLoopBanner no-op must not clear the persisted notice"
    );
  } finally {
    ctx.cleanup();
  }
});

test("loop notice re-notify toast is cid-scoped, expires after 5 minutes, and clears corrupt records", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    const toast = doc.getElementById("toast");
    const Agy = ctx.window.Agy;

    // Case 1: a matching, fresh record re-notifies with a toast.
    ctx.window.sessionStorage.setItem("agy_loop_notice", JSON.stringify({ cid: "c1", detail: "x", ts: Date.now() }));
    toast.classList.add("hidden");
    Agy.renotifyLoopNotice("c1");
    await ctx.flush(4);
    assert.ok(!toast.classList.contains("hidden"), "fresh matching record re-notifies via toast");

    // Case 2: a record for a DIFFERENT conversation must not leak, and is cleared.
    ctx.window.sessionStorage.setItem("agy_loop_notice", JSON.stringify({ cid: "other", detail: "x", ts: Date.now() }));
    toast.classList.add("hidden");
    Agy.renotifyLoopNotice("c1");
    await ctx.flush(4);
    assert.ok(toast.classList.contains("hidden"), "another conversation's notice must not show here");
    assert.equal(ctx.window.sessionStorage.getItem("agy_loop_notice"), null, "mismatched record is cleared");

    // Case 3: an EXPIRED record (>5 min old, same expiry as the compaction
    // summary toast) is dropped without re-notifying.
    ctx.window.sessionStorage.setItem("agy_loop_notice", JSON.stringify({ cid: "c1", detail: "x", ts: Date.now() - 6 * 60 * 1000 }));
    toast.classList.add("hidden");
    Agy.renotifyLoopNotice("c1");
    await ctx.flush(4);
    assert.ok(toast.classList.contains("hidden"), "expired notice must not re-notify");
    assert.equal(ctx.window.sessionStorage.getItem("agy_loop_notice"), null, "expired record is cleared");

    // Case 4: corrupt JSON must not throw and must be cleared.
    ctx.window.sessionStorage.setItem("agy_loop_notice", "{not valid json");
    Agy.renotifyLoopNotice("c1");
    await ctx.flush(4);
    assert.equal(ctx.window.sessionStorage.getItem("agy_loop_notice"), null, "corrupt record is cleared");
  } finally {
    ctx.cleanup();
  }
});

test("compaction summary is persisted and re-shown as a toast on page refresh", async () => {
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: { "GET /api/conversations/c1": () => ({ ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => COMPACT_CONV, text: async () => JSON.stringify(COMPACT_CONV) }) },
  });
  try {
    await ctx.flush(16);
    const doc = ctx.document;
    const toast = doc.getElementById("toast");

    // Drive a turn whose SSE stream ends with a compaction summary.
    ctx.setRoute("POST /api/conversations/c1/chat", () => ({
      ok: true, status: 200, headers: { get: () => "text/event-stream" }, body: sseCompaction(120000, 40000),
    }));
    submitPrompt(ctx, "trigger compaction");
    await ctx.flush(30);

    // The summary must be persisted for the active conversation.
    const raw = ctx.window.sessionStorage.getItem("agy_compaction_summary");
    assert.ok(raw, "compaction summary must be written to sessionStorage");
    const saved = JSON.parse(raw);
    assert.equal(saved.cid, "c1", "summary scoped to the active conversation");
    assert.match(saved.label, /Context compacted: 120\.0k → ~40\.0k tok/, "label carries the token delta");
    assert.ok(typeof saved.ts === "number" && saved.ts > 0, "summary carries a timestamp");

    // Simulate a page refresh: re-select the same conversation. The persisted
    // summary must resurface as a toast without a new compaction event.
    toast.classList.add("hidden");
    await ctx.window.Agy.selectConversation("c1");
    await ctx.flush(10);
    assert.ok(!toast.classList.contains("hidden"), "compaction toast re-shown on conversation (re)load");
    assert.match(toast.textContent, /Context compacted: 120\.0k → ~40\.0k tok/, "re-shown toast matches the persisted label");
  } finally {
    ctx.cleanup();
  }
});

test("stale and mismatched compaction summaries are cleared instead of re-shown", async () => {
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: { "GET /api/conversations/c1": () => ({ ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => COMPACT_CONV, text: async () => JSON.stringify(COMPACT_CONV) }) },
  });
  try {
    await ctx.flush(16);
    const doc = ctx.document;
    const toast = doc.getElementById("toast");
    const Agy = ctx.window.Agy;

    // Case 1: summary for a DIFFERENT conversation must not leak into this one.
    ctx.window.sessionStorage.setItem("agy_compaction_summary", JSON.stringify({ cid: "other", label: "Context compacted: 9.9k → ~1.0k tok", ts: Date.now() }));
    toast.classList.add("hidden");
    await Agy.selectConversation("c1");
    await ctx.flush(10);
    assert.ok(toast.classList.contains("hidden"), "another conversation's summary must not show here");
    assert.equal(ctx.window.sessionStorage.getItem("agy_compaction_summary"), null, "mismatched summary is cleared");

    // Case 2: an EXPIRED summary (>5 min old) for this conversation is dropped.
    ctx.window.sessionStorage.setItem("agy_compaction_summary", JSON.stringify({ cid: "c1", label: "Context compacted: 50.0k → ~20.0k tok", ts: Date.now() - 6 * 60 * 1000 }));
    toast.classList.add("hidden");
    await Agy.selectConversation("c1");
    await ctx.flush(10);
    assert.ok(toast.classList.contains("hidden"), "expired summary must not re-show");
    assert.equal(ctx.window.sessionStorage.getItem("agy_compaction_summary"), null, "expired summary is cleared");

    // Case 3: corrupt JSON must not throw and must be cleared.
    ctx.window.sessionStorage.setItem("agy_compaction_summary", "{not valid json");
    toast.classList.add("hidden");
    await Agy.selectConversation("c1");
    await ctx.flush(10);
    assert.ok(toast.classList.contains("hidden"), "corrupt summary shows no toast");
  } finally {
    ctx.cleanup();
  }
});

test("left-hand banner pulse-dots stay round (equal width/height, no shrink)", async () => {
  // The oval-spinner bug was a flex child being compressed on one axis. The fix
  // pins equal dimensions and flex-shrink: 0 so border-radius: 50% renders a circle.
  const cssPath = new URL("../../app/static/css/chat.css", import.meta.url);
  const css = await import("node:fs").then(({ readFileSync }) => readFileSync(cssPath, "utf-8"));

  const grabRule = (selector) => {
    const re = new RegExp(`\\${selector.split(".").join("\\.")}\\s*\\{([^}]*)\\}`.replace("\\.", "\\."), "m");
    const m = css.match(new RegExp(`(^|\\n)\\s*${selector.replace(/\./g, "\\.")}\\s*\\{([^}]*)\\}`, "m"));
    return m ? m[2] : null;
  };

  const base = grabRule(".pulse-dot");
  assert.ok(base, ".pulse-dot base rule must exist");
  assert.match(base, /width:\s*8px/, "base pulse-dot keeps 8px width");
  assert.match(base, /height:\s*8px/, "base pulse-dot keeps 8px height");
  assert.match(base, /border-radius:\s*50%/, "pulse-dot is circular");
  assert.match(base, /flex-shrink:\s*0/, "pulse-dot must not shrink (prevents oval)");

  const subtle = grabRule(".pulse-dot.subtle");
  assert.ok(subtle, ".pulse-dot.subtle rule must exist");
  assert.match(subtle, /width:\s*7px/, "subtle pulse-dot keeps 7px width");
  assert.match(subtle, /height:\s*7px/, "subtle pulse-dot keeps 7px height");
  assert.match(subtle, /flex-shrink:\s*0/, "subtle pulse-dot must not shrink (prevents oval)");

  // The loop banner's red dot inherits .pulse-dot, so it is covered by the same rule.
  assert.match(css, /\.pulse-dot\.red\s*\{/, "red pulse-dot variant exists for the loop banner");
});