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

test("reconnectLiveTurn, pagination, markdown blocks, tool actions, and conv row actions", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    // Enable grouped conversations & notifications & mermaid/copy
    ctx.window.localStorage.setItem("agy_group_ws", "1");
    ctx.window.localStorage.setItem("agy_notify", "1");

    let pageCall = 0;
    ctx.setRoute("GET /api/conversations/c1", (opts, u) => {
      pageCall++;
      if (u.searchParams.get("before")) {
        return okJson({
          conversation: { id: "c1", title: "Grouped Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, pinned: true, mcp_servers: [] },
          messages: [{ id: "m0", role: "user", content: "Earlier message", status: "done", tools: [] }],
          total_messages: 3, has_more: false, oldest_id: "m0", running: false, queue: [], artifacts: [], pending_approvals: [],
        });
      }
      return okJson({
        conversation: { id: "c1", title: "Grouped Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, pinned: true, mcp_servers: [] },
        messages: [
          { id: "m1", role: "user", content: "Hi", status: "done", tools: [] },
          {
            id: "m2",
            role: "assistant",
            content: "> Quote\n\n- item 1\n- item 2\n\n1. first\n\n---\n\n```mermaid\ngraph TD; A-->B;\n```\n\n```py\nprint(1)\n```",
            thoughts: "Deep thought",
            tools: [{ id: "t1", name: "bash", args: { command_line: "ls" }, status: "done", result: "out", truncated: true, full_size: 5000 }],
            usage: { prompt_tokens: 90000, context_native: 100000, cache_n: 45000 },
            status: "done",
          },
        ],
        total_messages: 3,
        has_more: true,
        oldest_id: "m1",
        running: pageCall === 1,
        queue: ["queued msg"],
        artifacts: [{ id: "a1", title: "Spec", content: "# Spec", kind: "markdown", created_at: 1700000000 }],
        pending_approvals: [{ approval_id: "ap-init", name: "bash", args: { command_line: "rm -rf /tmp/x" }, kind: "tool", diff: "" }],
      });
    });

    ctx.setRoute("GET /api/conversations/c1/stream", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([
        ["start", { user_message_id: "m1", assistant_message_id: "m2" }],
        ["text", { delta: "Reconnected output!" }],
        ["done", { message_id: "m2" }],
      ]),
    }));

    await ctx.flush(25);
    const doc = ctx.document;

    // Load earlier messages button
    const loadMoreBtn = doc.querySelector(".load-more-btn");
    if (loadMoreBtn) {
      loadMoreBtn.click();
      await ctx.flush(15);
    }

    // Code copy button & artifact save / full tool output buttons
    const copyBtn = doc.querySelector(".code-copy");
    if (copyBtn) copyBtn.click();
    ctx.setRoute("GET /api/messages/m2/tool/t1", () => okJson({ tool: { id: "t1", name: "bash", result: "full output text" } }));
    const expandToolBtn = doc.querySelector(".tool-expand-btn");
    if (expandToolBtn) { expandToolBtn.click(); await ctx.flush(); }

    // Approve & clear queue & stop buttons
    const allowBtn = doc.querySelector("#approval-dock .btn-allow");
    if (allowBtn) { allowBtn.click(); await ctx.flush(); }
    doc.getElementById("btn-clear-queue").click();
    await ctx.flush();

    // Sync active conversation settings via change events
    for (const id of ["backend-select", "proxy-select", "persona-select", "toggle-lightweight", "toggle-allow-all", "toggle-outside-reads", "toggle-review-edits"]) {
      const el = doc.getElementById(id);
      if (el) {
        if (el.type === "checkbox") el.checked = !el.checked;
        el.dispatchEvent(new ctx.window.Event("change"));
        await ctx.flush();
      }
    }
    assert.ok(ctx.fetchCalls.some((c) => c.method === "PATCH" && c.path === "/api/conversations/c1"));

    // Pin / rename / delete conversation row buttons
    const pinBtn = doc.querySelector(".conv-pin");
    if (pinBtn) { pinBtn.click(); await ctx.flush(); }
    doc.getElementById("btn-notify").click();
    doc.getElementById("btn-notify").click();
    await ctx.flush(15);
  } finally {
    ctx.cleanup();
  }
});

