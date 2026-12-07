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

const label = (doc) => doc.getElementById("context-label").textContent;
const fillWidth = (doc) => doc.getElementById("context-bar-fill").style.width;

function ctxRoute(ctx, doc, usageObj) {
  ctx.setRoute("GET /api/conversations/c1/context", () => okJson(usageObj));
  Object.defineProperty(doc, "visibilityState", { value: "visible", configurable: true });
  doc.dispatchEvent(new ctx.window.Event("visibilitychange"));
}

test("context pill: engine (live) reading wins over stale message usage and does not hop back", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    // Boot message carries usage 1500/65536 -> pill shows ~2.3k
    assert.ok(label(doc).includes("1.5k"), `expected message usage initially, got: ${label(doc)}`);

    // Live engine reports the true occupancy (much higher); pill must adopt it.
    ctxRoute(ctx, doc, {
      prompt_tokens: 68000, completion_tokens: 0, cache_n: 67000,
      context_native: 262144, source: "engine", running: false,
    });
    await ctx.flush(10);
    assert.ok(label(doc).includes("68.0k"), `expected engine count in label, got: ${label(doc)}`);
    assert.ok(doc.getElementById("context-meter").title.includes("live: engine"));

    // A weaker source (message usage, 1500) must NOT drag the bar back down.
    // Simulate a re-render from messages (e.g. conversation resync) — the pill
    // keeps the engine reading because it is fresher and more trustworthy.
    doc.dispatchEvent(new ctx.window.Event("visibilitychange"));
    await ctx.flush(6);
    assert.ok(label(doc).includes("68.0k"), `engine reading must survive weaker-source renders, got: ${label(doc)}`);
  } finally {
    ctx.cleanup();
  }
});

test("context pill: mid-turn estimates fill forward but never override or reverse real readings", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    // Real engine reading: 50k
    ctxRoute(ctx, doc, {
      prompt_tokens: 50000, cache_n: 40000, context_native: 262144, source: "engine", running: true,
    });
    await ctx.flush(10);
    assert.ok(label(doc).includes("50.0k"), `expected 50.0k, got: ${label(doc)}`);
    const w50 = fillWidth(doc);

    // Optimistic estimate spikes way past reality (bad char-based guess).
    // It may only fill forward up to 2x the last real reading; 150k > 2*50k so it is capped.
    // Mid-turn estimates reach the UI as SSE `usage` events with the estimated flag.
    // The stream is left open (no `done`) so the estimate remains the latest reading
    // while we assert — the real /context engine route is never hit mid-turn here.
    ctx.setRoute("POST /api/conversations/c1/chat", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([
        ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
        ["usage", { prompt_tokens: 150000, context_native: 262144, estimated: true }],
      ]),
    }));
    doc.getElementById("prompt-input").value = "big tool output";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(30);
    const capped = label(doc);
    assert.ok(!capped.includes("150.0k"), `estimate spike must be capped, got: ${capped}`);
    assert.ok(capped.startsWith("~"), `estimate must be prefixed with ~, got: ${capped}`);

    // The real engine reading (50k, lower than the capped estimate) must still win
    // once the turn ends and the live poll refreshes.
    ctx.setRoute("GET /api/conversations/c1/context", () =>
      okJson({ prompt_tokens: 50000, cache_n: 45000, context_native: 262144, source: "engine", running: true }));
    doc.dispatchEvent(new ctx.window.Event("visibilitychange"));
    await ctx.flush(10);
    assert.ok(label(doc).includes("50.0k"), `real reading must replace estimate, got: ${label(doc)}`);
  } finally {
    ctx.cleanup();
  }
});

test("context pill: sub-0.75pp jitter does not repaint, color band hysteresis holds", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    // 60% usage (yellow band)
    ctxRoute(ctx, doc, { prompt_tokens: 60000, context_native: 100000, source: "engine" });
    await ctx.flush(10);
    assert.ok(doc.getElementById("context-bar-fill").classList.contains("ctx-yellow"));
    const w60 = fillWidth(doc);

    // Tiny wobble 60.0% -> 60.4% (0.4pp < 0.75pp): width must NOT repaint and band stays yellow
    ctxRoute(ctx, doc, { prompt_tokens: 60400, context_native: 100000, source: "engine" });
    await ctx.flush(10);
    assert.equal(fillWidth(doc), w60, "sub-threshold jitter must not repaint the fill");
    assert.ok(doc.getElementById("context-bar-fill").classList.contains("ctx-yellow"), "band unchanged");

    // Meaningful move 60% -> 85% (crosses into red): band + width must update
    ctxRoute(ctx, doc, { prompt_tokens: 85000, context_native: 100000, source: "engine" });
    await ctx.flush(10);
    assert.ok(doc.getElementById("context-bar-fill").classList.contains("ctx-red"), "band changes on real move");
    assert.notEqual(fillWidth(doc), w60);
  } finally {
    ctx.cleanup();
  }
});

test("context pill: compaction completion resets the anchor so the bar can drop", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    ctxRoute(ctx, doc, { prompt_tokens: 90000, context_native: 100000, source: "engine", running: true });
    await ctx.flush(10);
    assert.ok(label(doc).includes("90.0k"));

    // Stream a turn that compacts: usage grows, then compaction completes, then the
    // engine reports the new small occupancy. The monotonic anchor must be released
    // by the compaction event so the bar drops to ~5k instead of sticking at 90k.
    ctx.setRoute("POST /api/conversations/c1/chat", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([
        ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
        ["compaction", { active: true, mode: "auto", detail: "Compacting…" }],
        ["compaction", { active: false, mode: "auto", old_tokens: 90000, new_tokens: 5000 }],
        ["usage", { prompt_tokens: 5000, completion_tokens: 10, context_native: 100000, source: "usage_log" }],
        ["done", {}],
      ]),
    }));
    // After compaction the engine reports the new (small) occupancy — exactly what
    // the real backend's /context route would return next.
    ctx.setRoute("GET /api/conversations/c1/context", () =>
      okJson({ prompt_tokens: 5000, context_native: 100000, source: "engine", running: false }));
    doc.getElementById("prompt-input").value = "compact now";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(40);

    assert.ok(label(doc).includes("5.0k"), `bar must drop after compaction, got: ${label(doc)}`);
  } finally {
    ctx.cleanup();
  }
});

test("context pill: switching conversations resets state (no cross-conversation bleed)", async () => {
  const ctx = mountApp({ authed: true });
  try {
    await ctx.flush(12);
    const doc = ctx.document;

    // Give c1 a big engine reading
    ctx.setRoute("GET /api/conversations/c1/context", () =>
      okJson({ prompt_tokens: 200000, context_native: 262144, source: "engine" }));
    doc.dispatchEvent(new ctx.window.Event("visibilitychange"));
    await ctx.flush(10);
    assert.ok(label(doc).includes("200.0k"));

    // Create a new conversation — its pill must start from its own (small) usage, not inherit 200k.
    ctx.setRoute("POST /api/conversations", () => okJson({ conversation: { id: "c-new", title: "New conversation", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] } }));
    ctx.setRoute("GET /api/conversations/c-new/context", () =>
      okJson({ prompt_tokens: 3000, context_native: 262144, source: "engine" }));
    const newBtn = doc.getElementById("btn-new-chat") || doc.querySelector(".btn-new-chat");
    if (newBtn) {
      newBtn.click();
      await ctx.flush(20);
      assert.ok(label(doc).includes("3.0k"), `new conversation must show its own usage, got: ${label(doc)}`);
    }
  } finally {
    ctx.cleanup();
  }
});
