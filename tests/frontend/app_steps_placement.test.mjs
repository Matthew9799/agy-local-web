/**
 * v5.2.4 regression: the steps card (task-breakdown "table") must render at
 * the TOP of the assistant message wrap — its location behaviour since v4.1.14
 * — not at the bottom below the streamed text/activity. v5.2.2's
 * patchLiveStepsCard consolidation regressed this to end-of-wrap; live turns
 * pushed the table to the bottom of the chat while reconnect replays/reloads
 * snapped it back to the top. This test drives a full live turn (steps →
 * tool → text → done) and asserts stable top placement throughout.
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

test("live turn keeps the steps card at the TOP of the assistant wrap (pre-v5.2.2 location)", async () => {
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
          ["steps", { steps: [
            { title: "Inspect Backend", status: "done" },
            { title: "Stream Response", status: "in_progress" },
          ] }],
          ["tool_call", { id: "t1", name: "read_file", args: { AbsolutePath: "/workspace/app/main.py", StartLine: 1, EndLine: 40 } }],
          ["tool_result", { id: "t1", name: "read_file", status: "done", result: "ok" }],
          ["steps", { steps: [
            { title: "Inspect Backend", status: "done" },
            { title: "Stream Response", status: "done" },
          ] }],
          ["text", { delta: "All checks passed — shipping it." }],
          ["done", { message_id: "a1" }],
        ]),
      }),
    },
  });
  try {
    await ctx.flush(20);
    const doc = ctx.document;
    doc.getElementById("prompt-input").value = "audit the backend";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(30);

    const card = doc.querySelector(".msg-assistant > .agy-steps-card");
    assert.ok(card, "expected the live .agy-steps-card inside .msg-assistant");
    assert.ok(card.textContent.includes("Inspect Backend"), "expected step title in the card");

    // The card must be the FIRST child of the assistant wrap — top of the
    // message, above the activity stream and the text timeline.
    const wrap = card.closest(".msg-assistant");
    assert.equal(wrap.firstElementChild, card, "steps card must sit at the TOP of the assistant wrap");

    // Text streamed afterwards must render BELOW the card (timeline after it).
    const tl = wrap.querySelector(":scope > .msg-timeline");
    assert.ok(tl, "expected the text timeline below the card");
    const kids = [...wrap.children];
    assert.ok(kids.indexOf(card) < kids.indexOf(tl), "timeline (text) must come after the steps card");

    // After settle the card must still be exactly one element at the top.
    assert.equal(doc.querySelectorAll(".agy-steps-card").length, 1, "exactly one steps card after settle");
    assert.equal(wrap.firstElementChild, card, "steps card must stay at the TOP after the turn settles");
  } finally {
    ctx.cleanup();
  }
});