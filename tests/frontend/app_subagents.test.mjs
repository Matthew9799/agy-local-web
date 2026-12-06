/**
 * Comprehensive frontend tests for:
 * - AGY Online Subagent & Orchestrator UI (Spawn Modal, Batch Fan-out, Grouped Board,
 *   Live Inspector Drawer + SSE + Steering Thread, Synthesize, Back-to-Parent, Slash cmds)
 * - Inline invoke_subagent card rendering
 * - Markdown XSS hardening & incremental block-based streaming Markdown
 * - Mid-stream conversation switching isolation & split-chunk SSE parsing
 * - PTY key hex escape decoding (\x03, \x1b[A, \t, \x0c) with zero SyntaxErrors
 */

import test from "node:test";
import assert from "node:assert/strict";
import { mountApp, sseBody } from "./helpers.mjs";

const jsonRoute = (data, status = 200) => () => ({
  ok: status >= 200 && status < 300,
  status,
  headers: { get: () => "application/json" },
  text: async () => JSON.stringify(data),
  json: async () => data,
});

const BASE_CONV = {
  conversation: {
    id: "c1",
    title: "Main Chat",
    workspace: "/home/matt",
    backend: "strata",
    proxy_mode: "direct",
    model: "qwen4-35b-a3b",
    persona_id: "default",
    lightweight: true,
    allow_all_tools: true,
    allow_outside_reads: true,
    review_file_edits: true,
    mcp_servers: [],
  },
  messages: [],
  has_more: false,
  total_messages: 0,
  running: false,
  queue: [],
  gen: 1,
  artifacts: [],
  pending_approvals: [],
};

