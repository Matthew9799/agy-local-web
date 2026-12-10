import test from "node:test";
import assert from "node:assert/strict";
import { mountApp, sseBody } from "./helpers.mjs";

const okJson = (obj) => () => ({
  ok: true,
  status: 200,
  headers: { get: () => "application/json" },
  json: async () => obj,
  text: async () => JSON.stringify(obj),
});

const sse = (events) => () => ({
  ok: true,
  status: 200,
  headers: { get: () => "text/event-stream" },
  body: sseBody(events),
});

const convRoute = okJson({
  conversation: { id: "c1", title: "First Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] },
  messages: [
    { id: "m1", role: "user", content: "Hello", status: "done", tools: [] },
    {
      id: "m2",
      role: "assistant",
      content: "partial answer so far",
      thoughts: "",
      tools: [],
      segments: [
        { type: "steps", steps: [
          { title: "Map Architecture", status: "done" },
          { title: "Fix Reconnect Bug", status: "in_progress" },
          { title: "Ship It", status: "pending" },
        ] },
        { type: "text", text: "partial answer so far" },
      ],
      usage: {},
      status: "streaming",
    },
  ],
  total_messages: 2, has_more: false, gen: 3, running: true, queue: [], artifacts: [], pending_approvals: [],
});

// ---------------------------------------------------------------------------
// v5.2.2: "table UI not updating" regression — the steps card (plan checklist)
// must survive a reconnect whose stream fails, and the reconnect replay must
// reset local buffers on the FIRST frame (never before the fetch) so a failed
// stream can no longer blank the message.
// ---------------------------------------------------------------------------

test("failed reconnect stream keeps the existing steps card and message intact", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    // Boot prefetch serves the live state (running turn + steps card).
    ctx.setRoute("GET /api/conversations/c1", convRoute);
    // Every reconnect attempt fails hard (network error).
    ctx.setRoute("GET /api/conversations/c1/stream", () => Promise.reject(new Error("network down")));
    ctx.setRoute("GET /api/conversations/c1/approvals", okJson({ pending: [], running: true }));

    await ctx.flush(20);
    const doc = ctx.document;

    // The message area must still show the persisted assistant message —
    // the old bug wiped buffers before the fetch, leaving it EMPTY.
    const box = doc.getElementById("messages");
    assert.ok(
      box.textContent.includes("partial answer so far"),
      "assistant content must survive a fully failed reconnect stream",
    );
    assert.ok(
      box.textContent.includes("Fix Reconnect Bug"),
      "the persisted steps card must survive a fully failed reconnect stream",
    );
    assert.equal(
      doc.querySelectorAll(".agy-steps-card").length,
      1,
      "exactly one steps card after failed reconnects",
    );
  } finally {
    ctx.cleanup();
  }
});

test("reconnect replay resets buffers on first frame and updates the steps card in place", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    // Boot serves a STALE local state (no steps, no content) with a running turn.
    ctx.setRoute("GET /api/conversations/c1", okJson({
      conversation: { id: "c1", title: "First Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] },
      messages: [
        { id: "m1", role: "user", content: "Hello", status: "done", tools: [] },
        { id: "m2", role: "assistant", content: "", thoughts: "", tools: [], segments: [], usage: {}, status: "streaming" },
      ],
      total_messages: 2, has_more: false, gen: 3, running: true, queue: [], artifacts: [], pending_approvals: [],
    }));
    // Reconnect replay: authoritative frames replace the stale local state.
    ctx.setRoute("GET /api/conversations/c1/stream", sse([
      ["start", { user_message_id: "u1", assistant_message_id: "m2" }],
      ["steps", { steps: [
        { title: "Map Architecture", status: "done" },
        { title: "Fix Reconnect Bug", status: "done" },
        { title: "Ship It", status: "in_progress" },
      ] }],
      ["text", { delta: " resumed answer" }],
      ["done", {}],
    ]));
    ctx.setRoute("GET /api/conversations/c1/approvals", okJson({ pending: [], running: false }));

    await ctx.flush(20);
    const doc = ctx.document;

    // Trigger the auto-attach reconnect (visibilitychange -> approvals running).
    Object.defineProperty(doc, "visibilityState", { value: "visible", configurable: true });
    doc.dispatchEvent(new ctx.window.Event("visibilitychange"));
    await ctx.flush(40);

    const cards = doc.querySelectorAll(".agy-steps-card");
    assert.equal(cards.length, 1, `exactly one steps card after replay; got ${cards.length}`);
    const card = cards[0];
    assert.ok(card.textContent.includes("Ship It"), "replay must render the updated checklist");
    const rows = card.querySelectorAll(".agy-steps-row");
    assert.equal(rows.length, 3, "row count must stay locked at 3");
    // Steps card sits at the END of the assistant wrap (consistent placement —
    // the old SSE handler inserted at firstChild while re-render appended last).
    const wrap = card.closest(".msg-assistant");
    assert.ok(wrap, "steps card must live inside an assistant wrap");
    const footer = wrap.querySelector(":scope > .msg-footer");
    const expected = footer ? footer.previousElementSibling : wrap.lastElementChild;
    assert.equal(expected, card, "steps card must sit directly before the footer (consistent placement)");
  } finally {
    ctx.cleanup();
  }
});