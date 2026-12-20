import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";

test("sw.js install, activate, fetch, push, notificationclick achieve ~100% coverage", async () => {
  const prevSelf = globalThis.self;
  const prevCaches = globalThis.caches;
  const prevFetch = globalThis.fetch;
  try {
  const listeners = {};
  const cacheStore = new Map();
  const addedAll = [];
  const deletedKeys = [];
  const shownNotifications = [];
  let skipWaitingCalled = false;
  let claimed = false;

  const fakeCache = {
    addAll: async (urls) => addedAll.push(...urls),
    put: async (req, res) => cacheStore.set(req.url, res),
  };

  globalThis.self = {
    location: { origin: "https://agy.local" },
    skipWaiting: async () => {
      skipWaitingCalled = true;
    },
    clients: {
      claim: async () => {
        claimed = true;
      },
      matchAll: async () => [],
      openWindow: async (u) => u,
    },
    registration: {
      showNotification: async (title, opts) => {
        shownNotifications.push({ title, opts });
      },
    },
    addEventListener: (name, fn) => {
      listeners[name] = fn;
    },
  };

  const swPath = path.resolve("app/static/sw.js");
  const swSrc = fs.readFileSync(swPath, "utf-8");
  const cacheMatch = swSrc.match(/const\s+CACHE\s*=\s*"([^"]+)"/);
  const activeCache = cacheMatch ? cacheMatch[1] : "agy-local-v34";

  globalThis.caches = {
    open: async () => fakeCache,
    keys: async () => ["agy-local-v29", activeCache],
    delete: async (k) => {
      deletedKeys.push(k);
      return true;
    },
    match: async (req) => cacheStore.get(req.url),
  };

  let nextFetchOffline = false;
  globalThis.fetch = async (req) => {
    if (nextFetchOffline) throw new Error("network down");
    return {
      ok: !req.url.includes("notok"),
      type: "basic",
      redirected: false,
      headers: { get: () => "" },
      url: req.url,
      clone() {
        return { ...this, cloned: true };
      },
    };
  };

  vm.runInThisContext(swSrc, { filename: swPath });

  // install
  let p;
  listeners.install({ waitUntil: (pr) => (p = pr) });
  await p;
  assert.equal(skipWaitingCalled, true);
  assert.ok(addedAll.includes("/"));

  // activate
  listeners.activate({ waitUntil: (pr) => (p = pr) });
  await p;
  assert.deepEqual(deletedKeys, ["agy-local-v29"]);
  assert.equal(claimed, true);

  // fetch: skip non-GET & /api/
  let responded = false;
  listeners.fetch({ request: { method: "POST", url: "https://agy.local/x" }, respondWith: () => (responded = true) });
  assert.equal(responded, false);
  listeners.fetch({ request: { method: "GET", url: "https://agy.local/api/status" }, respondWith: () => (responded = true) });
  assert.equal(responded, false);

  // fetch: cache-first miss -> fetch -> cache put -> cache hit (scoped to /static/)
  let respPromise;
  listeners.fetch({ request: { method: "GET", url: "https://agy.local/static/icon-192.png" }, respondWith: (pr) => (respPromise = pr) });
  const iconRes = await respPromise;
  assert.equal(iconRes.ok, true);
  listeners.fetch({ request: { method: "GET", url: "https://agy.local/static/icon-192.png" }, respondWith: (pr) => (respPromise = pr) });
  const cachedIcon = await respPromise;
  assert.equal(cachedIcon.cloned, true);

  // fetch: non-/static/ .png uses network-first (never cache-first)
  listeners.fetch({ request: { method: "GET", url: "https://agy.local/uploads/secret.png" }, respondWith: (pr) => (respPromise = pr) });
  assert.equal((await respPromise).ok, true);
  listeners.fetch({ request: { method: "GET", url: "https://agy.local/uploads/secret.png" }, respondWith: (pr) => (respPromise = pr) });
  assert.equal((await respPromise).cloned, undefined);

  // fetch: network-first ok & offline fallback
  listeners.fetch({ request: { method: "GET", url: "https://agy.local/index.html" }, respondWith: (pr) => (respPromise = pr) });
  assert.equal((await respPromise).ok, true);
  nextFetchOffline = true;
  listeners.fetch({ request: { method: "GET", url: "https://agy.local/index.html" }, respondWith: (pr) => (respPromise = pr) });
  assert.equal((await respPromise).cloned, true);
  nextFetchOffline = false;

  // push: JSON + plain text fallback + no data
  listeners.push({ data: { json: () => ({ title: "Hi", body: "Done", url: "/?cid=1", tag: "t1" }) }, waitUntil: (pr) => (p = pr) });
  await p;
  listeners.push({ data: { json: () => { throw new Error("bad"); }, text: () => "Plain" }, waitUntil: (pr) => (p = pr) });
  await p;
  listeners.push({ data: null, waitUntil: (pr) => (p = pr) });
  await p;
  assert.equal(shownNotifications.length, 3);
  assert.equal(shownNotifications[1].opts.body, "Plain");

  // notificationclick: openWindow when no matching client, focus when matching client exists
  let closed = false;
  listeners.notificationclick({ notification: { close: () => (closed = true), data: { url: "/?cid=9" } }, waitUntil: (pr) => (p = pr) });
  assert.equal(await p, "/?cid=9");
  assert.equal(closed, true);

  let focused = false;
  globalThis.self.clients.matchAll = async () => [{ url: "https://agy.local/", focus: async () => (focused = true) }];
  listeners.notificationclick({ notification: { close: () => {}, data: {} }, waitUntil: (pr) => (p = pr) });
  await p;
  assert.equal(focused, true);
  } finally {
    globalThis.self = prevSelf;
    globalThis.caches = prevCaches;
    globalThis.fetch = prevFetch;
  }
});
