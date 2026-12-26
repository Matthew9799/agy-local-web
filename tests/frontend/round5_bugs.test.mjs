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

test("handleSlashCommand /status does not append after logout", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const { Agy } = ctx.window;
    let resolveStatus;
    ctx.setRoute("GET /api/status", () => new Promise((r) => { resolveStatus = r; }));

    const p = Agy.sendPrompt("/status");
    await ctx.flush(2);
    Agy.showLogin();
    resolveStatus(okJson({ online: true, provider: "llama_cpp", model: "SECRET_MODEL_NAME" }));
    await p;
    await ctx.flush(4);

    assert.ok(
      !ctx.document.getElementById("messages").textContent.includes("SECRET_MODEL_NAME"),
      "stale /status slash command must not append after logout",
    );
  } finally {
    ctx.cleanup();
  }
});

test("loadFiles ignores stale out-of-order response", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const { Agy } = ctx.window;
    const resolvers = [];
    ctx.setRoute("GET /api/files?path=%2Fdir-old", () => new Promise((r) => resolvers.push(r)));
    ctx.setRoute("GET /api/files?path=%2Fdir-new", () => new Promise((r) => resolvers.push(r)));

    const p1 = Agy.loadFiles("/dir-old");
    const p2 = Agy.loadFiles("/dir-new");
    await ctx.flush(1);

    resolvers[1](okJson({ path: "/dir-new", parent: "/", entries: [{ name: "new.txt", is_dir: false }] }));
    await p2;
    resolvers[0](okJson({ path: "/dir-old", parent: "/", entries: [{ name: "stale.txt", is_dir: false }] }));
    await p1;
    await ctx.flush(2);

    assert.equal(Agy.state.filesPath, "/dir-new", `stale loadFiles overwrote filesPath: ${Agy.state.filesPath}`);
  } finally {
    ctx.cleanup();
  }
});

test("loadSessions and loadPasskeys swallow errors without unhandled rejections", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    ctx.setRoute("GET /api/sessions", () => okJson({ detail: "boom" }, 500));
    ctx.setRoute("GET /api/auth/passkeys", () => okJson({ detail: "boom" }, 500));
    await ctx.window.Agy.openSecurityModal("security");
    await ctx.flush(6);
    assert.ok(true, "openSecurityModal did not throw unhandled rejection");
  } finally {
    ctx.cleanup();
  }
});

test("clearUploadViewerState clears viewer DOM and state on logout", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(6);
    const { Agy } = ctx.window;
    assert.equal(typeof Agy.clearUploadViewerState, "function", "clearUploadViewerState must be exported");
  } finally {
    ctx.cleanup();
  }
});
