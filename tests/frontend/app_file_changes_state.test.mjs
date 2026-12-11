/**
 * v5.3.2: the file-changes card must remember the expand/collapse state the
 * user last left it in — per conversation, per assistant message. The old bug:
 * every `file_changes` SSE event replaced the live card with a fresh
 * (expanded) one, so a card the user had closed re-opened itself on the next
 * edit; a reload/re-render likewise reset every card to expanded.
 */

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

const CONV = { id: "c1", title: "First Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] };

const FC_FILES = [
  { name: "main.rs", dir: "/workspace/src", ext: "rs", path: "/workspace/src/main.rs", added: 3, removed: 1, status: "modified", hunks: [] },
];

const fcEvent = (files = FC_FILES) => ["file_changes", {
  files,
  total_added: 3,
  total_removed: 1,
  prompt: "edit files",
}];

test("collapsed file-changes card stays collapsed across edits and re-renders (persisted per chat)", async () => {
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/conversations": okJson({ conversations: [CONV] }),
      // Reload serves the persisted message with a file_changes segment.
      "GET /api/conversations/c1": okJson({
        conversation: CONV,
        messages: [
          {
            id: "a1", role: "assistant", content: "done", thoughts: "", tools: [],
            segments: [{ type: "file_changes", files: FC_FILES, total_added: 3, total_removed: 1, prompt: "edit files" }],
            usage: {}, status: "done",
          },
        ],
        total_messages: 1, has_more: false, running: false, queue: [], artifacts: [], pending_approvals: [],
      }),
      "POST /api/conversations/c1/chat": () => ({
        ok: true,
        status: 200,
        headers: { get: () => "text/event-stream" },
        body: sseBody([
          ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
          fcEvent(),
          ["text", { delta: "edited the file" }],
          ["done", { message_id: "a1" }],
        ]),
      }),
    },
  });
  try {
    await ctx.flush(20);
    const doc = ctx.document;

    // 1. Live turn renders the file-changes card.
    doc.getElementById("prompt-input").value = "edit something";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(30);

    let card = doc.querySelector(".msg-assistant > .fc-card");
    assert.ok(card, "expected the live .fc-card");
    assert.ok(!card.classList.contains("is-collapsed"), "card starts expanded");

    // 2. The user collapses it.
    card.querySelector(".fc-toggle").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    assert.ok(card.classList.contains("is-collapsed"), "toggle collapses the card");

    // 3. Another edit in the same turn must NOT re-open it (the live handler
    //    replaces the card element on every file_changes event).
    const wrap = card.closest(".msg-assistant");
    ctx.pushSse?.();
    // Simulate the next file_changes frame through the same live path by
    // re-running a turn whose stream emits the event again.
    doc.getElementById("prompt-input").value = "edit again";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(30);

    const cards = doc.querySelectorAll(".msg-assistant > .fc-card");
    assert.ok(cards.length >= 1, "file-changes card(s) still rendered");
    const live = cards[cards.length - 1];
    assert.ok(
      live.classList.contains("is-collapsed"),
      "a card the user collapsed must stay collapsed when the card is replaced by a later edit",
    );

    // 4. The choice is persisted in localStorage, scoped per conversation.
    const stored = ctx.window.localStorage.getItem("agy_fc_c1_a1");
    assert.equal(stored, "1", "collapsed state persisted under the per-chat key");
  } finally {
    ctx.cleanup();
  }
});

test("re-rendered (reloaded) file-changes card restores the persisted collapsed state", async () => {
  // Pre-seed localStorage as if the user had collapsed the card in an
  // earlier visit, then boot the app: the re-render must honour it.
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/conversations": okJson({ conversations: [CONV] }),
      "GET /api/conversations/c1": okJson({
        conversation: CONV,
        messages: [
          {
            id: "a1", role: "assistant", content: "done", thoughts: "", tools: [],
            segments: [{ type: "file_changes", files: FC_FILES, total_added: 3, total_removed: 1, prompt: "edit files" }],
            usage: {}, status: "done",
          },
        ],
        total_messages: 1, has_more: false, running: false, queue: [], artifacts: [], pending_approvals: [],
      }),
    },
  });
  try {
    ctx.window.localStorage.setItem("agy_fc_c1_a1", "1");
    await ctx.flush(20);
    const doc = ctx.document;

    const card = doc.querySelector(".msg-assistant > .fc-card");
    assert.ok(card, "expected the persisted .fc-card on reload");
    assert.ok(
      card.classList.contains("is-collapsed"),
      "a card collapsed in an earlier visit must re-render collapsed",
    );

    // Expanding it again persists the new choice.
    card.querySelector(".fc-toggle").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    assert.ok(!card.classList.contains("is-collapsed"), "toggle re-expands");
    assert.equal(ctx.window.localStorage.getItem("agy_fc_c1_a1"), "0", "expanded state persisted");
  } finally {
    ctx.cleanup();
  }
});

test("collapse state is scoped per conversation (another chat keeps its own state)", async () => {
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/conversations": okJson({ conversations: [CONV, { ...CONV, id: "c2", title: "Second Chat" }] }),
      "GET /api/conversations/c1": okJson({
        conversation: CONV,
        messages: [],
        total_messages: 0, has_more: false, running: false, queue: [], artifacts: [], pending_approvals: [],
      }),
      "GET /api/conversations/c2": okJson({
        conversation: { ...CONV, id: "c2" },
        messages: [
          {
            id: "a9", role: "assistant", content: "done", thoughts: "", tools: [],
            segments: [{ type: "file_changes", files: FC_FILES, total_added: 3, removed: 1, total_removed: 1, prompt: "edit files" }],
            usage: {}, status: "done",
          },
        ],
        total_messages: 1, has_more: false, running: false, queue: [], artifacts: [], pending_approvals: [],
      }),
    },
  });
  try {
    // c1's card was collapsed; c2 has never been touched.
    ctx.window.localStorage.setItem("agy_fc_c1_a1", "1");
    await ctx.flush(20);
    const doc = ctx.document;

    // Switch to c2 — its card must render expanded despite c1's stored state.
    const row = [...doc.querySelectorAll(".conv-item, [data-cid]")].find((el) => el.dataset.cid === "c2" || el.textContent.includes("Second Chat"));
    if (row) {
      row.dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
      await ctx.flush(30);
    }
    const cards = doc.querySelectorAll(".msg-assistant > .fc-card");
    for (const c of cards) {
      assert.ok(
        !c.classList.contains("is-collapsed"),
        "a different conversation must not inherit another chat's collapsed state",
      );
    }
  } finally {
    ctx.cleanup();
  }
});