test("all slash commands, popover navigation, attachments, and SSE reconnect fallback", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    const inp = doc.getElementById("prompt-input");

    // Slash popover keyboard navigation (ArrowDown, Tab, Enter, Escape)
    inp.value = "/";
    inp.dispatchEvent(new ctx.window.Event("input"));
    inp.dispatchEvent(new ctx.window.KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }));
    inp.dispatchEvent(new ctx.window.KeyboardEvent("keydown", { key: "ArrowUp", bubbles: true }));
    inp.dispatchEvent(new ctx.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    assert.equal(doc.getElementById("slash-popover").classList.contains("hidden"), true);

    // Upload attachment
    ctx.setRoute("POST /api/uploads", () => okJson({ name: "a.txt", path: "/tmp/a.txt", size: 5, binary: false, is_image: false, text: "hello" }));
    const fileInput = doc.getElementById("file-upload-input");
    const f = new ctx.window.File(["hello"], "a.txt", { type: "text/plain" });
    Object.defineProperty(fileInput, "files", { value: [f], configurable: true });
    fileInput.dispatchEvent(new ctx.window.Event("change"));
    await ctx.flush(15);
    assert.equal(doc.getElementById("attach-chips").classList.contains("hidden"), false);

    // All slash commands
    ctx.setRoute("POST /api/conversations/c1/fork", () => okJson({ conversation: { id: "c-fork", title: "Fork", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] }, messages: [] }));
    ctx.setRoute("GET /api/conversations/c-fork", () => okJson({ conversation: { id: "c-fork", title: "Fork", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] }, messages: [], total_messages: 0, has_more: false, running: false, queue: [], artifacts: [], pending_approvals: [] }));
    ctx.setRoute("POST /api/conversations/c1/regenerate", () => okJson({ prompt: "Hello", messages: [] }));

    for (const cmd of ["/new", "/wake", "/load", "/unload", "/model qwen", "/ws /home/matt", "/docker", "/files", "/diff", "/ops", "/terminal", "/fork", "/unknown"]) {
      inp.value = cmd;
      doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
      await ctx.flush(8);
    }

    // Prompt history ArrowUp / ArrowDown
    inp.value = "";
    inp.dispatchEvent(new ctx.window.KeyboardEvent("keydown", { key: "ArrowUp", bubbles: true }));
    inp.dispatchEvent(new ctx.window.KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }));

    // SSE mid-stream error event & reconnect
    ctx.setRoute("POST /api/conversations/c-fork/chat", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([["start", { user_message_id: "u1", assistant_message_id: "a1" }], ["error", { message: "Stream failed" }]]),
    }));
    inp.value = "trigger error";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(15);
  } finally {
    ctx.cleanup();
  }
});

