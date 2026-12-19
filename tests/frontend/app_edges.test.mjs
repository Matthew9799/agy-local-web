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

test("load-earlier pagination, grouped workspaces, drag-drop, stop, jump, and templates", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    ctx.setRoute("GET /api/conversations/c1", (opts, u) => {
      if (u.searchParams.get("before")) {
        return okJson({
          conversation: { id: "c1", title: "Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, pinned: false, mcp_servers: [] },
          messages: [{ id: "m0", role: "user", content: "Older msg", status: "done", tools: [] }],
          total_messages: 3, has_more: false, oldest_id: "m0", running: false, queue: [], artifacts: [], pending_approvals: [],
        });
      }
      return okJson({
        conversation: { id: "c1", title: "Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, pinned: false, mcp_servers: [] },
        messages: [
          { id: "m1", role: "user", content: "Hi", status: "done", tools: [] },
          { id: "m2", role: "assistant", content: "Done", status: "done", tools: [] },
        ],
        total_messages: 3, has_more: true, oldest_id: "m1", running: false, queue: [], artifacts: [], pending_approvals: [],
      });
    });
    await ctx.flush(15);
    const doc = ctx.document;

    // Load earlier messages button — must page backwards with `before=`
    // (the server-side alias regression: `before_id` alone silently returned
    // the latest page again). The mock above only serves the older message
    // when `before` is present, so a wrong param name fails this assertion.
    const loadBtn = doc.querySelector(".load-earlier-btn");
    assert.ok(loadBtn);
    loadBtn.click();
    await ctx.flush(15);
    assert.ok(doc.getElementById("messages").textContent.includes("Older msg"));
    assert.ok(
      ctx.fetchCalls.some((c) => (c.search || "").includes("before=")),
      "load-earlier must send ?before=<oldest_id>"
    );

    // Toggle workspace grouping
    const grp = doc.getElementById("toggle-group-ws");
    grp.checked = true;
    grp.dispatchEvent(new ctx.window.Event("change"));
    await ctx.flush();
    assert.ok(doc.querySelector(".ws-group-header"));

    // Templates popover & add template
    doc.getElementById("btn-templates").click();
    await ctx.flush();
    doc.getElementById("btn-add-template").click();
    await ctx.flush();

    // Drag & drop upload on chat-drop-zone
    ctx.setRoute("POST /api/uploads", () => okJson({ name: "drop.txt", path: "/tmp/drop.txt", size: 4, binary: false, is_image: false, text: "drop" }));
    const dz = doc.getElementById("chat-drop-zone");
    dz.dispatchEvent(new ctx.window.Event("dragover", { bubbles: true, cancelable: true }));
    dz.dispatchEvent(new ctx.window.Event("dragleave", { bubbles: true }));
    const dropEv = new ctx.window.Event("drop", { bubbles: true, cancelable: true });
    Object.defineProperty(dropEv, "dataTransfer", { value: { files: [new ctx.window.File(["drop"], "drop.txt", { type: "text/plain" })] } });
    dz.dispatchEvent(dropEv);
    await ctx.flush(10);

    // Jump to bottom
    doc.getElementById("btn-jump-bottom").click();

    // Mid-stream drop auto-reconnect to /stream + cancelled/queue_update
    let chatCalls = 0;
    ctx.setRoute("POST /api/conversations/c1/chat", () => {
      chatCalls++;
      return {
        ok: true,
        status: 200,
        headers: { get: () => "text/event-stream" },
        body: sseBody([["start", { user_message_id: "u5", assistant_message_id: "a5" }]]), // ends without terminal event!
      };
    });
    ctx.setRoute("GET /api/conversations/c1/stream", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([
        ["queue_update", { queue: ["next"] }],
        ["cancelled", { message_id: "a5" }],
      ]),
    }));

    doc.getElementById("prompt-input").value = "drop stream";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    // Wait past the 900ms reconnect delay inside sendPrompt
    await new Promise((r) => setTimeout(r, 980));
    await ctx.flush(20);
    assert.equal(chatCalls, 1);
    assert.ok(ctx.fetchCalls.some((c) => c.path === "/api/conversations/c1/stream"));
  } finally {
    ctx.cleanup();
  }
});

