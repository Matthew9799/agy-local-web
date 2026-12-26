import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { fileURLToPath } from "node:url";
import { mountApp } from "./helpers.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, "..", "..");

const okJson = (obj, status = 200) => ({
  ok: status >= 200 && status < 300,
  status,
  headers: { get: () => "application/json" },
  json: async () => obj,
  text: async () => JSON.stringify(obj),
});

function makeSseResponse(frames) {
  const raw = frames.map(([ev, data]) => `event: ${ev}\ndata: ${JSON.stringify(data)}\n\n`).join("");
  const bytes = new TextEncoder().encode(raw);
  let sent = false;
  return {
    ok: true,
    status: 200,
    headers: { get: () => "text/event-stream" },
    body: {
      getReader: () => ({
        read: async () => {
          if (sent) return { done: true, value: undefined };
          sent = true;
          return { done: false, value: bytes };
        },
      }),
    },
  };
}

test("sw.js vendor revalidation bypasses HTTP immutable cache", async () => {
  const swCode = fs.readFileSync(path.join(ROOT, "app/static/sw.js"), "utf8");
  const handlers = {};
  const fetchCalls = [];
  const cachedRes = {
    ok: true,
    status: 200,
    clone() {
      return { ...this };
    },
  };
  const cacheObj = {
    addAll: async () => {},
    match: async () => cachedRes,
    put: async () => {},
  };
  const sandbox = {
    self: {
      location: { origin: "https://agy.test" },
      skipWaiting: () => {},
      clients: { claim: async () => {} },
      addEventListener: (ev, fn) => {
        handlers[ev] = fn;
      },
    },
    caches: {
      open: async () => cacheObj,
      keys: async () => [],
      delete: async () => true,
      match: async () => cachedRes,
    },
    fetch: async (req, init) => {
      fetchCalls.push({ req, init });
      return { ok: true, status: 200, clone: () => ({ ok: true, status: 200 }) };
    },
    URL,
  };
  vm.runInNewContext(swCode, sandbox);

  let waitPromise = null;
  let responded = null;
  handlers.fetch({
    request: { method: "GET", url: "https://agy.test/static/vendor/purify.min.js", mode: "cors" },
    respondWith: (p) => {
      responded = p;
    },
    waitUntil: (p) => {
      waitPromise = p;
    },
  });
  await responded;
  if (waitPromise) await waitPromise;
  await new Promise((r) => setTimeout(r, 10));

  assert.equal(fetchCalls.length, 1, "vendor SWR should trigger a background revalidation fetch");
  const cacheMode = fetchCalls[0].init?.cache;
  assert.ok(
    cacheMode === "no-cache" || cacheMode === "reload",
    `vendor SWR fetch must bypass HTTP immutable cache (got cache=${String(cacheMode)})`
  );
});

test("SSE error event preserves previously streamed partial text in DOM", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const { Agy } = ctx.window;
    const asstMsg = { id: "a1", role: "assistant", content: "", segments: [], status: "streaming" };
    Agy.state.messages = [{ id: "u1", role: "user", content: "hi" }, asstMsg];
    Agy.renderMessages(true);
    const rows = ctx.document.querySelectorAll(".msg-row.assistant");
    const rowEl = rows[rows.length - 1];
    const sse = makeSseResponse([
      ["text", { delta: "Partial answer kept." }],
      ["error", { message: "upstream boom" }],
    ]);
    await Agy.consumeSseResponse(sse, "c1", asstMsg, rowEl, new ctx.window.AbortController(), 1);
    const text = rowEl.textContent || "";
    assert.ok(text.includes("Partial answer kept."), `partial text vanished from DOM: ${text}`);
    assert.ok(text.includes("upstream boom"), `error text missing from DOM: ${text}`);
  } finally {
    ctx.cleanup();
  }
});

