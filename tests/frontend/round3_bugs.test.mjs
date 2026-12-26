import test from "node:test";
import assert from "node:assert/strict";
import { mountApp } from "./helpers.mjs";

const okJson = (obj, status = 200) => ({
  ok: status >= 200 && status < 300,
  status,
  headers: { get: () => "application/json" },
  json: async () => obj,
  text: async () => JSON.stringify(obj),
});

test("subagents clearSubagentCache clears inspector DOM and safeStatusClass escapes status", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const { Agy } = ctx.window;
    const bodyEl = ctx.document.getElementById("sub-insp-body");
    const titleEl = ctx.document.getElementById("sub-insp-title");
    if (bodyEl) bodyEl.textContent = "secret-from-prev-user";
    if (titleEl) titleEl.textContent = "Prev Title";

    Agy.upsertOrchRun({ id: "r-evil", title: "Evil", status: 'done" onclick="x', role: "coder" });
    const bar = ctx.document.getElementById("sub-insp-runs-bar");
    if (bar) {
      const dot = bar.querySelector(".agent-state-dot");
      assert.ok(dot, "expected dot in runs bar");
      assert.ok(
        !dot.className.includes("onclick"),
        `status class must be sanitized via safeStatusClass, got: ${dot.className}`,
      );
    }

    Agy.clearSubagentCache();
    if (bodyEl) {
      assert.equal(bodyEl.textContent, "", "clearSubagentCache must clear #sub-insp-body DOM");
    }
    if (titleEl) {
      assert.equal(titleEl.textContent, "", "clearSubagentCache must clear #sub-insp-title DOM");
    }
  } finally {
    ctx.cleanup();
  }
});

test("messages load-earlier deduplicates overlapping page items and updates total_messages", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const { Agy } = ctx.window;
    Agy.state.activeConvId = "c1";
    Agy.state.messages = [
      { id: "m2", role: "user", content: "second" },
      { id: "m3", role: "assistant", content: "third", status: "done" },
    ];
    Agy.state.hasMoreMessages = true;
    Agy.state.totalMessages = 4;
    Agy.state.oldestMsgId = "m2";
    Agy.renderMessages();

    ctx.setRoute("GET /api/conversations/c1?limit=25&before=m2", () =>
      okJson({
        messages: [
          { id: "m1", role: "user", content: "first" },
          // Overlapping message already present in state.messages:
          { id: "m2", role: "user", content: "second" },
        ],
        has_more: false,
        total_messages: 3,
        oldest_id: "m1",
      }),
    );

    const btn = ctx.document.querySelector(".load-earlier-btn");
    assert.ok(btn, "load-earlier button should render");
    btn.click();
    await ctx.flush(8);

    const ids = Agy.state.messages.map((m) => m.id);
    assert.deepEqual(ids, ["m1", "m2", "m3"], `expected deduplicated messages, got: ${ids}`);
    assert.equal(Agy.state.totalMessages, 3, "totalMessages should sync from page.total_messages");
  } finally {
    ctx.cleanup();
  }
});

test("messages act-fork ignores stale response after logout/conversation switch", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const { Agy } = ctx.window;
    Agy.state.activeConvId = "c1";
    Agy.state.messages = [{ id: "m1", role: "user", content: "hello" }];
    Agy.renderMessages();

    let resolveFork;
    ctx.setRoute("POST /api/conversations/c1/fork", () => new Promise((r) => { resolveFork = r; }));

    const forkBtn = ctx.document.querySelector(".act-fork");
    assert.ok(forkBtn, "fork button should exist");
    forkBtn.click();
    await ctx.flush(2);

    // User switches conversation before fork returns.
    Agy.state.activeConvId = "c2";
    Agy.state.conversations = [{ id: "c2", title: "Other" }];
    const inp = ctx.document.getElementById("prompt-input");
    inp.value = "typed-in-c2";

    let selectCalled = false;
    const origSelect = Agy.selectConversation;
    Agy.selectConversation = async (...args) => { selectCalled = true; return origSelect(...args); };

    resolveFork(okJson({ conversation: { id: "c-forked", title: "Fork" } }));
    await ctx.flush(6);

    assert.equal(selectCalled, false, "stale fork response must not call selectConversation");
    assert.equal(Agy.state.activeConvId, "c2", "stale fork response must not hijack activeConvId");
    assert.equal(inp.value, "typed-in-c2", "stale fork response must not overwrite c2 composer input");
  } finally {
    ctx.cleanup();
  }
});

