/**
 * v5.3.1 duplicate-notification regression.
 *
 * Bug: on an iOS home-screen PWA a completed turn could surface TWO system
 * notifications — the server Web Push carrying the LLM summary (title
 * "<conversation> — done", rendered by sw.js with tag "turn-<cid>") AND a
 * page-level `new Notification("Antigravity Local", {body: <raw reply
 * snippet>})` from notifyTurnDone. The LLM-summary push takes a few seconds
 * (in-context bookkeeping request), so while the PWA sat in the background
 * (document.hidden) the constructor notification fired first and the push
 * landed moments later — two banners for one turn, with different tags so
 * neither replaced the other.
 *
 * Fix under test: while a Web Push subscription exists (state.pushSubscribed),
 * notifyTurnDone must NOT create any constructor Notification — the server
 * push is the single source of truth for the turn-done alert. The constructor
 * notification survives ONLY as the local-only fallback (no subscription) and
 * now carries the server's "turn-" tag so a late push replaces it instead of
 * stacking.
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

function installNotifySpy() {
  const created = [];
  function SpyNotification(title, opts) {
    created.push({ title, opts });
  }
  Object.defineProperty(SpyNotification, "permission", { value: "granted", configurable: true });
  SpyNotification.requestPermission = async () => "granted";
  Object.defineProperty(globalThis, "Notification", { value: SpyNotification, configurable: true, writable: true });
  return created;
}

async function driveCompletedTurn(ctx) {
  const doc = ctx.document;
  doc.getElementById("prompt-input").value = "run the task";
  doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
  await ctx.flush(30);
}

const TURN_SSE = () => ({
  ok: true,
  status: 200,
  headers: { get: () => "text/event-stream" },
  body: sseBody([
    ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
    ["text", { delta: "Package lists refreshed and everything is current." }],
    ["done", { message_id: "a1" }],
  ]),
});

test("push subscribed: completed turn produces NO constructor notification (no duplicate)", async () => {
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    pushSubscribed: true,
    routes: {
      "GET /api/conversations": jsonRoute({ conversations: [CONV.conversation] }),
      "GET /api/conversations/c1": jsonRoute(CONV),
      "POST /api/conversations/c1/chat": TURN_SSE,
    },
  });
  try {
    await ctx.flush(20);
    const created = installNotifySpy();
    const doc = ctx.document;
    // Backgrounded PWA: the exact condition under which the duplicate fired.
    Object.defineProperty(doc, "hidden", { value: true, configurable: true });

    // Enable notifications through the real toggle: with a subscription
    // present this turns on notifyEnabled AND records pushSubscribed=true.
    doc.getElementById("btn-notify").click();
    await ctx.flush(12);

    await driveCompletedTurn(ctx);

    assert.equal(created.length, 0, "no constructor Notification while Web Push is subscribed");
    assert.equal(doc.getElementById("btn-notify").dataset.notifyState, "on", "notifications remain enabled");
  } finally {
    ctx.cleanup();
  }
});

test("local-only fallback: constructor notification fires once with the server turn tag", async () => {
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/conversations": jsonRoute({ conversations: [CONV.conversation] }),
      "GET /api/conversations/c1": jsonRoute(CONV),
      "POST /api/conversations/c1/chat": TURN_SSE,
    },
  });
  try {
    await ctx.flush(20);
    const created = installNotifySpy();
    const doc = ctx.document;
    Object.defineProperty(doc, "hidden", { value: true, configurable: true });

    // Enable notifications (no subscription registered -> local-only mode).
    doc.getElementById("btn-notify").click();
    await ctx.flush(12);

    await driveCompletedTurn(ctx);

    assert.equal(created.length, 1, "exactly one constructor notification in local-only mode");
    assert.equal(created[0].title, "Antigravity Local");
    assert.match(String(created[0].opts.tag || ""), /^turn-/, "fallback notification shares the server turn tag");
    assert.ok(String(created[0].opts.body || "").length > 0, "fallback keeps a body snippet");
  } finally {
    ctx.cleanup();
  }
});