test("slash /compact, /export, /regen, /stop, PTY ws events, push disable, MCP actions, ops actions", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    const inp = doc.getElementById("prompt-input");

    // Slash /compact, /export, /regen, /stop
    ctx.setRoute("POST /api/conversations/c1/regenerate", () => okJson({ prompt: "Retry prompt", messages: [] }));
    ctx.setRoute("POST /api/conversations/c1/chat", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([["start", { user_message_id: "u6", assistant_message_id: "a6" }], ["text", { delta: "ok" }], ["done", { message_id: "a6" }]]),
    }));
    for (const cmd of ["/compact", "/export", "/regen", "/stop"]) {
      inp.value = cmd;
      doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
      await ctx.flush(15);
    }

    // PTY WebSocket message, resize, close, reconnect
    doc.getElementById("btn-terminal").click();
    await ctx.flush(5);
    const ws = ctx.wsInstances[ctx.wsInstances.length - 1];
    if (ws) {
      ws.onmessage && ws.onmessage({ data: "shell$ " });
      ws.onerror && ws.onerror({});
      ws.close();
    }
    doc.getElementById("btn-pty-reconnect").click();
    await ctx.flush(5);

    // Ops panel actions: fail2ban unban, script run, schedule create/toggle/run/delete
    ctx.setRoute("GET /api/ops/summary", () => okJson({ load: [0.5, 0.4, 0.3], ram: { used_gb: 8, total_gb: 32 }, disks: [{ path: "/", used_gb: 20, total_gb: 100, pct: 20 }], fail2ban: [{ name: "sshd", banned_count: 1, banned_ips: ["1.2.3.4"] }], scripts: [{ script: "server_audit.sh", label: "Audit", log_source: "file:audit.log" }] }));
    ctx.setRoute("GET /api/schedules", () => okJson({ schedules: [{ id: "s1", name: "Audit", cron_expr: "0 * * * *", prompt: "check", enabled: true, last_status: "done", last_output: "ok" }] }));
    doc.querySelector('.tab-btn[data-tab="ops"]').click();
    await ctx.flush(10);
    for (const sel of [".f2b-unban-btn", ".ops-script-btn", ".sched-run-btn", ".sched-toggle-btn", ".sched-del-btn"]) {
      const btn = doc.querySelector(sel);
      if (btn) { btn.click(); await ctx.flush(5); }
    }

    // Profile switcher & MCP table toggle/delete & push disable & gemini key save
    const profSel = doc.getElementById("profile-switcher");
    if (profSel && profSel.options.length > 0) {
      profSel.dispatchEvent(new ctx.window.Event("change"));
      await ctx.flush();
    }

    ctx.setRoute("GET /api/mcp/servers", () => okJson({ servers: [{ id: "audit", name: "Audit", transport: "stdio", command: "python3", args: [], enabled: true }], scan_dirs: ["/workspace"] }));
    doc.getElementById("btn-security").click();
    await ctx.flush(8);
    doc.querySelector('.settings-tab[data-stab="mcp"]').click();
    await ctx.flush(8);
    const mcpToggle = doc.querySelector('#mcp-servers-table input[type="checkbox"]');
    if (mcpToggle) { mcpToggle.checked = false; mcpToggle.dispatchEvent(new ctx.window.Event("change")); await ctx.flush(); }
    const mcpDel = doc.querySelector("#mcp-servers-table .mcp-del-btn");
    if (mcpDel) { mcpDel.click(); await ctx.flush(); }

    doc.querySelector('.settings-tab[data-stab="general"]').click();
    await ctx.flush();
    const gemInp = doc.getElementById("gemini-key-input");
    if (gemInp) {
      gemInp.value = "gem-key-abc";
      doc.getElementById("btn-save-gemini-key").click();
      await ctx.flush();
    }
    doc.getElementById("btn-close-security").click();
    await ctx.flush(15);
  } finally {
    ctx.cleanup();
  }
});

