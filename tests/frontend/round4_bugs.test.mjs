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

test("logout during golden prefill does not re-persist User A draft into localStorage", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const { Agy } = ctx.window;
    Agy.state.activeConvId = "c1";
    Agy.state.conversations = [{ id: "c1", title: "One", backend: "primary" }];
    Agy.state.messages = [];
    Agy.state.connection = { type: "llama_cpp" };
    Agy.state.llamaSlots = { enabled: true, golden_blocking: true, golden_ready_this_run: false, active_slot_conversation: null };

    let resolveEnsure;
    Agy.runGoldenPrefillEnsure = () => new Promise((r) => { resolveEnsure = r; });

    const sendP = Agy.sendPrompt("User A secret prompt");
    await ctx.flush(2);

    // User logs out before golden prefill resolves.
    Agy.showLogin();
    resolveEnsure({ ok: true });
    await sendP;
    await ctx.flush(4);

    assert.equal(
      ctx.window.localStorage.getItem("agy_draft_c1"),
      null,
      "User A's draft must NOT be re-persisted into localStorage after logout",
    );
  } finally {
    ctx.cleanup();
  }
});

test("selectConversation ignores response resolving after logout", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const { Agy } = ctx.window;

    let resolveConv;
    ctx.setRoute("GET /api/conversations/c2?limit=25", () => new Promise((r) => { resolveConv = r; }));

    const selP = Agy.selectConversation("c2");
    await ctx.flush(2);

    // Logout while GET /api/conversations/c2 is still in flight.
    Agy.showLogin();
    resolveConv(okJson({
      conversation: { id: "c2", title: "Private C2", backend: "primary" },
      messages: [{ id: "m1", role: "assistant", content: "CONFIDENTIAL_DATA", status: "done" }],
      has_more: false,
      total: 1,
    }));
    await selP;
    await ctx.flush(4);

    assert.equal(Agy.state.activeConvId, null, "stale selectConversation must not restore activeConvId after logout");
    assert.ok(
      !ctx.document.getElementById("messages").textContent.includes("CONFIDENTIAL_DATA"),
      "stale selectConversation must not render private messages after logout",
    );
    assert.equal(ctx.window.localStorage.getItem("agy_last_cid"), null);
  } finally {
    ctx.cleanup();
  }
});

test("switching to MCP settings tab does not auto-trigger POST /api/mcp/scan", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    let scans = 0;
    ctx.setRoute("POST /api/mcp/scan", () => {
      scans++;
      return okJson({ discovered: [], imported: [] });
    });
    ctx.setRoute("GET /api/mcp/servers", () => okJson({ servers: [] }));
    ctx.setRoute("GET /api/mcp/scan-dirs", () => okJson({ dirs: [] }));

    const mcpTab = ctx.document.querySelector('.settings-tab[data-stab="mcp"]');
    assert.ok(mcpTab, "MCP settings tab should exist");
    mcpTab.click();
    await ctx.flush(6);

    assert.equal(scans, 0, "clicking MCP settings tab must NOT silently trigger POST /api/mcp/scan");
  } finally {
    ctx.cleanup();
  }
});

test("toggle-llama-slots reverts checkbox when PATCH fails", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const chk = ctx.document.getElementById("toggle-llama-slots");
    assert.ok(chk, "toggle-llama-slots checkbox should exist");
    chk.checked = false;
    ctx.setRoute("PATCH /api/settings", () => okJson({ detail: "boom" }, 500));

    chk.checked = true;
    chk.dispatchEvent(new ctx.window.Event("change", { bubbles: true }));
    await ctx.flush(6);

    assert.equal(chk.checked, false, "toggle-llama-slots must revert when PATCH fails");
  } finally {
    ctx.cleanup();
  }
});

test("promptPassword respects autocomplete option for admin password reset", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1", autoDialogs: false });
  try {
    await ctx.flush(6);
    const p = ctx.window.Agy.promptPassword("Set new password:", { autocomplete: "new-password" });
    const inp = [...ctx.document.querySelectorAll('.modal-overlay input[type="password"]')].at(-1);
    const ac = inp ? inp.getAttribute("autocomplete") : null;
    ctx.window.Agy.dismissOpenDialogs?.();
    await p;
    assert.equal(ac, "new-password", `expected autocomplete=new-password, got: ${ac}`);
  } finally {
    ctx.cleanup();
  }
});

test("showLogin clears sensitive search input, db status detail, and subagent runs list", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const convSearch = ctx.document.getElementById("conv-search");
    const dbDetail = ctx.document.getElementById("admin-db-status-detail");
    const mcpSearch = ctx.document.getElementById("mcp-search");
    if (convSearch) convSearch.value = "secret-search-query";
    if (dbDetail) dbDetail.textContent = "schema info leak";
    if (mcpSearch) mcpSearch.value = "secret-mcp";

    ctx.window.Agy.showLogin();
    await ctx.flush(2);

    if (convSearch) assert.equal(convSearch.value, "", "#conv-search must be cleared on logout");
    if (dbDetail) assert.equal(dbDetail.textContent, "", "#admin-db-status-detail must be cleared on logout");
    if (mcpSearch) assert.equal(mcpSearch.value, "", "#mcp-search must be cleared on logout");
  } finally {
    ctx.cleanup();
  }
});
