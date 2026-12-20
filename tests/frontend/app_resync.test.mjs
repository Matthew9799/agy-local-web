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

const CONV = { id: "c1", title: "First Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] };

test("resync event triggers authoritative re-sync instead of finalizing a half-rendered row", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    // Lagged broadcast: server closes the stream with a `resync` frame after
    // emitting one text delta, having missed later deltas.
    ctx.setRoute("GET /api/conversations/c1/stream", sse([
      ["text", { delta: "partial only" }],
      ["resync", { lagged: true, gen: 3 }],
    ]));
    ctx.setRoute("GET /api/conversations/c1", okJson({
      conversation: CONV,
      messages: [
        { id: "m1", role: "user", content: "Hello", status: "done", tools: [] },
        { id: "m2", role: "assistant", content: "Authoritative full reply after resync", status: "done", tools: [] },
      ],
      total_messages: 2, has_more: false, gen: 3, running: false, queue: [], artifacts: [], pending_approvals: [],
    }));

    ctx.setRoute("GET /api/conversations/c1/approvals", okJson({ pending: [], running: true }));
    Object.defineProperty(doc, "visibilityState", { value: "visible", configurable: true });
    doc.dispatchEvent(new ctx.window.Event("visibilitychange"));
    await ctx.flush(20);

    assert.ok(
      doc.getElementById("messages").textContent.includes("Authoritative full reply after resync"),
      "resync must re-fetch authoritative messages instead of keeping the partial local render",
    );
    assert.equal(
      doc.getElementById("btn-stop").classList.contains("hidden"), true,
      "streaming UI reset after resync re-sync",
    );
  } finally {
    ctx.cleanup();
  }
});