test("security modal: passkeys register/delete, sessions, password, TOTP, push, MCP, profiles, ops, files edit, logs, artifacts", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    ctx.setRoute("GET /api/security/sessions", () => okJson({ sessions: [{ id: "s1", ip: "127.0.0.1", user_agent: "pytest", last_seen: 1700000000, is_current: true }, { id: "s2", ip: "10.0.0.2", user_agent: "phone", last_seen: 1700000000, is_current: false }] }));
    ctx.setRoute("GET /api/security/passkeys", () => okJson({ passkeys: [{ id: "pk1", name: "TouchID", created_at: 1700000000 }] }));
    ctx.setRoute("POST /api/auth/passkey/register/options", () => okJson({ challenge: "AAEC", user: { id: "dGVzdA==" }, excludeCredentials: [] }));
    ctx.setRoute("POST /api/auth/passkey/register/verify", () => okJson({ ok: true }));
    ctx.setRoute("GET /api/mcp/servers", () => okJson({ servers: [{ id: "audit", name: "Audit", transport: "stdio", command: "python3", args: [], enabled: false }], scan_dirs: ["/workspace"] }));
    ctx.setRoute("POST /api/mcp/servers", () => okJson({ server: { id: "custom" }, servers: [{ id: "audit", name: "Audit", transport: "stdio", command: "python3", args: [], enabled: false }, { id: "custom", name: "Custom", transport: "http", url: "http://127.0.0.1:9000/mcp", enabled: true }] }));
    ctx.setRoute("POST /api/mcp/import-json", () => okJson({ imported_count: 1, servers: [] }));
    ctx.setRoute("POST /api/mcp/scan", () => okJson({ added_count: 1, servers: [] }));
    ctx.setRoute("POST /api/security/totp/setup", () => okJson({ secret: "JBSWY3DPEHPK3PXP", qr_svg: "<svg/>" }));
    ctx.setRoute("POST /api/settings/profiles", () => okJson({ ok: true, profiles: [{ id: "p1", name: "Default Ollama", type: "ollama", base_url: "http://127.0.0.1:11434/v1", model: "llama3", has_api_key: false }] }));

    // Open settings modal
    doc.getElementById("btn-security").click();
    await ctx.flush();

    // Profiles save / activate / delete
    doc.getElementById("btn-conn-save-profile").click();
    await ctx.flush(10);
    const actBtn = doc.querySelector(".profile-activate");
    if (actBtn) { actBtn.click(); await ctx.flush(); }

    // MCP tab: add server, import JSON, scan dirs, scan
    doc.querySelector('.settings-tab[data-stab="mcp"]').click();
    await ctx.flush();
    doc.getElementById("btn-mcp-add-toggle").click();
    doc.getElementById("mcp-new-name").value = "Custom";
    doc.getElementById("mcp-new-cmd").value = "python3";
    doc.getElementById("mcp-add-form").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush();
    doc.getElementById("mcp-import-json").value = '{"mcpServers":{"x":{"command":"node"}}}';
    doc.getElementById("btn-mcp-import-json").click();
    await ctx.flush();
    doc.getElementById("mcp-scan-dir-input").value = "/tmp";
    doc.getElementById("btn-mcp-add-dir").click();
    await ctx.flush();
    doc.getElementById("btn-mcp-scan").click();
    await ctx.flush();

    // Security tab: passkey register, push toggle/test, password change, TOTP setup/enable/disable, revoke others
    doc.querySelector('.settings-tab[data-stab="security"]').click();
    await ctx.flush();
    doc.getElementById("btn-passkey-register").click();
    await ctx.flush();
    doc.getElementById("btn-push-toggle").click();
    await ctx.flush();
    doc.getElementById("btn-push-test").click();
    await ctx.flush();
    doc.getElementById("btn-totp-setup").click();
    await ctx.flush();
    doc.getElementById("totp-verify-input").value = "123456";
    doc.getElementById("btn-totp-confirm").click();
    await ctx.flush();
    doc.getElementById("totp-disable-pw").value = "pass";
    doc.getElementById("btn-totp-disable").click();
    await ctx.flush();
    doc.getElementById("btn-revoke-others").click();
    await ctx.flush();

    // Personas & Backup tab
    doc.querySelector('.settings-tab[data-stab="general"]').click();
    await ctx.flush();
    doc.getElementById("btn-close-security").click();

    // Drawer: Files preview -> edit -> save; Logs stream start/stop; Artifacts view/copy/close; Schedules
    ctx.setRoute("GET /api/files", () => okJson({ path: "/workspace", parent: "/", entries: [{ name: "a.txt", path: "/workspace/a.txt", is_dir: false, size: 10 }] }));
    ctx.setRoute("GET /api/files/read", () => okJson({ path: "/workspace/a.txt", size: 10, binary: false, truncated: false, content: "old" }));
    ctx.setRoute("PUT /api/files/write", () => okJson({ ok: true, path: "/workspace/a.txt", size: 3 }));
    ctx.setRoute("GET /api/logs/sources", () => okJson({ sources: [{ id: "file:app.log", label: "app.log", kind: "file" }] }));
    ctx.setRoute("GET /api/logs/stream", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([["line", { line: "log line 1" }]]),
    }));
    ctx.setRoute("GET /api/artifacts", () => okJson({ artifacts: [{ id: "a1", title: "Spec", content: "# Spec", kind: "markdown", created_at: 1700000000 }] }));

    doc.getElementById("btn-terminal").click();
    doc.querySelector('.tab-btn[data-tab="files"]').click();
    await ctx.flush();
    const fRow = doc.querySelector("#files-list .file-row");
    if (fRow) {
      fRow.click();
      await ctx.flush();
      doc.getElementById("btn-preview-edit").click();
      doc.getElementById("preview-editor").value = "new";
      doc.getElementById("btn-preview-save").click();
      await ctx.flush();
      doc.getElementById("btn-preview-close").click();
    }

    doc.querySelector('.tab-btn[data-tab="logs"]').click();
    await ctx.flush();
    doc.getElementById("btn-log-toggle").click();
    await ctx.flush(10);

    doc.querySelector('.tab-btn[data-tab="artifacts"]').click();
    await ctx.flush();
    const artOpen = doc.querySelector("#artifacts-list .artifact-row");
    if (artOpen) {
      artOpen.click();
      doc.getElementById("btn-artifact-copy").click();
      doc.getElementById("btn-artifact-close").click();
    }
    await ctx.flush(15);
  } finally {
    ctx.cleanup();
  }
});