test("sendPrompt restores draft and attachments when /chat fails after creating a new conv", async () => {
  const ctx = mountApp({ authed: true });
  try {
    await ctx.flush(10);
    const { Agy } = ctx.window;
    Agy.state.activeConvId = null;
    Agy.state.attachments = [{ name: "notes.txt", stored_name: "abc_notes.txt", size: 10, is_image: false }];
    const input = ctx.document.getElementById("prompt-input");
    input.value = "Do not lose my draft";

    ctx.setRoute("POST /api/conversations", () =>
      okJson({ conversation: { id: "new-c1", title: "New chat", workspace: "/workspace" } })
    );
    ctx.setRoute("POST /api/conversations/new-c1/chat", () =>
      okJson({ detail: "boom" }, 500)
    );

    await Agy.sendPrompt("Do not lose my draft");
    assert.equal(input.value, "Do not lose my draft", "prompt draft was silently dropped on /chat failure");
    assert.equal(Agy.state.attachments.length, 1, "attachments were silently dropped on /chat failure");
  } finally {
    ctx.cleanup();
  }
});

test("slash popover mousedown + click only runs /help once", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const input = ctx.document.getElementById("prompt-input");
    input.value = "/hel";
    input.dispatchEvent(new ctx.window.Event("input", { bubbles: true }));
    await ctx.flush(4);
    const item = ctx.document.querySelector(".slash-item");
    assert.ok(item, "slash item should render");
    item.dispatchEvent(new ctx.window.MouseEvent("mousedown", { bubbles: true, cancelable: true }));
    await ctx.flush(6);
    item.dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true, cancelable: true }));
    await ctx.flush(6);
    const cards = ctx.document.querySelectorAll(".slash-output-card");
    assert.equal(cards.length, 1, `expected 1 slash output card, got ${cards.length}`);
  } finally {
    ctx.cleanup();
  }
});

test("syncPendingApprovals does not fail silently when global CSS is missing", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  const prevCss = ctx.window.CSS;
  try {
    await ctx.flush(8);
    delete ctx.window.CSS;
    ctx.setRoute("GET /api/conversations/c1/approvals", () =>
      okJson({
        pending: [{ approval_id: "ap-1", name: "run_command", arguments: { CommandLine: "ls" } }],
        questions: [],
      })
    );
    const { Agy } = ctx.window;
    await Agy.syncPendingApprovals("c1");
    assert.ok(
      ctx.document.querySelector('[data-approval-id="ap-1"]'),
      "syncPendingApprovals threw ReferenceError: CSS is not defined and swallowed it"
    );
  } finally {
    if (prevCss !== undefined) ctx.window.CSS = prevCss;
    ctx.cleanup();
  }
});

test("refreshStatus ignores stale rejected request after newer success", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const { Agy } = ctx.window;
    let rejectFirst;
    let call = 0;
    ctx.setRoute("GET /api/status", () => {
      call++;
      if (call === 1) {
        return new Promise((_res, rej) => {
          rejectFirst = rej;
        });
      }
      return okJson({ desktop_reachable: true, loaded: true, active_provider: "openai", active_model: "m1" });
    });
    const p1 = Agy.refreshStatus();
    const p2 = Agy.refreshStatus();
    await p2;
    const dot = ctx.document.getElementById("status-dot");
    assert.ok(dot.classList.contains("online"), "newer status should mark dot online");
    rejectFirst(new Error("stale timeout"));
    await p1;
    assert.ok(dot.classList.contains("online"), "stale failure must not overwrite online status");
  } finally {
    ctx.cleanup();
  }
});

test("cancelActiveTurn when not streaming does not corrupt completed assistant message", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const { Agy } = ctx.window;
    Agy.state.streaming = false;
    Agy.state.messages = [
      { id: "u1", role: "user", content: "hi" },
      { id: "a1", role: "assistant", content: "All done.", status: "done", segments: [{ type: "text", text: "All done." }] },
    ];
    Agy.renderMessages(true);
    ctx.setRoute("POST /api/conversations/c1/cancel", () => okJson({ ok: true }));
    await Agy.cancelActiveTurn();
    assert.equal(Agy.state.messages[1].status, "done", "completed assistant message must not become cancelled");
  } finally {
    ctx.cleanup();
  }
});

test("Escape in promptPassword closes only password dialog, not underlying modal", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const { Agy } = ctx.window;
    const secModal = ctx.document.getElementById("security-modal");
    secModal.classList.remove("hidden");
    const pwPromise = Agy.promptPassword("Confirm password");
    ctx.document.dispatchEvent(new ctx.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    const val = await pwPromise;
    assert.equal(val, null);
    assert.ok(!secModal.classList.contains("hidden"), "Escape in promptPassword must not close #security-modal");
  } finally {
    ctx.cleanup();
  }
});

