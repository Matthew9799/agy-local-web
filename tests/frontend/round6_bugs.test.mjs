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

test("loadGitDiff ignores stale out-of-order response and logout", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const { Agy } = ctx.window;
    const resolvers = [];
    ctx.setRoute("GET /api/git/diff?path=%2Fws-a", () => new Promise((r) => resolvers.push(r)));
    ctx.setRoute("GET /api/git/diff?path=%2Fws-b", () => new Promise((r) => resolvers.push(r)));

    const wsSel = ctx.document.getElementById("workspace-select");
    if (wsSel) {
      wsSel.innerHTML = '<option value="/ws-a">/ws-a</option><option value="/ws-b">/ws-b</option>';
      wsSel.value = "/ws-a";
    }
    const p1 = Agy.loadGitDiff();
    if (wsSel) wsSel.value = "/ws-b";
    const p2 = Agy.loadGitDiff();
    await ctx.flush(1);

    resolvers[1](okJson({ is_git_repo: true, status: "NEW_B", diff: "+new-b" }));
    await p2;
    resolvers[0](okJson({ is_git_repo: true, status: "STALE_A", diff: "+stale-a" }));
    await p1;
    await ctx.flush(2);

    assert.ok(
      ctx.document.getElementById("diff-view").textContent.includes("NEW_B"),
      "newer diff should remain visible",
    );
    assert.ok(
      !ctx.document.getElementById("diff-view").textContent.includes("STALE_A"),
      "stale git diff overwrote newer diff",
    );
  } finally {
    ctx.cleanup();
  }
});

test("refreshStatus ignores response resolving after logout", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const { Agy } = ctx.window;
    let resolveSt;
    ctx.setRoute("GET /api/status?force=1", () => new Promise((r) => { resolveSt = r; }));

    const p = Agy.refreshStatus({ force: true });
    await ctx.flush(1);
    Agy.showLogin();
    resolveSt(okJson({ online: true, desktop_reachable: true, loaded: true, model: "LEAKED_MODEL_R6" }));
    await p;
    await ctx.flush(2);

    assert.notEqual(
      Agy.state.liveModelName,
      "LEAKED_MODEL_R6",
      "refreshStatus must not mutate state after logout",
    );
  } finally {
    ctx.cleanup();
  }
});

test("updateNotifyButton syncs aria-pressed", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const btn = ctx.document.getElementById("btn-notify");
    assert.ok(btn, "#btn-notify should exist");
    ctx.window.Agy.state.notifyEnabled = true;
    ctx.window.Agy.updateNotifyButton();
    assert.equal(btn.getAttribute("aria-pressed"), "true", "aria-pressed must be true when enabled");
    ctx.window.Agy.state.notifyEnabled = false;
    ctx.window.Agy.updateNotifyButton();
    assert.equal(btn.getAttribute("aria-pressed"), "false", "aria-pressed must be false when disabled");
  } finally {
    ctx.cleanup();
  }
});
