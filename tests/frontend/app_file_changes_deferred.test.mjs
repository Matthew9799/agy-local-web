/**
 * Verify that the code-change edits card (.fc-card) stays hidden during
 * streaming and mid-turn reloads, appearing only once the final turn completes.
 */

import test from "node:test";
import assert from "node:assert/strict";
import { mountApp } from "./helpers.mjs";

const okJson = (obj) => () => ({
  ok: true,
  status: 200,
  headers: { get: () => "application/json" },
  json: async () => obj,
  text: async () => JSON.stringify(obj),
});

const CONV = {
  id: "c1",
  title: "Deferred FC",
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
};

const FC_FILES = [
  { name: "main.rs", dir: "/workspace/src", ext: "rs", path: "/workspace/src/main.rs", added: 3, removed: 1, status: "modified", hunks: [] },
];

test("file-changes card stays hidden while turn is streaming and appears only after done", async () => {
  let releaseDone;
  const doneGate = new Promise((res) => { releaseDone = res; });

  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/conversations": okJson({ conversations: [CONV] }),
      "GET /api/conversations/c1": okJson({
        conversation: CONV,
        messages: [
          {
            id: "a-live-reload",
            role: "assistant",
            content: "working...",
            thoughts: "",
            tools: [],
            segments: [{ type: "file_changes", files: FC_FILES, total_added: 3, total_removed: 1, prompt: "mid-turn" }],
            usage: {},
            status: "streaming",
          },
        ],
        total_messages: 1,
        has_more: false,
        running: false,
        queue: [],
        artifacts: [],
        pending_approvals: [],
      }),
      "POST /api/conversations/c1/chat": () => {
        const enc = new TextEncoder();
        const stream = new ReadableStream({
          async start(controller) {
            const push = (ev, data) => controller.enqueue(enc.encode(`event: ${ev}\ndata: ${JSON.stringify(data)}\n\n`));
            push("start", { user_message_id: "u2", assistant_message_id: "a2" });
            push("file_changes", { files: FC_FILES, total_added: 3, total_removed: 1, prompt: "edit files" });
            push("text", { delta: "Still working on final response..." });
            await doneGate;
            push("done", { message_id: "a2" });
            controller.close();
          },
        });
        return {
          ok: true,
          status: 200,
          headers: { get: () => "text/event-stream" },
          body: stream,
        };
      },
    },
  });
  try {
    await ctx.flush(20);
    const doc = ctx.document;

    // Mid-turn reload message (status === "streaming") must NOT render .fc-card yet.
    assert.equal(
      doc.querySelectorAll(".msg-assistant > .fc-card").length,
      0,
      "streaming message on reload must hide .fc-card until turn finishes",
    );

    // Start live turn that emits file_changes + text before done.
    doc.getElementById("prompt-input").value = "edit code";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(30);

    // Before `done`, .fc-card must still NOT be visible in the DOM.
    assert.equal(
      doc.querySelectorAll(".msg-assistant > .fc-card").length,
      0,
      "live turn must NOT show .fc-card before final turn completes",
    );

    // Finish the turn (`done` event).
    releaseDone();
    await ctx.flush(30);

    const cards = doc.querySelectorAll(".msg-assistant > .fc-card");
    assert.equal(cards.length, 1, ".fc-card must render once after final turn completes");
    assert.ok(cards[0].textContent.includes("main.rs"));
  } finally {
    ctx.cleanup();
  }
});