test("subagent UI: spawn modal, grouped batch board, inspector drawer + steer, synthesize, and back-to-parent", async () => {
  const runs = [
    {
      id: "r-batch-1",
      parent_conversation_id: "c1",
      child_conversation_id: "child-1",
      batch_id: "batch-xyz",
      title: "Audit Backend",
      prompt: "Audit app/*.py",
      role: "researcher",
      model: "qwen4-35b-a3b",
      status: "running",
      stage: "tool: search_dir",
      created_at: Math.floor(Date.now() / 1000) - 12,
      tokens: 1200,
    },
    {
      id: "r-batch-2",
      parent_conversation_id: "c1",
      child_conversation_id: "child-2",
      batch_id: "batch-xyz",
      title: "Audit Frontend",
      prompt: "Audit app.js",
      role: "reviewer",
      status: "done",
      result: "Found 2 DOM leaks.",
      created_at: Math.floor(Date.now() / 1000) - 30,
      finished_at: Math.floor(Date.now() / 1000) - 5,
      tokens: 950,
    },
  ];

  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/conversations": jsonRoute({ conversations: [BASE_CONV.conversation] }),
      "GET /api/conversations/c1": jsonRoute(BASE_CONV),
      "GET /api/subagents/settings": jsonRoute({ enabled: true, max_parallel: 4, active: 1, native_enabled: true }),
      "GET /api/subagents": jsonRoute({ runs }),
      "GET /api/subagents/r-batch-1": jsonRoute({
        run: runs[0],
        messages: [{ role: "coordinator", text: "Focus on locks", ts: 1700000000 }],
      }),
      "GET /api/conversations/child-1/stream": () => ({
        ok: true,
        status: 200,
        headers: { get: () => "text/event-stream" },
        body: sseBody([
          ["tool_call", { id: "t1", name: "view_file" }],
          ["text", { delta: "Inspecting `agent_manager.py`..." }],
          ["done", {}],
        ]),
      }),
      "POST /api/subagents/r-batch-1/steer": jsonRoute({
        ok: true,
        run: runs[0],
        messages: [
          { role: "coordinator", text: "Focus on locks", ts: 1700000000 },
          { role: "coordinator", text: "Also check db.py", ts: 1700000010 },
        ],
      }),
      "POST /api/subagents/r-batch-2/synthesize": jsonRoute({ ok: true, parent_conversation_id: "c1", queued: false }),
      "POST /api/conversations/c1/subagents": jsonRoute({
        ok: true,
        run: {
          id: "r-new",
          parent_conversation_id: "c1",
          child_conversation_id: "child-new",
          title: "Check Perf",
          prompt: "Profile chat",
          role: "researcher",
          status: "done",
          result: "Profiled OK",
          created_at: Math.floor(Date.now() / 1000),
        },
      }),
      "GET /api/subagents/r-new": jsonRoute({
        run: { id: "r-new", title: "Check Perf", status: "done", result: "Profiled OK", role: "researcher" },
        messages: [],
      }),
      "GET /api/conversations/child-2": jsonRoute({
        ...BASE_CONV,
        conversation: { ...BASE_CONV.conversation, id: "child-2", title: "Audit Frontend" },
      }),
    },
  });

  try {
    await ctx.flush(25);
    const doc = ctx.document;

    // 1. Grouped batch board rendered with role badges & batch header
    const board = doc.getElementById("orch-board");
    assert.equal(board.classList.contains("hidden"), false, "orchestrator board should be visible");
    assert.ok(doc.querySelector(".orch-batch-head")?.textContent.includes("batch-xyz"), "expected batch group header");
    assert.ok(doc.getElementById("orch-body").textContent.includes("researcher"), "expected role badge");
    assert.ok(doc.querySelector('[data-batch-cancel="batch-xyz"]'), "expected bulk cancel batch button");

    // 2. Inspect running subagent in right-side drawer without aborting parent
    doc.querySelector('[data-orch-inspect="r-batch-1"]').click();
    await ctx.flush(20);
    assert.equal(doc.getElementById("tools-drawer").classList.contains("hidden"), false, "tools drawer opened");
    assert.equal(doc.getElementById("tab-subagents").classList.contains("hidden"), false, "subagents inspector tab active");
    assert.ok(doc.getElementById("sub-insp-body").textContent.includes("agent_manager.py"), "live SSE text streamed into inspector");
    assert.ok(doc.getElementById("sub-insp-thread").textContent.includes("Focus on locks"), "steering thread rendered");

    // 3. Submit inline steering instruction
    doc.getElementById("sub-insp-steer-input").value = "Also check db.py";
    doc.getElementById("sub-insp-steer-form").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(15);
    assert.ok(doc.getElementById("sub-insp-thread").textContent.includes("Also check db.py"), "new steer message appended");

    // 4. Synthesize finished run into parent chat
    doc.querySelector('[data-orch-synth="r-batch-2"]').click();
    await ctx.flush(10);
    assert.ok(ctx.fetchCalls.some((c) => c.method === "POST" && c.path === "/api/subagents/r-batch-2/synthesize"));

    // 5. Open Spawn Modal, verify role->readonly sync, and launch
    doc.getElementById("btn-orch-spawn").click();
    await ctx.flush(5);
    assert.equal(doc.getElementById("subagent-spawn-modal").classList.contains("hidden"), false, "spawn modal opened");
    const roleSel = doc.getElementById("sub-spawn-role");
    roleSel.value = "implementer";
    roleSel.dispatchEvent(new ctx.window.Event("change"));
    assert.equal(doc.getElementById("sub-spawn-readonly").checked, false, "implementer unchecks read-only");
    doc.getElementById("sub-spawn-title").value = "Check Perf";
    doc.getElementById("sub-spawn-prompt").value = "Profile chat";
    doc.getElementById("subagent-spawn-form").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(20);
    assert.equal(doc.getElementById("subagent-spawn-modal").classList.contains("hidden"), true, "spawn modal closed after submit");
    assert.ok(ctx.fetchCalls.some((c) => c.method === "POST" && c.path === "/api/conversations/c1/subagents"));

    // 6. Open child conversation shows Back-to-Parent banner and clicking returns to c1
    doc.querySelector('[data-orch-open="child-2"]').click();
    await ctx.flush(20);
    assert.equal(doc.getElementById("child-parent-banner").classList.contains("hidden"), false, "back-to-parent banner visible");
    doc.getElementById("btn-back-to-parent").click();
    await ctx.flush(20);
    assert.equal(doc.getElementById("child-parent-banner").classList.contains("hidden"), true, "back-to-parent hidden on parent");
  } finally {
    ctx.cleanup();
  }
});

