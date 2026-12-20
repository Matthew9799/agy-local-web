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

// REPRO: a completed assistant turn whose persisted `segments` are non-empty
// (tool / steps / file_changes) but contain NO text segment — exactly what
// `LiveTurn::build_live_segments()` emits now (it deliberately omits the text
// segment; `content` is top-level). `renderMessageNode` must still render the
// top-level `content`, or the response body disappears from the UI.
test("repro: assistant content renders when segments are non-empty but have no text segment", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    ctx.setRoute("GET /api/conversations/c1", okJson({
      conversation: { id: "c1", title: "Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] },
      messages: [
        { id: "m1", role: "user", content: "Fix the thing", status: "done", tools: [] },
        {
          id: "m2",
          role: "assistant",
          content: "All four wording edits landed. **Done** and verified.",
          thoughts: "",
          tools: [{ id: "t1", name: "run_command", args: { command_line: "ls" }, status: "done", result: "ok", truncated: false }],
          // Non-empty, but NO { type: "text" } segment (build_live_segments shape).
          segments: [
            { type: "tool", tool_id: "t1" },
            { type: "steps", steps: [{ title: "Inspect repo", status: "done" }] },
          ],
          usage: {},
          status: "done",
        },
      ],
      total_messages: 2, has_more: false, gen: 1, running: false, queue: [], artifacts: [], pending_approvals: [],
    }));
    await ctx.flush(15);
    const box = ctx.document.getElementById("messages");
    assert.ok(box, "messages container exists");
    assert.ok(
      box.textContent.includes("All four wording edits landed."),
      "top-level content must render even when segments are non-empty without a text segment",
    );
    assert.ok(box.querySelector(".md-body"), "a markdown body element must be rendered");
  } finally {
    ctx.cleanup();
  }
});

// Also: a stored message with segments that DO contain a text segment must not
// double-render the top-level content.
test("repro: text segment present renders exactly once (no duplication)", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    ctx.setRoute("GET /api/conversations/c1", okJson({
      conversation: { id: "c1", title: "Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] },
      messages: [
        { id: "m1", role: "user", content: "Hi", status: "done", tools: [] },
        {
          id: "m2",
          role: "assistant",
          content: "Unique reply body.",
          thoughts: "",
          tools: [],
          segments: [{ type: "text", text: "Unique reply body." }],
          usage: {},
          status: "done",
        },
      ],
      total_messages: 2, has_more: false, gen: 1, running: false, queue: [], artifacts: [], pending_approvals: [],
    }));
    await ctx.flush(15);
    const box = ctx.document.getElementById("messages");
    const count = box.textContent.split("Unique reply body.").length - 1;
    assert.equal(count, 1, `content must appear exactly once, got ${count}`);
  } finally {
    ctx.cleanup();
  }
});
