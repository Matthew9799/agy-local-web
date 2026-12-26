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

test("showLogin settles open custom modals, removes overlays, and cleans Escape listener", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1", autoDialogs: false });
  try {
    await ctx.flush(8);
    const { Agy } = ctx.window;
    let settled = false;
    let result = "unset";
    const p = Agy.confirmDialog("Delete item?").then((v) => {
      settled = true;
      result = v;
    });
    assert.ok(ctx.document.querySelector(".dlg-ok"), "dialog overlay should be mounted");

    Agy.showLogin();
    await p;
    await ctx.flush(2);

    assert.equal(settled, true, "showLogin must settle open custom dialog promises");
    assert.equal(result, false, "dismissed confirmDialog must resolve to false");
    assert.equal(ctx.document.querySelector(".dlg-ok"), null, "dialog overlay must be removed on logout");

    const ev = new ctx.window.KeyboardEvent("keydown", { key: "Escape", cancelable: true, bubbles: true });
    ctx.document.dispatchEvent(ev);
    assert.equal(ev.defaultPrevented, false, "capture-phase Escape listener must not leak after logout");
  } finally {
    ctx.cleanup();
  }
});

test("loadLogSources refreshes options when called again after container change", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(8);
    const sel = ctx.document.getElementById("log-source-select");
    sel.innerHTML = '<option value="docker:old">old</option>';
    let fetched = 0;
    ctx.setRoute("GET /api/logs/sources", () => {
      fetched++;
      return okJson({ sources: [{ id: "docker:new", label: "new" }] });
    });
    await ctx.window.Agy.loadLogSources();
    assert.equal(fetched, 1, "loadLogSources must re-fetch even when options already exist");
    sel.value = "docker:new";
    assert.equal(sel.value, "docker:new", "newly created container must appear in log sources");
  } finally {
    ctx.cleanup();
  }
});

test("parseUserMessageAttachments handles 4-backtick fences containing triple backticks", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const raw =
      "[Attached file: README.md (/tmp/README.md)]\n````\n# Hi\n```js\nx=1\n```\nend\n````";
    const parsed = ctx.window.Agy.parseUserMessageAttachments(raw);
    assert.equal(parsed.cleanText.trim(), "", `4-backtick fence leaked tail into cleanText: ${parsed.cleanText}`);
    assert.equal(parsed.files.length, 1);
  } finally {
    ctx.cleanup();
  }
});

test("createNewConversation does not overwrite active conv if user switched mid-flight", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c-initial" });
  try {
    await ctx.flush(8);
    const { Agy } = ctx.window;
    let resolvePost;
    ctx.setRoute("POST /api/conversations", () => new Promise((res) => { resolvePost = res; }));
    ctx.setRoute("GET /api/conversations/c-other", () =>
      okJson({
        conversation: { id: "c-other", title: "Other", workspace: "/workspace" },
        messages: [{ id: "m1", role: "user", content: "keep me" }],
        has_more: false,
        total: 1,
      })
    );

    const createPromise = Agy.createNewConversation();
    await Agy.selectConversation("c-other");
    assert.equal(Agy.state.activeConvId, "c-other");

    resolvePost(okJson({ conversation: { id: "c-new", title: "New", workspace: "/workspace" } }));
    await createPromise;

    assert.equal(Agy.state.activeConvId, "c-other", "stale createNewConversation must not hijack activeConvId");
    assert.equal(Agy.state.messages.length, 1, "stale createNewConversation must not wipe active messages");
  } finally {
    ctx.cleanup();
  }
});