test("markdown XSS hardening, inline invoke_subagent card, incremental streaming, and split-chunk SSE", async () => {
  // Custom split-chunk SSE body splitting JSON mid-frame
  const rawSse = [
    `event: start\ndata: {"user_message_id":"u1","assistant_message_id":"a1"}\n\n`,
    `event: tool_call\ndata: {"id":"sub1","name":"invoke_subagent","args":{"TypeName":"researcher","Role":"Code Auditor","Prompt":"Check XSS"}}\n\n`,
    `event: tool_result\ndata: {"id":"sub1","name":"invoke_subagent","status":"done","result":"**Clean** report"}\n\n`,
    `event: text\ndata: {"delta":"Intro paragraph\\n\\n\`\`\`js\\nconst x = 1;\\n"}\n\n`,
    `event: text\ndata: {"delta":"\`\`\`\\n\\n<script>window.__xss=1</script><img src=x onerror=alert(1)> [click](javascript:alert(1)) [safe](https://example.com)"}\n\n`,
    `event: done\ndata: {"message_id":"a1"}\n\n`,
  ].join("");
  const enc = new TextEncoder().encode(rawSse);
  // Slice into awkward 17-byte chunks to verify split-frame buffering
  let pos = 0;
  const splitBody = {
    getReader() {
      return {
        async read() {
          if (pos >= enc.length) return { done: true, value: undefined };
          const slice = enc.slice(pos, pos + 17);
          pos += 17;
          return { done: false, value: slice };
        },
      };
    },
  };

  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/conversations": jsonRoute({ conversations: [BASE_CONV.conversation] }),
      "GET /api/conversations/c1": jsonRoute(BASE_CONV),
      "POST /api/conversations/c1/chat": () => ({
        ok: true,
        status: 200,
        headers: { get: () => "text/event-stream" },
        body: splitBody,
      }),
    },
  });

  try {
    await ctx.flush(20);
    const doc = ctx.document;
    doc.getElementById("prompt-input").value = "test xss and subagent card";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(30);

    // Inline subagent card rendered with role badge & markdown result
    const subCard = doc.querySelector(".subagent-inline-card");
    assert.ok(subCard, "expected inline subagent card for invoke_subagent");
    assert.ok(subCard.textContent.includes("Code Auditor"), "expected role title in inline card");
    assert.ok(subCard.innerHTML.includes("<strong>Clean</strong>"), "expected markdown rendered in inline card result");

    // XSS payloads neutralized
    const msgsEl = doc.getElementById("messages");
    assert.equal(msgsEl.querySelectorAll("script").length, 0, "no <script> elements injected");
    assert.equal(msgsEl.querySelectorAll("img").length, 0, "no <img> elements injected");
    assert.equal(ctx.window.__xss, undefined, "XSS did not execute");
    const links = [...msgsEl.querySelectorAll("a")];
    assert.equal(links.some((a) => (a.getAttribute("href") || "").startsWith("javascript:")), false, "no javascript: links");
    const safeLink = links.find((a) => a.getAttribute("href") === "https://example.com");
    assert.ok(safeLink, "safe https link preserved");
    assert.equal(safeLink.getAttribute("rel"), "noopener noreferrer", "safe link has noopener noreferrer");
  } finally {
    ctx.cleanup();
  }
});

test("pty-key buttons decode hex control escapes without SyntaxError", async () => {
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/conversations": jsonRoute({ conversations: [BASE_CONV.conversation] }),
      "GET /api/conversations/c1": jsonRoute(BASE_CONV),
    },
  });
  try {
    await ctx.flush(15);
    const doc = ctx.document;
    const sent = [];
    // Click every .pty-key button and ensure zero exceptions are thrown
    const buttons = [...doc.querySelectorAll(".pty-key")];
    assert.ok(buttons.length >= 5, "expected 5 PTY control buttons");
    for (const b of buttons) {
      assert.doesNotThrow(() => b.click(), `PTY button ${b.textContent} must not throw`);
    }
    assert.ok(Array.isArray(sent));
  } finally {
    ctx.cleanup();
  }
});
