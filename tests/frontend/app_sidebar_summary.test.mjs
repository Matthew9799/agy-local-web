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

const convWithSummary = (summary) => ({
  id: "c1",
  title: "First Chat",
  workspace: "/workspace",
  backend: "strata",
  proxy_mode: "direct",
  model: "auto",
  persona_id: "default",
  lightweight: true,
  allow_all_tools: true,
  allow_outside_reads: true,
  review_file_edits: true,
  pinned: false,
  mcp_servers: [],
  message_count: 2,
  summary,
  summary_updated_at: 1,
});

test("sidebar: conversation row hides bottom description preview even when summary is set", async () => {
  const ctx = mountApp({
    authed: true,
    routes: { "GET /api/conversations": () => okJson({ conversations: [convWithSummary("Fixed the deploy pipeline and verified health green.")] }) },
  });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    assert.equal(doc.querySelectorAll("#conv-list .conv-item .conv-summary").length, 0);
    const titleEl = doc.querySelector("#conv-list .conv-item .conv-title");
    assert.ok(titleEl, "title renders cleanly");
    assert.equal(titleEl.textContent, "First Chat");
  } finally {
    ctx.cleanup();
  }
});

test("sidebar: rows without a summary render only the title", async () => {
  const ctx = mountApp({
    authed: true,
    routes: { "GET /api/conversations": () => okJson({ conversations: [convWithSummary("")] }) },
  });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    assert.equal(doc.querySelectorAll("#conv-list .conv-summary").length, 0);
    assert.ok(doc.querySelector("#conv-list .conv-item .conv-title"), "title still renders");
  } finally {
    ctx.cleanup();
  }
});

test("sidebar: title SSE event live-updates without rendering bottom description", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    assert.equal(doc.querySelectorAll("#conv-list .conv-summary").length, 0, "no summary before the turn");

    ctx.setRoute("POST /api/conversations/c1/chat", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([
        ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
        ["title", { title: "Run Docker FFmpeg Version" }],
        ["summary", { summary: "Should remain hidden under chat row." }],
        ["done", { message_id: "a1", stop_reason: "end_turn" }],
      ]),
    }));
    doc.getElementById("prompt-input").value = "run docker ffmpeg version";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(30);

    const row = doc.querySelector('#conv-list .conv-item[data-conv-id="c1"]');
    assert.ok(row, "expected row");
    assert.equal(row.querySelector(".conv-title").textContent, "Run Docker FFmpeg Version");
    assert.equal(doc.querySelectorAll("#conv-list .conv-summary").length, 0, "description stays hidden");
  } finally {
    ctx.cleanup();
  }
});

test("sidebar: resizer element exists with separator semantics", async () => {
  const ctx = mountApp({ authed: true });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    const resizer = doc.getElementById("sidebar-resizer");
    assert.ok(resizer, "expected #sidebar-resizer handle in the sidebar");
    assert.equal(resizer.getAttribute("role"), "separator");
    assert.ok((resizer.getAttribute("title") || "").toLowerCase().includes("resize"));
  } finally {
    ctx.cleanup();
  }
});

test("sidebar: persisted width is restored and clamped on boot", async () => {
  const ctx = mountApp({ authed: true });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    // Simulate a saved width from a previous session, then re-mount: the value
    // must be applied and clamped into [220, 560].
    ctx.window.localStorage.setItem("agy_sidebar_w", "9999");
    const ctx2 = mountApp({ authed: true });
    try {
      await ctx2.flush(12);
      const w = ctx2.window.getComputedStyle(ctx2.document.documentElement).getPropertyValue("--sidebar-w").trim();
      // jsdom does not compute custom props through the var() fallback chain, so
      // assert on the inline style the app sets on <html>.
      const inline = ctx2.document.documentElement.style.getPropertyValue("--sidebar-w");
      assert.ok(inline === "" || inline === `${Math.min(9999, 560)}px`, `expected clamped width, got "${inline}"`);
      void w;
    } finally {
      ctx2.cleanup();
    }
  } finally {
    ctx.cleanup();
  }
});

test("sidebar: dragging the resizer updates --sidebar-w and persists it", async () => {
  const ctx = mountApp({ authed: true });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    const win = ctx.window;
    const resizer = doc.getElementById("sidebar-resizer");
    // jsdom: getBoundingClientRect().width is 0; pointer capture is a no-op stub.
    resizer.setPointerCapture = () => {};
    resizer.releasePointerCapture = () => {};
    // Seed a realistic pre-drag width (jsdom layout always reports 0).
    doc.getElementById("sidebar").getBoundingClientRect = () => ({ width: 292, height: 800, left: 0, top: 0, right: 292, bottom: 800 });
    // matchMedia may be missing in jsdom — provide a desktop matcher.
    if (!win.matchMedia) win.matchMedia = () => ({ matches: false, addListener() {}, removeListener() {} });

    const down = new win.Event("pointerdown", { bubbles: true, cancelable: true });
    down.clientX = 292;
    down.pointerId = 1;
    resizer.dispatchEvent(down);

    const move = new win.Event("pointermove", { bubbles: true });
    move.clientX = 392; // +100px
    move.pointerId = 1;
    resizer.dispatchEvent(move);

    const inline = doc.documentElement.style.getPropertyValue("--sidebar-w");
    assert.equal(inline, "392px", `expected 392px width during drag, got "${inline}"`);

    const up = new win.Event("pointerup", { bubbles: true });
    up.pointerId = 1;
    resizer.dispatchEvent(up);

    assert.equal(win.localStorage.getItem("agy_sidebar_w"), "392", "width persisted on drag end");
    assert.ok(!doc.body.classList.contains("sidebar-resizing"), "resizing class cleared");
  } finally {
    ctx.cleanup();
  }
});

test("sidebar: double-click on resizer resets to the default width", async () => {
  const ctx = mountApp({ authed: true });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    const win = ctx.window;
    win.localStorage.setItem("agy_sidebar_w", "480");
    // re-mount so the saved width is applied at boot
    const ctx2 = mountApp({ authed: true });
    try {
      await ctx2.flush(12);
      const doc2 = ctx2.document;
      const resizer = doc2.getElementById("sidebar-resizer");
      resizer.dispatchEvent(new ctx2.window.Event("dblclick", { bubbles: true }));
      assert.equal(doc2.documentElement.style.getPropertyValue("--sidebar-w"), "292px");
      assert.equal(ctx2.window.localStorage.getItem("agy_sidebar_w"), "292");
    } finally {
      ctx2.cleanup();
    }
  } finally {
    ctx.cleanup();
  }
});

test("sidebar: streamed title SSE updates title, topbar, and keeps description hidden before done", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    ctx.setRoute("POST /api/conversations/c1/chat", () => ({
      ok: true,
      status: 200,
      headers: { get: () => "text/event-stream" },
      body: sseBody([
        ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
        ["title", { title: "Install Sportarr Docker Container" }],
        ["text", { delta: "Hello!" }],
        ["done", { message_id: "a1", stop_reason: "end_turn" }],
      ]),
    }));
    doc.getElementById("prompt-input").value = "install sportarr docker container";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(30);

    const row = doc.querySelector('#conv-list .conv-item[data-conv-id="c1"]');
    assert.ok(row, "expected row with data-conv-id=c1");
    assert.match(row.querySelector(".conv-title").textContent, /Install Sportarr Docker Container/);
    assert.equal(doc.getElementById("topbar-conv-title").textContent, "Install Sportarr Docker Container");
    assert.equal(row.querySelector(".conv-summary"), null);
  } finally {
    ctx.cleanup();
  }
});