test("ask_user question_required renders interactive card, submits answer, and clears on question_resolved", async () => {
  let postedBody = null;
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/conversations/c1": () => okJson({
        conversation: { id: "c1", title: "Ask Test", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, pinned: false, mcp_servers: [] },
        messages: [],
        total_messages: 0, has_more: false, running: false, queue: [], artifacts: [],
        pending_approvals: [],
        pending_questions: [{
          question_id: "q_boot",
          title: "Boot Question",
          questions: [{ id: "q1", question: "Restored question?", options: [], multi_select: false, allow_custom: true }],
        }],
      }),
      "GET /api/conversations/c1/approvals": () => okJson({ pending: [], pending_questions: [], running: false }),
      "POST /api/questions/q_boot": () => okJson({ ok: true, skipped: false }),
      "POST /api/questions/q_123": () => {
        postedBody = ctx.fetchCalls.filter((c) => c.method === "POST" && c.path === "/api/questions/q_123").at(-1)?.body ?? null;
        return okJson({ ok: true, skipped: false });
      },
    },
  });
  try {
    const { window: win, document: doc } = ctx;
    await ctx.flush(20);

    // Conversation load restores the pending question card into the dock
    const bootDock = doc.getElementById("approval-dock");
    assert.ok(bootDock.querySelector('.question-card[data-question-id="q_boot"]'), "restored pending question card rendered on load");

    // Simulate the backend resolving the restored prompt, then emit a fresh question
    win.Agy.markQuestionResolved("q_boot");

    // Emit question_required payload into dock
    win.Agy.showPendingQuestionInDock({
      question_id: "q_123",
      title: "Runtime Target",
      questions: [
        {
          id: "env",
          question: "Which environment?",
          options: [
            { label: "Staging (Recommended)", description: "Safe pre-prod" },
            { label: "Production", description: "Live users" },
          ],
          multi_select: false,
          allow_custom: true,
        },
        {
          id: "note",
          question: "Release note?",
          options: [],
          multi_select: false,
          allow_custom: true,
          placeholder: "Optional summary",
        },
      ],
    });

    const dock = doc.getElementById("approval-dock");
    assert.ok(!dock.classList.contains("hidden"), "dock visible with question");
    assert.ok(dock.classList.contains("has-question"), "dock has-question class applied");

    const card = dock.querySelector('.question-card[data-question-id="q_123"]');
    assert.ok(card, "question card rendered");
    assert.ok(card.textContent.includes("Recommended"), "recommended badge rendered");

    const submitBtn = card.querySelector(".btn-question-submit");
    assert.equal(submitBtn.disabled, true, "submit disabled until all questions answered");

    // Pick option on Q1, type answer on Q2
    const optBtns = card.querySelectorAll('.question-option-btn[data-q-idx="0"]');
    optBtns[0].click();
    assert.ok(optBtns[0].classList.contains("is-selected"), "option selected");
    assert.equal(submitBtn.disabled, true, "still waiting for Q2");

    const ta = card.querySelector('.question-textarea[data-q-idx="1"]');
    ta.value = "v5.4.2 hotfix";
    ta.dispatchEvent(new ctx.window.Event("input", { bubbles: true }));
    assert.equal(submitBtn.disabled, false, "submit enabled once all questions answered");

    submitBtn.click();
    await ctx.flush();

    assert.deepEqual(JSON.parse(postedBody), {
      skipped: false,
      answers: [
        { id: "env", selected: ["Staging (Recommended)"], custom_text: "" },
        { id: "note", selected: [], custom_text: "v5.4.2 hotfix" },
      ],
    });
    assert.equal(dock.querySelector(".question-card"), null, "card removed after submit");
    assert.ok(dock.classList.contains("hidden"), "dock hidden again");
  } finally {
    ctx.cleanup();
  }
});
