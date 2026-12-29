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

const CONV = {
  conversation: {
    id: "c1",
    title: "Tool Stacking",
    workspace: "/workspace",
    backend: "strata",
    proxy_mode: "direct",
    model: "auto",
    persona_id: "default",
    lightweight: true,
    allow_all_tools: true,
    allow_outside_reads: true,
    review_file_edits: true,
    mcp_servers: [],
  },
  messages: [],
  total_messages: 0,
  has_more: false,
  running: false,
  queue: [],
  artifacts: [],
  pending_approvals: [],
};

test("live tool calls open activity list, stack during streaming, and do not overwrite repeated IDs", async () => {
  let releaseDone;
  const doneGate = new Promise((resolve) => {
    releaseDone = resolve;
  });

  const encoder = new TextEncoder();
  let streamCtrl;
  const body = new ReadableStream({
    start(controller) {
      streamCtrl = controller;
      const emit = (ev, data) => {
        controller.enqueue(encoder.encode(`event: ${ev}\ndata: ${JSON.stringify(data)}\n\n`));
      };
      emit("start", { user_message_id: "u1", assistant_message_id: "a1" });
      emit("tool_call", { id: "call_1", name: "read_file", args: { Path: "/workspace/a.rs" }, status: "running" });
      emit("tool_result", { id: "call_1", name: "read_file", status: "done", result: "first" });
      // Model/provider reuses "call_1" on the next step:
      emit("tool_call", { id: "call_1", name: "edit_file", args: { Path: "/workspace/b.rs" }, status: "running" });
      emit("tool_result", { id: "call_1", name: "edit_file", status: "done", result: "second" });
      emit("tool_call", { id: "call_1", name: "run_command", args: { CommandLine: "cargo test" }, status: "running" });
      doneGate.then(() => {
        emit("tool_result", { id: "call_1", name: "run_command", status: "done", result: "third" });
        emit("text", { delta: "All 3 tools completed." });
        emit("done", { message_id: "a1" });
        controller.close();
      });
    },
  });

  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/conversations": jsonRoute({ conversations: [CONV.conversation] }),
      "GET /api/conversations/c1": jsonRoute(CONV),
      "POST /api/conversations/c1/chat": () => ({
        ok: true,
        status: 200,
        headers: { get: () => "text/event-stream" },
        body,
      }),
    },
  });

  try {
    await ctx.flush(15);
    const doc = ctx.document;
    const sendPromise = ctx.window.Agy.sendPrompt("run multiple tools");
    await ctx.flush(20);

    // While still streaming (before done), .agy-activity must be OPEN and all 3 stacked rows visible.
    const actLive = doc.querySelector(".msg-assistant > details.agy-activity.is-live");
    assert.ok(actLive, "expected live .agy-activity accordion");
    assert.equal(actLive.open, true, "activity accordion must stay open while generating so tool rows stack visibly");
    assert.equal(ctx.window.Agy.state.autoScroll, true, "auto-opening activity must not disable autoScroll");

    const liveRows = [...actLive.querySelectorAll(".agy-act-row")];
    assert.equal(liveRows.length, 3, "all 3 tool calls must stack instead of overwriting the first slot");
    assert.match(liveRows[0].textContent, /Analyzed.*a\.rs/s);
    assert.match(liveRows[1].textContent, /Edited.*b\.rs/s);
    assert.match(liveRows[2].textContent, /Running Rust tests/s);

    // Finish the turn; accordion settles closed and preserves all 3 rows in history.
    releaseDone();
    await sendPromise;
    await ctx.flush(20);

    assert.equal(actLive.open, false, "activity accordion collapses cleanly once done");
    const finalRows = [...actLive.querySelectorAll(".agy-act-row")];
    assert.equal(finalRows.length, 3, "all 3 stacked tool rows must persist after done");
    assert.match(finalRows[2].textContent, /Ran Rust tests/s);
    const asst = ctx.window.Agy.state.messages.find((m) => m.role === "assistant");
    assert.equal(asst.tools.length, 3, "state.messages tool array must retain all 3 tools");
    assert.equal(new Set(asst.tools.map((t) => t.id)).size, 3, "client tool IDs must be deduplicated cleanly");
  } finally {
    try { streamCtrl?.close(); } catch {}
    ctx.cleanup();
  }
});

test("renderMessageNode preserves all tools when persisted history contains duplicate IDs and opens active turns", async () => {
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/conversations": jsonRoute({ conversations: [CONV.conversation] }),
      "GET /api/conversations/c1": jsonRoute({
        ...CONV,
        messages: [
          { id: "u1", role: "user", content: "inspect" },
          {
            id: "a1",
            role: "assistant",
            content: "",
            status: "streaming",
            tools: [
              { id: "call_1", name: "read_file", status: "done", args: { Path: "/workspace/first.py" } },
              { id: "call_1", name: "edit_file", status: "running", args: { Path: "/workspace/second.py" } },
            ],
            segments: [
              { type: "tool", tool_id: "call_1" },
              { type: "tool", tool_id: "call_1" },
            ],
          },
        ],
        total_messages: 2,
      }),
    },
  });

  try {
    await ctx.flush(20);
    const doc = ctx.document;
    const act = doc.querySelector(".msg-assistant > details.agy-activity");
    assert.ok(act, "expected .agy-activity");
    assert.equal(act.open, true, "active streaming message from history must open activity stack");
    const rows = [...act.querySelectorAll(".agy-act-row")];
    assert.equal(rows.length, 2, "both tools with duplicate id must render");
    assert.match(rows[0].textContent, /Analyzed.*first\.py/s);
    assert.match(rows[1].textContent, /Editing.*second\.py/s);
  } finally {
    ctx.cleanup();
  }
});
