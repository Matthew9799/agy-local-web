const CACHE = "agy-local-v100";
const SHELL = [
  "/",
  "/static/css/tokens.css?v=100",
  "/static/css/primitives.css?v=100",
  "/static/css/layout.css?v=100",
  "/static/css/chat.css?v=100",
  "/static/css/markdown.css?v=100",
  "/static/css/activity.css?v=100",
  "/static/css/composer.css?v=100",
  "/static/css/drawer.css?v=100",
  "/static/css/modals.css?v=100",
  "/static/css/responsive.css?v=100",
  "/static/vendor/purify.min.js",
  "/static/vendor/highlight-dark.min.css",
  "/static/js/core.js?v=100",
  "/static/js/contracts.js?v=100",
  "/static/js/markdown.js?v=100",
  "/static/js/auth.js?v=100",
  "/static/js/context-pill.js?v=100",
  "/static/js/models.js?v=100",
  "/static/js/conversations.js?v=100",
  "/static/js/attachments.js?v=100",
  "/static/js/tools-ui.js?v=100",
  "/static/js/messages.js?v=100",
  "/static/js/approval-dock.js?v=100",
  "/static/js/streaming.js?v=100",
  "/static/js/composer.js?v=100",
  "/static/js/drawers.js?v=100",
  "/static/js/subagents.js?v=100",
  "/static/js/workflows.js?v=100",
  "/static/js/settings.js?v=100",
  "/static/app.js?v=100",
  "/static/manifest.json?v=23",
];

self.addEventListener("install", (ev) => {
  ev.waitUntil(caches.open(CACHE).then((c) => c.addAll(SHELL)).then(() => self.skipWaiting()));
});

self.addEventListener("activate", (ev) => {
  ev.waitUntil(
    caches.keys().then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim())
  );
});

function isCacheableResponse(res, origin) {
  if (!res || !res.ok || res.redirected || res.type !== "basic") return false;
  if (origin !== self.location.origin) return false;
  const cc = (res.headers && res.headers.get("cache-control")) || "";
  return !/no-store|private/i.test(cc);
}

self.addEventListener("fetch", (ev) => {
  const url = new URL(ev.request.url);
  if (ev.request.method !== "GET" || url.origin !== self.location.origin || url.pathname.startsWith("/api/") || url.pathname === "/sw.js") return;
  const isNavShell = url.origin === self.location.origin && url.pathname === "/";
  const cacheKey = isNavShell ? "/" : ev.request;
  // Review fix v5.5.9 (P2-7): vendor assets are no longer cache-first forever.
  // Stale-while-revalidate: serve the cached copy instantly but revalidate in
  // the background, so an in-place vendor update (even without a `?v=` bump)
  // reaches clients on the next visit instead of being pinned until the cache
  // key is manually bumped. Icons stay cache-first (truly immutable names).
  if (url.pathname.startsWith("/static/vendor/")) {
    ev.respondWith(
      caches.open(CACHE).then((cache) =>
        cache.match(cacheKey).then((cached) => {
          const network = fetch(ev.request, { cache: "no-cache" })
            .then((res) => {
              if (isCacheableResponse(res, url.origin)) {
                cache.put(cacheKey, res.clone());
              }
              return res;
            })
            .catch(async () => cached || (await caches.match(cacheKey)) || Response.error());
          return cached || network;
        })
      )
    );
    return;
  }
  if (
    url.pathname.startsWith("/static/") &&
    (url.pathname.endsWith(".png") || url.pathname.endsWith(".ico") || url.pathname.endsWith(".svg"))
  ) {
    ev.respondWith(
      caches.match(cacheKey).then((cached) => {
        if (cached) return cached;
        return fetch(ev.request).then((res) => {
          if (isCacheableResponse(res, url.origin)) {
            const clone = res.clone();
            caches.open(CACHE).then((c) => c.put(cacheKey, clone));
          }
          return res;
        }).catch(() => Response.error());
      })
    );
    return;
  }
  ev.respondWith(
    fetch(ev.request)
      .then((res) => {
        if (isCacheableResponse(res, url.origin)) {
          const clone = res.clone();
          caches.open(CACHE).then((c) => c.put(cacheKey, clone));
        }
        return res;
      })
      .catch(async () => (await caches.match(cacheKey)) || Response.error())
  );
});

self.addEventListener("push", (ev) => {
  let data = { title: "Antigravity Local", body: "New update", url: "/", tag: "agy" };
  try {
    if (ev.data) data = { ...data, ...ev.data.json() };
  } catch {
    if (ev.data) data.body = ev.data.text();
  }
  ev.waitUntil(
    self.registration.showNotification(data.title || "Antigravity Local", {
      body: data.body || "",
      icon: "/apple-touch-icon.png?v=23",
      badge: "/static/icon-192.png?v=23",
      tag: data.tag || "agy",
      renotify: true,
      data: { url: data.url || "/" },
    })
  );
});

self.addEventListener("message", (ev) => {
  if (ev.data && ev.data.type === "PURGE_CACHE") {
    ev.waitUntil(caches.keys().then((keys) => Promise.all(keys.map((k) => caches.delete(k)))));
  }
});

self.addEventListener("notificationclick", (ev) => {
  ev.notification.close();
  const rawUrl = (ev.notification.data && ev.notification.data.url) || "/";
  let targetUrl = "/";
  try {
    const parsed = new URL(String(rawUrl), self.location.origin);
    if (parsed.origin === self.location.origin) {
      targetUrl = parsed.pathname + parsed.search + parsed.hash;
    }
  } catch {
    targetUrl = "/";
  }
  ev.waitUntil(
    self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((clients) => {
      for (const c of clients) {
        let cur = null;
        try { cur = new URL(c.url); } catch {}
        const sameOrigin = Boolean(cur && cur.origin === self.location.origin);
        if (sameOrigin && "focus" in c) {
          const curPath = cur.pathname + cur.search + cur.hash;
          const alreadyAtRoot = targetUrl === "/" && cur.pathname === "/";
          if (typeof c.navigate === "function" && targetUrl && !alreadyAtRoot && curPath !== targetUrl) {
            return c.navigate(targetUrl).then(() => c.focus()).catch(() => c.focus());
          }
          return c.focus();
        }
      }
      if (self.clients.openWindow) return self.clients.openWindow(targetUrl);
    })
  );
});