test("drawers saveEditedFile does not clobber preview state when switched to another file mid-save", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const { Agy } = ctx.window;
    Agy.state.previewPath = "/tmp/a.txt";
    Agy.state.previewText = "old-a";
    Agy.state.previewChunk = null;
    ctx.document.getElementById("preview-editor").value = "new-a";

    let resolveSave;
    ctx.setRoute("PUT /api/files/write", () => new Promise((r) => { resolveSave = r; }));

    const saveP = Agy.saveEditedFile();
    await ctx.flush(1);

    // User opens another file before PUT finishes.
    Agy.state.previewPath = "/tmp/b.txt";
    Agy.state.previewText = "content-b";
    ctx.document.getElementById("preview-content").textContent = "content-b";

    resolveSave(okJson({ ok: true }));
    await saveP;
    await ctx.flush(2);

    assert.equal(Agy.state.previewText, "content-b", "stale save must not overwrite file B previewText");
    assert.equal(ctx.document.getElementById("preview-content").textContent, "content-b");
  } finally {
    ctx.cleanup();
  }
});

test("drawers loadLogSources ignores out-of-order stale response", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const sel = ctx.document.getElementById("log-source-select");
    const resolvers = [];
    ctx.setRoute("GET /api/logs/sources", () => new Promise((r) => resolvers.push(r)));

    const p1 = ctx.window.Agy.loadLogSources();
    const p2 = ctx.window.Agy.loadLogSources();
    await ctx.flush(1);

    // Newer call resolves first with ["new"].
    resolvers[1](okJson({ sources: [{ id: "docker:new", label: "New" }] }));
    await p2;
    // Older call resolves later with ["stale"].
    resolvers[0](okJson({ sources: [{ id: "docker:stale", label: "Stale" }] }));
    await p1;
    await ctx.flush(2);

    const values = [...sel.options].map((o) => o.value);
    assert.deepEqual(values, ["docker:new"], `stale log sources overwrote newer ones: ${values}`);
  } finally {
    ctx.cleanup();
  }
});

test("approval-dock syncPendingApprovals does not re-add a recently resolved approval card", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const { Agy } = ctx.window;
    Agy.state.activeConvId = "c1";
    Agy.showPendingApprovalInDock({ approval_id: "ap-1", name: "run_command", args: { cmd: "ls" } });
    const allowBtn = ctx.document.querySelector('[data-approval-id="ap-1"] .btn-approve, [data-approval-id="ap-1"] button');
    assert.ok(allowBtn, "approval button should exist");

    ctx.setRoute("POST /api/approvals/ap-1", () => okJson({ ok: true }));
    ctx.setRoute("GET /api/conversations/c1/approvals", () =>
      okJson({
        pending: [{ approval_id: "ap-1", name: "run_command", args: { cmd: "ls" } }],
        pending_questions: [],
      }),
    );
    allowBtn.click();
    await ctx.flush(6);
    await Agy.syncPendingApprovals("c1");
    await ctx.flush(4);

    assert.equal(
      ctx.document.querySelector('[data-approval-id="ap-1"]'),
      null,
      "recently resolved approval card must not reappear on stale poll response",
    );
  } finally {
    ctx.cleanup();
  }
});

test("composer saves draft back when golden prefill gate returns early after conv switch", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const { Agy } = ctx.window;
    Agy.state.activeConvId = "c1";
    Agy.state.conversations = [{ id: "c1", title: "One", backend: "primary" }, { id: "c2", title: "Two", backend: "primary" }];
    Agy.state.messages = [];
    Agy.state.connection = { type: "llama_cpp" };
    Agy.state.llamaSlots = { enabled: true, golden_blocking: true, golden_ready_this_run: false, active_slot_conversation: null };

    let resolveEnsure;
    Agy.runGoldenPrefillEnsure = () => new Promise((r) => { resolveEnsure = r; });

    const inp = ctx.document.getElementById("prompt-input");
    inp.value = "my important unsent prompt";

    const sendP = Agy.sendPrompt("my important unsent prompt");
    await ctx.flush(2);
    // Switch conv while waiting on golden prefill.
    Agy.state.activeConvId = "c2";
    inp.value = "";
    resolveEnsure({ ok: true });
    await sendP;
    await ctx.flush(2);

    const saved = Agy.getDraft ? Agy.getDraft("c1") : ctx.window.localStorage.getItem("agy_draft_c1");
    assert.equal(saved, "my important unsent prompt", "unsent draft must be restored to c1 when send aborts after conv switch");
  } finally {
    ctx.cleanup();
  }
});