test("refresh preserves URL ?cid conversation, anchors jump-bottom inside messages-stage, and scrolls live turn to bottom", async () => {
  const ctx = mountApp({
    authed: true,
    initialCid: "c2",
    routes: {
      "GET /api/conversations": () => okJson({
        conversations: [
          { id: "c1", title: "First Chat", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" },
          { id: "c2", title: "Active In-Progress Chat", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" },
        ],
      }),
      "GET /api/conversations/c2": () => okJson({
        conversation: { id: "c2", title: "Active In-Progress Chat", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" },
        messages: [
          { id: "m1", role: "user", content: "Run long job", status: "done" },
          { id: "m2", role: "assistant", content: "Working...", status: "streaming" },
        ],
        running: true,
        gen: 3,
      }),
      "GET /api/conversations/c2/stream": () => ({
        ok: true,
        status: 200,
        headers: { get: () => "text/event-stream" },
        body: sseBody([
          ["text", { delta: "still running..." }],
          ["done", { message_id: "m2" }],
        ]),
      }),
    },
  });
  try {
    const doc = ctx.document;
    // Simulate scrollable container before boot finishes
    const msgBox = doc.getElementById("messages");
    Object.defineProperty(msgBox, "scrollHeight", { configurable: true, get: () => 2400 });
    Object.defineProperty(msgBox, "clientHeight", { configurable: true, get: () => 600 });

    await ctx.flush(20);

    // 1. Jump-to-bottom button must live inside .messages-stage so it can never overlap the composer
    const jumpBtn = doc.getElementById("btn-jump-bottom");
    assert.ok(jumpBtn.parentElement.classList.contains("messages-stage"));

    // 2. Active conversation must stay on c2 (from ?cid=c2), NOT flip to c1
    assert.equal(ctx.window.localStorage.getItem("agy_last_cid"), "c2");
    assert.equal(ctx.window.sessionStorage.getItem("agy_tab_cid"), "c2");
    const activeRow = doc.querySelector(".conv-item.active");
    assert.ok(activeRow && activeRow.textContent.includes("Active In-Progress Chat"));

    // 3. Reconnected live turn must scroll to the bottom and keep jump button hidden
    assert.equal(msgBox.scrollTop, 2400);
    assert.ok(jumpBtn.classList.contains("hidden"));
  } finally {
    ctx.cleanup();
  }
});

test("inline file-changes summary card and Antigravity Review diff viewer render hunks and inline highlights", async () => {
  const fcSeg = {
    type: "file_changes",
    prompt: "Bump static cache versions",
    total_added: 2,
    total_removed: 2,
    files: [
      {
        path: "/home/matt/agy-local-web/app/static/index.html",
        rel_path: "app/static/index.html",
        name: "index.html",
        dir: "/home/matt/agy-local-web/app/static",
        ext: "html",
        status: "modified",
        added: 2,
        removed: 2,
        hunks: [
          {
            old_start: 14, old_count: 3, new_start: 14, new_count: 3, gap_before: 11,
            lines: [
              { type: "ctx", old: 14, new: 14, text: "  <head>" },
              { type: "del", old: 15, new: null, text: '  <link href="/static/styles.css?v=47" />' },
              { type: "add", old: null, new: 15, text: '  <link href="/static/styles.css?v=49" />' },
            ],
          },
          {
            old_start: 897, old_count: 2, new_start: 897, new_count: 2, gap_before: 876,
            lines: [
              { type: "del", old: 898, new: null, text: '  <script src="/static/app.js?v=48"></script>' },
              { type: "add", old: null, new: 898, text: '  <script src="/static/app.js?v=49"></script>' },
            ],
          },
        ],
      },
    ],
  };

  const ctx = mountApp({
    authed: true,
    initialCid: "c-diff",
    routes: {
      "GET /api/conversations": () => okJson({
        conversations: [{ id: "c-diff", title: "Diff Chat", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" }],
      }),
      "GET /api/conversations/c-diff": () => okJson({
        conversation: { id: "c-diff", title: "Diff Chat", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" },
        messages: [
          { id: "u1", role: "user", content: "Bump static cache versions", status: "done" },
          { id: "a1", role: "assistant", content: "Updated cache versions.", status: "done", segments: [{ type: "text", text: "Updated cache versions." }, fcSeg] },
        ],
        running: false,
      }),
    },
  });
  try {
    await ctx.flush(15);
    const doc = ctx.document;
    const card = doc.querySelector(".fc-card");
    assert.ok(card, "inline .fc-card should render");
    assert.ok(card.textContent.includes("1 file changed"));
    assert.ok(card.textContent.includes("+2"));
    assert.ok(card.textContent.includes("-2"));
    assert.ok(card.textContent.includes("index.html"));

    // Toggle collapse on inline card
    card.querySelector(".fc-toggle").click();
    assert.ok(card.classList.contains("is-collapsed"));
    card.querySelector(".fc-toggle").click();
    assert.ok(!card.classList.contains("is-collapsed"));

    // Click Review button -> opens #diff-review-modal with hunks, gaps, and inline highlights
    card.querySelector(".fc-review-btn").click();
    const modal = doc.getElementById("diff-review-modal");
    assert.ok(!modal.classList.contains("hidden"));
    assert.equal(doc.getElementById("diff-review-prompt").textContent, "Bump static cache versions");
    assert.ok(doc.getElementById("diff-review-body").textContent.includes("+876 more lines"));
    const delHl = doc.querySelector("#diff-review-body mark.dr-hl-del");
    const addHl = doc.querySelector("#diff-review-body mark.dr-hl-add");
    assert.ok(delHl && delHl.textContent === "47");
    assert.ok(addHl && addHl.textContent === "49");

    // Toggle-all collapses and expands all file accordions
    doc.getElementById("btn-diff-review-toggle-all").click();
    assert.ok(doc.querySelector("#diff-review-body .dr-file").classList.contains("is-collapsed"));
    doc.getElementById("btn-diff-review-toggle-all").click();
    assert.ok(!doc.querySelector("#diff-review-body .dr-file").classList.contains("is-collapsed"));

    // Close modal
    doc.getElementById("btn-close-diff-review").click();
    assert.ok(modal.classList.contains("hidden"));
  } finally {
    ctx.cleanup();
  }
});

test("steered queue banner clears automatically once the agent accepts and processes the steered message", async () => {
  let convFetches = 0;
  const ctx = mountApp({
    authed: true,
    initialCid: "c-steer",
    routes: {
      "GET /api/conversations": () => okJson({
        conversations: [{ id: "c-steer", title: "Steer Chat", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" }],
      }),
      "GET /api/conversations/c-steer": () => {
        convFetches += 1;
        if (convFetches === 1) {
          return okJson({
            conversation: { id: "c-steer", title: "Steer Chat", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" },
            messages: [
              { id: "u1", role: "user", content: "Original prompt", status: "done" },
              { id: "a1", role: "assistant", content: "Working", status: "streaming" },
            ],
            running: true,
            queue: ["Switch to plan B"],
            gen: 1,
          });
        }
        return okJson({
          conversation: { id: "c-steer", title: "Steer Chat", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" },
          messages: [
            { id: "u1", role: "user", content: "Original prompt", status: "done" },
            { id: "a1", role: "assistant", content: "Working", status: "done" },
            { id: "u2", role: "user", content: "Switch to plan B", status: "done" },
            { id: "a2", role: "assistant", content: "Switched to plan B!", status: "done" },
          ],
          running: false,
          queue: [],
          gen: 2,
        });
      },
      "GET /api/conversations/c-steer/stream": () => ({
        ok: true,
        status: 200,
        headers: { get: () => "text/event-stream" },
        body: sseBody([
          ["text", { delta: "Wrapping up..." }],
          ["done", { message_id: "a1", stop_reason: "steered" }],
        ]),
      }),
    },
  });
  try {
    await ctx.flush(25);
    const banner = ctx.document.getElementById("queue-banner");
    assert.ok(banner.classList.contains("hidden"), "queue-banner must hide after steered turn is accepted");
  } finally {
    ctx.cleanup();
  }
});

test("deleting the last conversation clears boot cache, stored cid, and chat UI even on refresh", async () => {
  const ctx = mountApp({
    authed: true,
    initialCid: "c-only",
    routes: {
      "GET /api/conversations": () => okJson({
        conversations: [{ id: "c-only", title: "Only Chat", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" }],
      }),
      "GET /api/conversations/c-only": () => okJson({
        conversation: { id: "c-only", title: "Only Chat", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" },
        messages: [{ id: "m1", role: "user", content: "Hello world", status: "done" }],
        running: false,
      }),
      "DELETE /api/conversations/c-only": () => okJson({ ok: true }),
    },
  });
  try {
    await ctx.flush(15);
    const doc = ctx.document;
    assert.ok(doc.getElementById("messages").textContent.includes("Hello world"));
    assert.ok(ctx.window.localStorage.getItem("agy_boot_cache_v1"));

    doc.querySelector(".conv-act-btn.del").click();
    await ctx.flush(15);

    assert.equal(ctx.window.localStorage.getItem("agy_boot_cache_v1"), null, "boot cache must be purged");
    assert.equal(ctx.window.localStorage.getItem("agy_last_cid"), null, "last cid must be cleared");
    assert.equal(ctx.window.sessionStorage.getItem("agy_tab_cid"), null, "tab cid must be cleared");
    assert.ok(!doc.getElementById("messages").textContent.includes("Hello world"), "deleted chat messages must be cleared");
    assert.ok(!doc.getElementById("empty-state").classList.contains("hidden"), "empty state must be shown");
  } finally {
    ctx.cleanup();
  }
});

test("clicking stop immediately halts steps-table loading dots and shows Cancelled state", async () => {
  let resolveStream;
  const ctx = mountApp({
    authed: true,
    initialCid: "c-stop-steps",
    routes: {
      "GET /api/conversations": () => okJson({
        conversations: [{ id: "c-stop-steps", title: "Stop Test", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" }],
      }),
      "GET /api/conversations/c-stop-steps": () => okJson({
        conversation: { id: "c-stop-steps", title: "Stop Test", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" },
        messages: [
          { id: "u1", role: "user", content: "Do work", status: "done" },
          {
            id: "a1",
            role: "assistant",
            content: "",
            status: "streaming",
            segments: [{ type: "steps", steps: [{ title: "Inspect repo", status: "in_progress" }, { title: "Deploy", status: "pending" }] }],
          },
        ],
        running: true,
        gen: 1,
      }),
      "GET /api/conversations/c-stop-steps/stream": () => ({
        ok: true,
        status: 200,
        headers: { get: () => "text/event-stream" },
        body: {
          getReader() {
            let sent = false;
            return {
              async read() {
                if (!sent) {
                  sent = true;
                  return {
                    done: false,
                    value: new TextEncoder().encode(
                      'event: steps\ndata: {"steps":[{"title":"Inspect repo","status":"in_progress"},{"title":"Deploy","status":"pending"}]}\n\n'
                    ),
                  };
                }
                await new Promise((r) => { resolveStream = r; });
                return { done: true, value: undefined };
              },
              cancel() { if (resolveStream) resolveStream(); },
            };
          },
        },
      }),
      "POST /api/conversations/c-stop-steps/cancel": () => okJson({ ok: true }),
    },
  });
  try {
    await ctx.flush(15);
    const doc = ctx.document;
    assert.ok(doc.querySelector(".agy-steps-card .agy-step-dots"), "spinner should be active while streaming");

    doc.getElementById("btn-stop").click();
    await ctx.flush(10);

    assert.equal(doc.querySelector(".agy-steps-card .agy-step-dots"), null, "spinner must stop immediately on cancel");
    assert.ok(doc.querySelector(".agy-steps-card.is-cancelled"), "steps card should show cancelled state");
    assert.ok(doc.querySelector(".agy-steps-cancelled")?.textContent.includes("Cancelled"));
    if (resolveStream) resolveStream();
    await ctx.flush(5);
  } finally {
    if (resolveStream) resolveStream();
    ctx.cleanup();
  }
});

test("exporting a missing/404 conversation shows toast and removes stale row instead of navigating away", async () => {
  const ctx = mountApp({
    authed: true,
    initialCid: "c-stale",
    routes: {
      "GET /api/conversations": () => okJson({
        conversations: [{ id: "c-stale", title: "Stale Chat", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" }],
      }),
      "GET /api/conversations/c-stale": () => okJson({
        conversation: { id: "c-stale", title: "Stale Chat", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" },
        messages: [{ id: "m1", role: "user", content: "Hi", status: "done" }],
        running: false,
      }),
      "GET /api/conversations/c-stale/export": () => okJson({ detail: "Conversation not found" }, 404),
    },
  });
  try {
    await ctx.flush(15);
    const doc = ctx.document;
    doc.querySelector(".conv-act-btn.exp").click();
    await ctx.flush(15);
    assert.ok(doc.getElementById("toast").textContent.includes("Conversation not found"), "toast should report 404 cleanly");
    assert.equal(doc.querySelectorAll(".conv-item").length, 0, "stale 404 conversation should be pruned from sidebar");
  } finally {
    ctx.cleanup();
  }
});

test("agent-shared file cards render with badges, preview modal, and download button", async () => {
  const sharedSeg = {
    type: "shared_files",
    files: [
      {
        id: "abc1234567",
        stored_name: "abc1234567_audit-report.md",
        name: "audit-report.md",
        size: 2048,
        ext: "md",
        mime: "text/markdown",
        is_image: false,
        is_pdf: false,
        description: "Weekly server health report",
        url: "/api/shared/abc1234567_audit-report.md",
        preview_url: "/api/shared/abc1234567_audit-report.md/preview",
      },
    ],
  };

  let previewFetched = false;
  let downloadedUrl = "";
  const ctx = mountApp({
    authed: true,
    initialCid: "c-share",
    routes: {
      "GET /api/conversations": () => okJson({
        conversations: [{ id: "c-share", title: "Share Chat", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" }],
      }),
      "GET /api/conversations/c-share": () => okJson({
        conversation: { id: "c-share", title: "Share Chat", workspace: "/workspace", backend: "strata", proxy_mode: "lms2-proxy" },
        messages: [
          { id: "u1", role: "user", content: "Generate a report", status: "done" },
          { id: "a1", role: "assistant", content: "Here is your report.", status: "done", segments: [{ type: "text", text: "Here is your report." }, sharedSeg] },
        ],
        running: false,
      }),
      "GET /api/shared/abc1234567_audit-report.md/preview": () => {
        previewFetched = true;
        return okJson({
          filename: "audit-report.md",
          size: 2048,
          is_pdf: false,
          is_image: false,
          url: "/api/shared/abc1234567_audit-report.md",
          content: "# Weekly Audit\nAll systems green.",
          text: "# Weekly Audit\nAll systems green.",
        });
      },
    },
  });
  try {
    await ctx.flush(15);
    const doc = ctx.document;
    const card = doc.querySelector(".shared-file-card");
    assert.ok(card, "expected .shared-file-card in assistant message");
    assert.ok(card.textContent.includes("audit-report.md"));
    assert.ok(card.textContent.includes("Weekly server health report"));
    assert.ok(card.querySelector(".upload-badge.ub-md"), "expected MD badge class");

    // Clicking Preview opens the upload viewer modal and loads the preview text
    card.querySelector(".act-shared-preview").click();
    await ctx.flush(15);
    assert.ok(previewFetched, "expected preview endpoint to be fetched");
    assert.ok(!doc.getElementById("upload-viewer-modal").classList.contains("hidden"));
    assert.ok(doc.getElementById("uv-body").textContent.includes("All systems green."));

    // Clicking Download invokes downloadViaFetch with the shared URL
    ctx.window.Agy.downloadViaFetch = (url) => { downloadedUrl = url; };
    card.querySelector(".act-shared-download").click();
    assert.equal(downloadedUrl, "/api/shared/abc1234567_audit-report.md");
  } finally {
    ctx.cleanup();
  }
});
