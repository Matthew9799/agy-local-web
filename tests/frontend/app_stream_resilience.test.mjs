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

test("stale stream event triggers authoritative re-sync instead of freezing", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    // Server reports a NEW turn generation (queued follow-up took over) and the
    // /stream endpoint answers with a single `stale` frame.
    ctx.setRoute("GET /api/conversations/c1/stream", sse([["stale", { gen: 7, running: true }]]));
    ctx.setRoute("GET /api/conversations/c1", okJson({
      conversation: { id: "c1", title: "First Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] },
      messages: [{ id: "m9", role: "assistant", content: "Synced after stale", status: "done", tools: [] }],
      total_messages: 1, has_more: false, gen: 7, running: true, queue: [], artifacts: [], pending_approvals: [],
    }));

    // Trigger a live-turn reconnect via visibility change (simulates tab return);
    // the approvals endpoint reports a running turn so the app auto-attaches.
    ctx.setRoute("GET /api/conversations/c1/approvals", okJson({ pending: [], running: true }));
    Object.defineProperty(doc, "visibilityState", { value: "visible", configurable: true });
    doc.dispatchEvent(new ctx.window.Event("visibilitychange"));
    await ctx.flush(20);

    assert.ok(
      ctx.fetchCalls.some((c) => c.path === "/api/conversations/c1/stream" && c.search.includes("gen=")),
      "reconnect must pass the turn generation",
    );
    assert.ok(
      doc.getElementById("messages").textContent.includes("Synced after stale"),
      "stale event must re-sync messages from the server",
    );
    // Streaming UI must be torn down (the old bug left it stuck until refresh)
    assert.equal(doc.getElementById("btn-stop").classList.contains("hidden"), true, "streaming UI reset after stale re-sync");
  } finally {
    ctx.cleanup();
  }
});

test("context pill polls the live /context endpoint and renders engine counts", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    ctx.setRoute("GET /api/conversations/c1/context", okJson({
      prompt_tokens: 123456, completion_tokens: 0, cache_n: 0,
      context_native: 262144, source: "strata", running: false,
    }));

    // selectConversation already fired once at boot; force a fresh fetch via visibility
    Object.defineProperty(doc, "visibilityState", { value: "visible", configurable: true });
    doc.dispatchEvent(new ctx.window.Event("visibilitychange"));
    await ctx.flush(10);

    assert.ok(
      ctx.fetchCalls.some((c) => c.path === "/api/conversations/c1/context"),
      "context pill must poll the live context endpoint",
    );
    const label = doc.getElementById("context-label").textContent;
    assert.ok(label.includes("123.5k"), `expected live token count in pill label, got: ${label}`);
    assert.ok(doc.getElementById("context-meter").title.includes("live: strata"), "tooltip should note the live source");
  } finally {
    ctx.cleanup();
  }
});
