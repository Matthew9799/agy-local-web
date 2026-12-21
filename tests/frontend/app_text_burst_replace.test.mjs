/**
 * v5.17.0 regression: streamed assistant text must REPLACE the prior text,
 * not accumulate behind it. Each LLM step emits its own text burst (pre-tool
 * narration, then the final reply). Only the latest burst may be visible
 * live, and the final burst is what persists. Deltas within one burst still
 * accumulate so a single response still types out normally.
 *
 * v5.17.3 sticky: the last burst must SURVIVE tool calls and text-less
 * steps. It disappears only when a new text delta arrives; a turn that
 * ends (done) after tool calls with no final text must keep the burst.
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

const CONV = {
  conversation: { id: "c1", title: "First Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] },
  messages: [],
  total_messages: 0,
  has_more: false,
  running: false,
  queue: [],
  artifacts: [],
  pending_approvals: [],
};

async function driveChat(ctx, prompt) {
  await ctx.flush(12); // let boot select the conversation before sending
  const doc = ctx.document;
  await ctx.window.Agy.sendPrompt(prompt);
  await ctx.flush(30);
  return doc;
}

test("text burst after a tool call replaces the prior burst (only final text persists)", async () => {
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
        body: sseBody([
          ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
          ["text", { delta: "Pre-tool narration that should vanish." }],
          ["tool_call", { id: "t1", name: "read_file", args: { AbsolutePath: "/workspace/app/main.py" } }],
          ["tool_result", { id: "t1", name: "read_file", status: "done", result: "ok" }],
          ["text", { delta: "Final answer." }],
          ["done", { message_id: "a1" }],
        ]),
      }),
    },
  });
  try {
    const doc = await driveChat(ctx, "do the work");
    const wrap = doc.querySelector("#messages .msg-assistant");
    const tl = wrap.querySelector(":scope > .msg-timeline");
    assert.ok(tl.textContent.includes("Final answer."), "final burst must be visible");
    assert.ok(
      !tl.textContent.includes("Pre-tool narration"),
      "prior burst must be replaced, not accumulated behind the final text",
    );
    const bodies = tl.querySelectorAll(":scope > .md-body");
    assert.equal(bodies.length, 1, "exactly one text body may remain in the timeline");
    assert.ok(bodies[0].textContent.includes("Final answer."), "the remaining body is the final burst");
  } finally {
    ctx.cleanup();
  }
});

test("deltas within a single burst accumulate (single response still types out)", async () => {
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
        body: sseBody([
          ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
          ["text", { delta: "Hello " }],
          ["text", { delta: "world" }],
          ["done", { message_id: "a1" }],
        ]),
      }),
    },
  });
  try {
    const doc = await driveChat(ctx, "say hello");
    const wrap = doc.querySelector("#messages .msg-assistant");
    const tl = wrap.querySelector(":scope > .msg-timeline");
    assert.ok(tl.textContent.includes("Hello world"), "both deltas of one burst must be present");
    assert.equal(tl.querySelectorAll(":scope > .md-body").length, 1, "one burst renders as one body");
  } finally {
    ctx.cleanup();
  }
});

test("sticky: text burst survives tool calls when the next step produces no text", async () => {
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
        body: sseBody([
          ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
          ["text", { delta: "Working on it now." }],
          ["tool_call", { id: "t1", name: "read_file", args: { AbsolutePath: "/workspace/app/main.py" } }],
          ["tool_result", { id: "t1", name: "read_file", status: "done", result: "ok" }],
          ["done", { message_id: "a1" }],
        ]),
      }),
    },
  });
  try {
    const doc = await driveChat(ctx, "do the work");
    const wrap = doc.querySelector("#messages .msg-assistant");
    const tl = wrap.querySelector(":scope > .msg-timeline");
    assert.ok(
      tl.textContent.includes("Working on it now."),
      "sticky burst must remain visible after tool calls with no following text",
    );
    const bodies = tl.querySelectorAll(":scope > .md-body");
    assert.equal(bodies.length, 1, "exactly one text body may remain in the timeline");
    assert.ok(bodies[0].textContent.includes("Working on it now."), "the remaining body is the sticky burst");
  } finally {
    ctx.cleanup();
  }
});

test("sticky: a second tool-only step does not blank the burst either", async () => {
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
        body: sseBody([
          ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
          ["text", { delta: "First status update." }],
          ["tool_call", { id: "t1", name: "read_file", args: { AbsolutePath: "/workspace/a.py" } }],
          ["tool_result", { id: "t1", name: "read_file", status: "done", result: "ok" }],
          ["tool_call", { id: "t2", name: "run_command", args: { CommandLine: "ls" } }],
          ["tool_result", { id: "t2", name: "run_command", status: "done", result: "ok" }],
          ["done", { message_id: "a1" }],
        ]),
      }),
    },
  });
  try {
    const doc = await driveChat(ctx, "run two tools");
    const wrap = doc.querySelector("#messages .msg-assistant");
    const tl = wrap.querySelector(":scope > .msg-timeline");
    assert.ok(tl.textContent.includes("First status update."), "burst must survive two tool-only steps");
    assert.equal(tl.querySelectorAll(":scope > .md-body").length, 1, "one text body only");
  } finally {
    ctx.cleanup();
  }
});

test("sticky: content_sync with empty content does not blank a sticky burst", async () => {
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
        body: sseBody([
          ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
          ["text", { delta: "Sticky reply." }],
          ["tool_call", { id: "t1", name: "read_file", args: { AbsolutePath: "/workspace/app/main.py" } }],
          ["content_sync", { content: "" }],
          ["done", { message_id: "a1" }],
        ]),
      }),
    },
  });
  try {
    const doc = await driveChat(ctx, "sync please");
    const wrap = doc.querySelector("#messages .msg-assistant");
    const tl = wrap.querySelector(":scope > .msg-timeline");
    assert.ok(tl.textContent.includes("Sticky reply."), "empty content_sync must not blank the sticky burst");
  } finally {
    ctx.cleanup();
  }
});

test("content_sync re-renders the synced content instead of keeping stale text", async () => {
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
        body: sseBody([
          ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
          ["text", { delta: "Clean reply <tool_call>leaked</tool_call>" }],
          ["content_sync", { content: "Clean reply" }],
          ["done", { message_id: "a1" }],
        ]),
      }),
    },
  });
  try {
    const doc = await driveChat(ctx, "sync please");
    const wrap = doc.querySelector("#messages .msg-assistant");
    const tl = wrap.querySelector(":scope > .msg-timeline");
    assert.ok(tl.textContent.includes("Clean reply"), "synced content must be visible");
    assert.ok(!tl.textContent.includes("leaked"), "leaked tool-call markup must not persist in the display");
  } finally {
    ctx.cleanup();
  }
});
