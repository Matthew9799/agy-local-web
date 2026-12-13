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

test("live SSE steps checklist renders in .msg-assistant, collapses activity, and stops spinning on done", async () => {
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
        body: sseBody([
          ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
          ["steps", { steps: [
            { title: "Inspect backend", status: "in_progress" },
            { title: "Run tests", status: "pending" },
          ] }],
          ["tool_call", { id: "t1", name: "read_file", args: { AbsolutePath: "/workspace/app/main.py", StartLine: 1, EndLine: 50 } }],
          ["tool_result", { id: "t1", name: "read_file", status: "done", result: "ok" }],
          ["text", { delta: "All checks passed." }],
          ["done", { message_id: "a1" }],
        ]),
      }),
    },
  });

  try {
    await ctx.flush(15);
    const doc = ctx.document;
    doc.getElementById("prompt-input").value = "audit backend";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(25);

    const card = doc.querySelector(".msg-assistant > .agy-steps-card");
    assert.ok(card, "expected live .agy-steps-card inside .msg-assistant");
    assert.ok(card.textContent.includes("Inspect backend"), "expected step title");
    assert.equal(card.querySelectorAll(".agy-step-dots").length, 0, "no spinning dots left after done");

    const act = doc.querySelector(".msg-assistant > details.agy-activity");
    assert.ok(act, "expected collapsible .agy-activity stream");
    assert.equal(act.open, false, "activity stream must stay collapsed by default");
    assert.equal(act.classList.contains("is-live"), false, "activity stream settled after done");
    assert.equal(act.querySelectorAll(".agy-working-line").length, 0, "working line removed after done");
  } finally {
    ctx.cleanup();
  }
});

test("obsidian topbar title sync, sidebar compact age / blue dot, and max_parallel=0 save", async () => {
  let savedPayload = null;
  const nowSec = Math.floor(Date.now() / 1000);
  const convs = [
    { ...BASE_CONV.conversation, id: "c1", title: "Agy Review", updated_at: nowSec - 1800, running: false },
    { ...BASE_CONV.conversation, id: "c2", title: "Live Worker", updated_at: nowSec - 10, running: true },
  ];
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/conversations": jsonRoute({ conversations: convs }),
      "GET /api/conversations/c1": jsonRoute({ ...BASE_CONV, conversation: convs[0], messages: [], total_messages: 0 }),
      "GET /api/subagents/settings": jsonRoute({ enabled: true, max_parallel: 0, active: 0, native_enabled: false, orchestrator_only: true }),
      "PUT /api/subagents/settings": (opts) => {
        savedPayload = JSON.parse(opts.body);
        return jsonRoute({ ok: true, enabled: savedPayload.enabled, max_parallel: savedPayload.max_parallel, active: 0, native_enabled: false, orchestrator_only: true })();
      },
    },
  });

  try {
    await ctx.flush(20);
    const doc = ctx.document;
    assert.equal(doc.getElementById("topbar-conv-title").textContent, "Agy Review");
    assert.ok(doc.querySelector(".conv-item .conv-age")?.textContent.includes("m"), "expected compact age label");
    assert.ok(doc.querySelector(".conv-item.is-running .conv-blue-dot"), "expected blue running dot on active chat");

    doc.getElementById("subagents-max-parallel").value = "0";
    doc.getElementById("btn-subagents-save").click();
    await ctx.flush(15);
    assert.equal(savedPayload?.max_parallel, 0, "max_parallel=0 must not be coerced to 1 or 2");
    assert.equal(doc.getElementById("subagents-badge").textContent, "Disabled (0 slots)");
  } finally {
    ctx.cleanup();
  }
});

test("inline invoke_subagent card inspects real subagent_run_id, maps Role pill, and renders inspector runs switcher", async () => {
  let inspectedUrl = "";
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/conversations": jsonRoute({
        conversations: [{ id: "c1", title: "Orch Chat", workspace: "/tmp", backend: "strata", proxy_mode: "lms2-proxy" }],
      }),
      "GET /api/conversations/c1": jsonRoute({
        conversation: { id: "c1", title: "Orch Chat", workspace: "/tmp", backend: "strata", proxy_mode: "lms2-proxy" },
        messages: [
          { id: "u1", role: "user", content: "Audit backend", status: "done" },
          {
            id: "a1",
            role: "assistant",
            content: "Audit complete.",
            status: "done",
            tools: [
              {
                id: "call_openai_99",
                subagent_run_id: "run_real_42",
                name: "invoke_subagent",
                args: { Role: "Backend Security Auditor", Prompt: "Check auth routes" },
                status: "done",
                result: "All routes secured.",
                tokens: 1800,
                duration_s: 4.2,
              },
            ],
            segments: [
              { type: "tool", tool_id: "call_openai_99" },
              { type: "text", text: "Audit complete." },
            ],
          },
        ],
        total_messages: 2,
        running: false,
      }),
      "GET /api/subagents/settings": jsonRoute({ enabled: true, max_parallel: 3, active: 0, native_enabled: true, orchestrator_only: true }),
      "GET /api/subagents": jsonRoute({
        runs: [
          {
            id: "run_real_42",
            parent_conversation_id: "c1",
            child_conversation_id: "child_42",
            title: "Backend Security Auditor",
            role: "Backend Security Auditor",
            prompt: "Check auth routes",
            status: "done",
            result: "All routes secured.",
            tokens: 1800,
            created_at: 1700000000,
            finished_at: 1700000004,
          },
        ],
      }),
      "GET /api/subagents/run_real_42": () => {
        inspectedUrl = "/api/subagents/run_real_42";
        return jsonRoute({
          run: {
            id: "run_real_42",
            parent_conversation_id: "c1",
            child_conversation_id: "child_42",
            title: "Backend Security Auditor",
            role: "Backend Security Auditor",
            prompt: "Check auth routes",
            status: "done",
            result: "All routes secured.",
            tokens: 1800,
            created_at: 1700000000,
            finished_at: 1700000004,
          },
          messages: [{ role: "user", text: "Check CSRF too" }],
        })();
      },
    },
  });
  try {
    await ctx.flush(25);
    const doc = ctx.document;
    const card = doc.querySelector(".agent-card");
    assert.ok(card, "expected inline .agent-card");
    assert.ok(card.querySelector(".agent-role-pill.role-reviewer"), "Auditor Role must map to role-reviewer pill");
    const inspBtn = card.querySelector("[data-sub-inspect]");
    assert.equal(inspBtn.dataset.subInspect, "run_real_42", "must target subagent_run_id, not OpenAI tool_call_id");

    inspBtn.click();
    await ctx.flush(20);
    assert.equal(inspectedUrl, "/api/subagents/run_real_42");
    assert.ok(doc.getElementById("sub-insp-body").textContent.includes("All routes secured."));
    assert.ok(doc.getElementById("sub-insp-thread").textContent.includes("Check CSRF too"));
    assert.ok(!doc.getElementById("sub-insp-runs-bar").classList.contains("hidden"), "runs switcher bar should render");
    assert.ok(doc.querySelector(".sub-insp-run-tab.active"), "active run tab should be highlighted");
  } finally {
    ctx.cleanup();
  }
});