test("messages scrollHeight growth without scrolling up preserves state.autoScroll", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const { Agy } = ctx.window;
    const el = ctx.document.getElementById("messages");
    Agy.state.autoScroll = true;
    Object.defineProperty(el, "clientHeight", { value: 400, configurable: true });
    Object.defineProperty(el, "scrollHeight", { value: 1000, configurable: true });
    el.scrollTop = 600;
    el.dispatchEvent(new ctx.window.Event("scroll"));
    // Streaming appends 50px of content before rAF scrolls.
    Object.defineProperty(el, "scrollHeight", { value: 1050, configurable: true });
    el.dispatchEvent(new ctx.window.Event("scroll"));
    assert.equal(Agy.state.autoScroll, true, "content growth alone must not disable autoScroll");
  } finally {
    ctx.cleanup();
  }
});

test("compaction complete preserves non-prompt usage fields and content_sync trims whitespace", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const { Agy } = ctx.window;
    const asstMsg = {
      id: "a1",
      role: "assistant",
      content: "hi",
      segments: [{ type: "text", text: "hi" }],
      usage: { prompt_tokens: 5000, cache_n: 4000, completion_tokens: 120, secs: 2.5 },
      status: "streaming",
    };
    Agy.state.messages = [{ id: "u1", role: "user", content: "q" }, asstMsg];
    Agy.renderMessages(true);
    const rows = ctx.document.querySelectorAll(".msg-row.assistant");
    const rowEl = rows[rows.length - 1];
    const sse = makeSseResponse([
      ["compaction", { status: "done", summary: "ok" }],
      ["content_sync", { content: "   \n  " }],
    ]);
    await Agy.consumeSseResponse(sse, "c1", asstMsg, rowEl, new ctx.window.AbortController(), 1);
    assert.equal(asstMsg.usage.completion_tokens, 120, "compaction must not wipe completion_tokens");
    assert.equal(asstMsg.usage.secs, 2.5, "compaction must not wipe secs");
    assert.equal(asstMsg.content, "", "whitespace-only content_sync must normalize content to empty string");
  } finally {
    ctx.cleanup();
  }
});

test("/context slash command does not throw on negative used tokens", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const { Agy } = ctx.window;
    Agy.renderContextPill({ used: -10, max: 1000, source: "engine" }, true);
    ctx.setRoute("GET /api/conversations/c1/context", () => okJson({ used: -10, max: 1000, source: "engine" }));
    await assert.doesNotReject(() => Agy.handleSlashCommand("/context"));
  } finally {
    ctx.cleanup();
  }
});

test("finalizeAssistantRow keeps Thought label instead of reverting to Thinking", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const { Agy } = ctx.window;
    const msg = {
      id: "a1",
      role: "assistant",
      content: "answer",
      reasoning: "some reasoning",
      status: "done",
      segments: [{ type: "thought", text: "some reasoning" }, { type: "text", text: "answer" }],
    };
    Agy.state.messages = [{ id: "u1", role: "user", content: "q" }, msg];
    Agy.renderMessages(true);
    const rows = ctx.document.querySelectorAll(".msg-row.assistant");
    const rowEl = rows[rows.length - 1];
    Agy.finalizeAssistantRow(rowEl, msg);
    const label = rowEl.querySelector(".thought-card > summary span:first-child")?.textContent;
    assert.notEqual(label, "Thinking", "finished thought card must not revert to 'Thinking'");
  } finally {
    ctx.cleanup();
  }
});

test("settings.js does not use undefined .badge-danger class", () => {
  const settingsJs = fs.readFileSync(path.join(ROOT, "app/static/js/settings.js"), "utf8");
  const cssAll = fs
    .readdirSync(path.join(ROOT, "app/static/css"))
    .filter((f) => f.endsWith(".css"))
    .map((f) => fs.readFileSync(path.join(ROOT, "app/static/css", f), "utf8"))
    .join("\n");
  if (settingsJs.includes("badge-danger")) {
    assert.ok(cssAll.includes(".badge-danger"), ".badge-danger is used in settings.js but undefined in CSS");
  }
});