test("refreshWorkflowPanel ignores response resolving after logout", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(8);
    const { Agy } = ctx.window;
    let resolveWf;
    ctx.setRoute("GET /api/workflows", () => new Promise((res) => { resolveWf = res; }));

    const p = Agy.refreshWorkflowPanel();
    Agy.showLogin();
    resolveWf(okJson({ workflows: [{ id: "w1", title: "WF", status: "running", parent_conversation_id: "c1", steps: [] }] }));
    await p;
    await ctx.flush(2);

    assert.ok(
      ctx.document.getElementById("btn-workflows").classList.contains("hidden"),
      "workflow badge must stay hidden after logout"
    );
  } finally {
    ctx.cleanup();
  }
});

test("uploadAttachments ignores response resolving after logout", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(8);
    const { Agy } = ctx.window;
    let resolveUp;
    ctx.setRoute("POST /api/uploads", () => new Promise((res) => { resolveUp = res; }));
    const file = new ctx.window.File(["secret"], "secret.txt", { type: "text/plain" });
    const p = Agy.uploadAttachments([file]);
    Agy.showLogin();
    resolveUp(okJson({ ok: true, files: [{ filename: "x_secret.txt", original_name: "secret.txt", path: "/data/uploads/x_secret.txt", size: 6 }] }));
    await p;
    assert.equal(Agy.state.attachments.length, 0, "upload completing after logout must not populate state.attachments");
  } finally {
    ctx.cleanup();
  }
});

test("cancelling Auto-approve confirmDialog does not send PATCH", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1", autoDialogs: false });
  try {
    await ctx.flush(10);
    const before = ctx.fetchCalls.filter((c) => c.method === "PATCH" && c.path.includes("/api/conversations/")).length;
    const chk = ctx.document.getElementById("toggle-allow-all");
    chk.checked = true;
    chk.dispatchEvent(new ctx.window.Event("change", { bubbles: true }));
    await ctx.flush(1);
    const cancelBtn = ctx.document.querySelector(".dlg-cancel");
    assert.ok(cancelBtn, "confirm dialog should appear");
    cancelBtn.click();
    await ctx.flush(6);
    const after = ctx.fetchCalls.filter((c) => c.method === "PATCH" && c.path.includes("/api/conversations/")).length;
    assert.equal(after, before, "cancelling Auto-approve must not fire PATCH");
    assert.equal(chk.checked, false);
  } finally {
    ctx.cleanup();
  }
});

test("setReasoningLevel rolls back undefined prior value and ignores stale failure", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(8);
    const { Agy } = ctx.window;
    Agy.state.conversations = [{ id: "c1", title: "C1", workspace: "/workspace" }];
    Agy.state.reasoningLevels = ["low", "medium", "high"];
    Agy.state.reasoningLevel = "medium";

    let rejectFirst;
    let call = 0;
    ctx.setRoute("PATCH /api/conversations/c1", () => {
      call++;
      if (call === 1) return new Promise((_, rej) => { rejectFirst = rej; });
      return okJson({ conversation: { id: "c1", title: "C1", workspace: "/workspace", reasoning_level: "low" } });
    });

    const p1 = Agy.setReasoningLevel("high");
    const p2 = Agy.setReasoningLevel("low");
    await p2;
    assert.equal(Agy.state.reasoningLevel, "low");
    rejectFirst(new Error("stale fail"));
    await p1;
    assert.equal(Agy.state.reasoningLevel, "low", "stale failing setReasoningLevel must not revert newer success");
  } finally {
    ctx.cleanup();
  }
});

test("openSecurityModal ignores response after logout and clears prior DOM", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(8);
    const { Agy } = ctx.window;
    let resolveConn;
    ctx.setRoute("GET /api/settings/connection", () => new Promise((res) => { resolveConn = res; }));
    const p = Agy.openSecurityModal();
    Agy.showLogin();
    resolveConn(okJson({ connection: { type: "openai_compat", base_url: "https://secret.example", extra_headers: { "X-Secret": "leak" } } }));
    await p;
    await ctx.flush(2);
    assert.equal(Agy.state.connection, null, "openSecurityModal must not repopulate state.connection after logout");
  } finally {
    ctx.cleanup();
  }
});