test("dedicated slim-line subagents progress panel renders directly under the Plan table and supports Stop/Inspect", async () => {
  let cancelledId = "";
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/conversations": jsonRoute({
        conversations: [{ id: "c1", title: "Parallel Audit", workspace: "/tmp", backend: "strata", proxy_mode: "lms2-proxy" }],
      }),
      "GET /api/conversations/c1": jsonRoute({
        conversation: { id: "c1", title: "Parallel Audit", workspace: "/tmp", backend: "strata", proxy_mode: "lms2-proxy" },
        messages: [
          { id: "u1", role: "user", content: "Audit backend and frontend", status: "done" },
          {
            id: "a1",
            role: "assistant",
            content: "",
            status: "streaming",
            tools: [
              {
                id: "call_1",
                subagent_run_id: "run_a",
                name: "invoke_subagent",
                args: { Role: "Backend Security Auditor", Prompt: "Check auth" },
                status: "running",
                stage: "Running read_file (auth.rs)…",
              },
              {
                id: "call_2",
                subagent_run_id: "run_b",
                name: "invoke_subagent",
                args: { Role: "Frontend State Researcher", Prompt: "Check store" },
                status: "done",
                result: "State store looks clean.",
                tokens: 950,
                duration_s: 3,
              },
            ],
            segments: [
              { type: "steps", steps: [{ title: "Delegate Parallel Audits", status: "in_progress" }, { title: "Synthesize Findings", status: "pending" }] },
              { type: "tool", tool_id: "call_1" },
              { type: "tool", tool_id: "call_2" },
            ],
          },
        ],
        total_messages: 2,
        running: false,
      }),
      "GET /api/subagents/settings": jsonRoute({ enabled: true, max_parallel: 3, active: 1, native_enabled: true, orchestrator_only: true }),
      "GET /api/subagents": jsonRoute({
        runs: [
          { id: "run_a", parent_conversation_id: "c1", title: "Backend Security Auditor", role: "Backend Security Auditor", status: "running", stage: "Running read_file (auth.rs)…", created_at: 1700000000 },
          { id: "run_b", parent_conversation_id: "c1", title: "Frontend State Researcher", role: "Frontend State Researcher", status: "done", result: "State store looks clean.", tokens: 950, created_at: 1700000000, finished_at: 1700000003 },
        ],
      }),
      "POST /api/subagents/run_a/cancel": () => {
        cancelledId = "run_a";
        return jsonRoute({ ok: true })();
      },
    },
  });
  try {
    await ctx.flush(25);
    const doc = ctx.document;
    const stepsCard = doc.querySelector(".msg-assistant > .agy-steps-card");
    const subPanel = doc.querySelector(".msg-assistant > .agy-subagents-panel");
    assert.ok(stepsCard, "expected Plan table (.agy-steps-card)");
    assert.ok(subPanel, "expected dedicated slim-line subagents panel (.agy-subagents-panel)");
    assert.equal(stepsCard.nextElementSibling, subPanel, "subagents panel must sit directly under the Plan table");

    const lines = subPanel.querySelectorAll(".agy-subagent-line");
    assert.equal(lines.length, 2, "expected one slim line per subagent");
    assert.ok(lines[0].textContent.includes("Backend Security Auditor"));
    assert.ok(lines[0].textContent.includes("Running read_file (auth.rs)"));
    assert.ok(lines[1].textContent.includes("Frontend State Researcher"));
    assert.ok(lines[1].textContent.includes("State store looks clean."));

    const stopBtn = lines[0].querySelector("[data-sub-stop='run_a']");
    assert.ok(stopBtn, "running subagent line must have Stop button");
    stopBtn.click();
    await ctx.flush(15);
    assert.equal(cancelledId, "run_a", "clicking Stop must POST /api/subagents/:rid/cancel");
  } finally {
    ctx.cleanup();
  }
});
