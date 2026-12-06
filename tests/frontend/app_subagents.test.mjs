/**
 * Comprehensive frontend tests for:
 * - Antigravity / Claude-grade automatic subagent UI (unified .agent-group,
 *   color-coded role pills, whisper-quiet #btn-live-agents chip, zero persistent
 *   composer board, Live Inspector Drawer + SSE + inline steering, Copy report)
 * - Markdown XSS hardening & incremental block-based streaming Markdown
 * - Split-chunk SSE frame parsing & .pty-key hex escape decoding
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
  messages: [
    {
      id: "m-asst",
      role: "assistant",
      content: "Summary ready.",
      thoughts: "",
      tools: [
        {
          id: "r-1",
          name: "invoke_subagent",
          args: { TypeName: "researcher", Role: "Backend Auditor", Prompt: "Audit app/*.py" },
          status: "running",
          stage: "Reading agent_manager.py…",
          result: "",
          tokens: 1200,
          duration_s: 12,
        },
        {
          id: "r-2",
          name: "invoke_subagent",
          args: { TypeName: "reviewer", Role: "Frontend Auditor", Prompt: "Audit app.js" },
          status: "done",
          result: "**Found** 2 DOM leaks.",
          tokens: 950,
          duration_s: 9,
        },
      ],
      segments: [
        { type: "tool", tool_id: "r-1" },
        { type: "tool", tool_id: "r-2" },
        { type: "text", text: "Summary ready." },
      ],
      status: "done",
    },
  ],
  has_more: false,
  total_messages: 1,
  running: false,
  queue: [],
  gen: 1,
  artifacts: [],
  pending_approvals: [],
};

test("automatic subagent UI: unified inline group, topbar live chip, inspector drawer + SSE + steering", async () => {
  const runs = [
    {
      id: "r-1",
      parent_conversation_id: "c1",
      child_conversation_id: "child-1",
      title: "Backend Auditor",
      prompt: "Audit app/*.py",
      role: "researcher",
      model: "qwen4-35b-a3b",
      status: "running",
      stage: "Reading agent_manager.py…",
      created_at: Math.floor(Date.now() / 1000) - 12,
      tokens: 1200,
    },
    {
      id: "r-2",
      parent_conversation_id: "c1",
      child_conversation_id: "child-2",
      title: "Frontend Auditor",
      prompt: "Audit app.js",
      role: "reviewer",
      status: "done",
      result: "**Found** 2 DOM leaks.",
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
      "GET /api/subagents/r-1": jsonRoute({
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
      "POST /api/subagents/r-1/steer": jsonRoute({
        ok: true,
        run: runs[0],
        messages: [
          { role: "coordinator", text: "Focus on locks", ts: 1700000000 },
          { role: "coordinator", text: "Also check db.py", ts: 1700000010 },
        ],
      }),
    },
  });

  try {
    await ctx.flush(25);
    const doc = ctx.document;

    // 1. No persistent #orch-board clutter; unified inline .agent-group rendered in chat timeline
    assert.equal(doc.getElementById("orch-board"), null, "no persistent orch-board above composer");
    const group = doc.querySelector(".agent-group");
    assert.ok(group, "expected unified .agent-group for parallel subagents");
    assert.ok(group.textContent.includes("Running 1 of 2 subagents"), "expected parallel group header");
    assert.equal(group.querySelectorAll(".agent-card").length, 2, "expected 2 grouped agent cards");

    // 2. Whisper-quiet topbar live chip visible while 1 agent running
    const chip = doc.getElementById("btn-live-agents");
    assert.equal(chip.classList.contains("hidden"), false, "live agents chip visible while running");
    assert.ok(chip.textContent.includes("1"), "live agents chip shows running count");

    // 3. Click Inspect on inline card opens right-side Agent Inspector drawer + live SSE
    doc.querySelector('[data-sub-inspect="r-1"]').click();
    await ctx.flush(20);
    assert.equal(doc.getElementById("tools-drawer").classList.contains("hidden"), false, "tools drawer opened");
    assert.equal(doc.getElementById("tab-subagents").classList.contains("hidden"), false, "agents inspector tab active");
    assert.ok(doc.getElementById("sub-insp-body").textContent.includes("agent_manager.py"), "live SSE streamed into inspector");
    assert.ok(doc.getElementById("sub-insp-thread").textContent.includes("Focus on locks"), "steering thread rendered");

    // 4. Submit inline steering instruction
    doc.getElementById("sub-insp-steer-input").value = "Also check db.py";
    doc.getElementById("sub-insp-steer-form").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(15);
    assert.ok(doc.getElementById("sub-insp-thread").textContent.includes("Also check db.py"), "new steer message appended");
  } finally {
    ctx.cleanup();
  }
});

test("markdown XSS hardening, inline subagent card, italic underscore, and split-chunk SSE", async () => {
  const rawSse = [
    `event: start\ndata: {"user_message_id":"u1","assistant_message_id":"a1"}\n\n`,
    `event: tool_call\ndata: {"id":"sub1","name":"invoke_subagent","args":{"TypeName":"researcher","Role":"Code Auditor","Prompt":"Check XSS"}}\n\n`,
    `event: tool_result\ndata: {"id":"sub1","name":"invoke_subagent","status":"done","result":"**Clean** _verified_ report"}\n\n`,
    `event: text\ndata: {"delta":"Intro paragraph\\n\\n\`\`\`js\\nconst x = 1;\\n"}\n\n`,
    `event: text\ndata: {"delta":"\`\`\`\\n\\n<script>window.__xss=1</script><img src=x onerror=alert(1)> [click](javascript:alert(1)) [safe](https://example.com)"}\n\n`,
    `event: done\ndata: {"message_id":"a1"}\n\n`,
  ].join("");
  const enc = new TextEncoder().encode(rawSse);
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
      "GET /api/conversations/c1": jsonRoute({ ...BASE_CONV, messages: [], total_messages: 0 }),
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

    const subCard = doc.querySelector(".agent-card");
    assert.ok(subCard, "expected .agent-card for invoke_subagent");
    assert.ok(subCard.textContent.includes("Code Auditor"), "expected role title in inline card");
    assert.ok(subCard.innerHTML.includes("<strong>Clean</strong>"), "expected bold rendered");
    assert.ok(subCard.innerHTML.includes("<em>verified</em>"), "expected underscore italic rendered");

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
      "GET /api/conversations/c1": jsonRoute({ ...BASE_CONV, messages: [], total_messages: 0 }),
    },
  });
  try {
    await ctx.flush(15);
    const doc = ctx.document;
    const buttons = [...doc.querySelectorAll(".pty-key")];
    assert.ok(buttons.length >= 5, "expected 5 PTY control buttons");
    for (const b of buttons) {
      assert.doesNotThrow(() => b.click(), `PTY button ${b.textContent} must not throw`);
    }
  } finally {
    ctx.cleanup();
  }
});
