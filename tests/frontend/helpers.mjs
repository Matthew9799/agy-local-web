import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { JSDOM } from "jsdom";

const INDEX_HTML = fs.readFileSync(path.resolve("app/static/index.html"), "utf-8");
const SCRIPT_FILES = [...INDEX_HTML.matchAll(/<script\s+src="\/static\/([^"?]+)(?:\?[^"]*)?"[^>]*>/g)]
  .map((m) => {
    const absPath = path.resolve("app/static", m[1]);
    return { absPath, code: fs.readFileSync(absPath, "utf-8") };
  });

export async function flush(ticks = 6) {
  for (let i = 0; i < ticks; i++) {
    await new Promise((r) => setTimeout(r, 0));
  }
}

export function sseBody(events) {
  const chunks = events.map(
    ([ev, data]) => new TextEncoder().encode(`event: ${ev}\ndata: ${JSON.stringify(data ?? {})}\n\n`)
  );
  let idx = 0;
  return {
    getReader() {
      return {
        async read() {
          if (idx >= chunks.length) return { done: true, value: undefined };
          return { done: false, value: chunks[idx++] };
        },
      };
    },
  };
}

export function mountApp({ authed = true, routes = {}, initialCid = "", pushSubscribed = false, initialStorage = {}, autoDialogs = true } = {}) {
  const url = initialCid ? `https://agy.local/?cid=${initialCid}` : "https://agy.local/";
  const dom = new JSDOM(INDEX_HTML, {
    url,
    pretendToBeVisual: true,
    runScripts: "outside-only",
  });
  const win = dom.window;
  const doc = win.document;

  const intervals = [];
  const timeouts = [];
  const fetchCalls = [];
  const wsInstances = [];
  const routeMap = new Map(Object.entries(routes));

  const defaultJson = (obj, status = 200) => ({
    ok: status >= 200 && status < 300,
    status,
    headers: { get: () => "application/json" },
    json: async () => obj,
    text: async () => JSON.stringify(obj),
  });

  const baseRoutes = {
    "GET /api/auth/me": () =>
      authed
        ? defaultJson({ authenticated: true, username: "matt", totp_enabled: false, gemini_configured: true, passkey_count: 1 })
        : defaultJson({ detail: "Unauthorized" }, 401),
    "GET /api/config": () =>
      defaultJson({
        workspaces: ["/workspace", "/home/matt"],
        default_workspace: "/workspace",
        mcp_servers: [{ id: "audit", name: "Audit", enabled: false, transport: "stdio", command: "python3" }],
        personas: [{ id: "default", name: "Default", instructions: "" }, { id: "ops", name: "Homelab Ops", instructions: "Ops" }],
        templates: [{ id: "t1", name: "Health Check", prompt: "Check health" }],
        connection: { type: "ollama", label: "Ollama", base_url: "http://127.0.0.1:11434/v1", model: "llama3", has_api_key: false, extra_headers: {}, compaction_token_threshold: 96000 },
        presets: {
          strata: { label: "Strata", default_base_url: "http://127.0.0.1:8080/v1", default_model: "auto", needs_api_key: true, supports_wol: true },
          ollama: { label: "Ollama", default_base_url: "http://127.0.0.1:11434/v1", default_model: "llama3", needs_api_key: false },
          gemini: { label: "Gemini", default_base_url: "", default_model: "gemini-2.5-flash", needs_api_key: true },
          llama_cpp: { label: "llama.cpp", default_base_url: "http://127.0.0.1:8080/v1", default_model: "auto", needs_api_key: false },
        },
        profiles: [{ id: "p1", name: "Default Ollama", type: "ollama", base_url: "http://127.0.0.1:11434/v1", model: "llama3", has_api_key: false }],
      }),
    "GET /api/settings": () => defaultJson({ idle_unload_minutes: 30, gemini_configured: true }),
    "GET /api/conversations": () =>
      defaultJson({
        conversations: [
          {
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
          },
        ],
      }),
    "GET /api/conversations/c1": () =>
      defaultJson({
        conversation: {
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
        },
        messages: [
          { id: "m1", role: "user", content: "Hello", status: "done", tools: [] },
          {
            id: "m2",
            role: "assistant",
            content: "# Title\n\n| A | B |\n| :--- | ---: |\n| 1 | 2 |\n\n```js\nconsole.log(1)\n```\n\n`code` **bold** *em* ~~strike~~ [link](https://x.test)",
            thoughts: "Thinking step",
            tools: [{ id: "t1", name: "run_command", args: { command_line: "ls" }, status: "done", result: "ok", truncated: true, full_size: 9999 }],
            segments: [{ type: "tool", tool_id: "t1" }, { type: "text", text: "Done" }],
            usage: { prompt_tokens: 1500, completion_tokens: 120, context_native: 65536, predicted_per_second: 42.5, secs: 1.2 },
            status: "done",
          },
        ],
        total_messages: 2,
        has_more: false,
        oldest_id: "m1",
        running: false,
        queue: [],
        artifacts: [{ id: "a1", title: "Spec", content: "# Spec", kind: "markdown", created_at: 1700000000 }],
        pending_approvals: [],
      }),
    "GET /api/status": () =>
      defaultJson({
        provider_type: "ollama",
        provider_label: "Ollama",
        desktop_reachable: true,
        loaded: true,
        model: "llama3",
        models: ["llama3"],
        context_native: 65536,
        supports_wol: false,
      }),
    "GET /api/push/vapid-public-key": () => defaultJson({ public_key: "BEl62iUYgUivxIkv69yViEuiBIa-Ib9-SkvMeAtA3LFgDzkrxZJjSgSnfckjBJuBkr3qBUYIHBQFLXYp5Nksh8", subscription_count: 0 }),
    "GET /api/conversations/c1/approvals": () => defaultJson({ pending: [], running: false }),
    "POST /api/conversations": () => defaultJson({ conversation: { id: "c-new", title: "New conversation", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] } }),
    "GET /api/conversations/c-new": () => defaultJson({ conversation: { id: "c-new", title: "New conversation", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] }, messages: [], total_messages: 0, has_more: false, running: false, queue: [], artifacts: [], pending_approvals: [] }),
    "POST /api/templates": () => defaultJson({ template: { id: "t-new", name: "My Profile", prompt: "My Profile" } }),
  };

  async function fakeFetch(input, opts = {}) {
    const rawUrl = typeof input === "string" ? input : input.url;
    const u = new URL(rawUrl, "https://agy.local");
    const method = (opts.method || "GET").toUpperCase();
    const key = `${method} ${u.pathname}`;
    const keyWithSearch = `${method} ${u.pathname}${u.search}`;
    fetchCalls.push({ method, path: u.pathname, search: u.search, body: opts.body });

    if (routeMap.has(keyWithSearch)) return routeMap.get(keyWithSearch)(opts, u);
    if (routeMap.has(key)) return routeMap.get(key)(opts, u);
    if (baseRoutes[key]) return baseRoutes[key](opts, u);
    return defaultJson({ ok: true });
  }

  class FakeWebSocket {
    static OPEN = 1;
    constructor(wsUrl) {
      this.url = wsUrl;
      this.readyState = 1;
      this.sent = [];
      wsInstances.push(this);
      setTimeout(() => this.onopen && this.onopen({}), 0);
    }
    send(d) {
      this.sent.push(d);
    }
    close() {
      this.readyState = 3;
      this.onclose && this.onclose({});
    }
  }

  // Expose DOM & browser globals onto globalThis for vm.runInThisContext (preserves V8 coverage!)
  const prev = {};
  const assignGlobal = (k, v) => {
    prev[k] = Object.getOwnPropertyDescriptor(globalThis, k);
    Object.defineProperty(globalThis, k, { value: v, configurable: true, writable: true });
    if (k !== "window" && k !== "document" && k !== "location" && k !== "history" && k !== "Node" && k !== "NodeFilter" && k !== "HTMLElement") {
      try {
        Object.defineProperty(win, k, { value: v, configurable: true, writable: true });
      } catch {}
    }
  };

  const origSetInterval = globalThis.setInterval;
  const origSetTimeout = globalThis.setTimeout;
  const trackedSetInterval = (fn, ms, ...args) => {
    const id = origSetInterval(fn, Math.max(ms, 60_000), ...args);
    id.unref?.();
    intervals.push(id);
    return id;
  };
  const trackedSetTimeout = (fn, ms = 0, ...args) => {
    const id = origSetTimeout(fn, ms, ...args);
    if (ms >= 1000) id.unref?.();
    timeouts.push(id);
    return id;
  };

  // JSDOM element stubs missing in jsdom
  win.HTMLElement.prototype.scrollIntoView = function () {};
  if (!win.Element.prototype.closest) {
    win.Element.prototype.closest = function (sel) {
      let el = this;
      while (el && el.nodeType === 1) {
        if (el.matches(sel)) return el;
        el = el.parentElement;
      }
      return null;
    };
  }
  Object.defineProperty(doc, "visibilityState", { value: "visible", configurable: true });

  const fakeStorage = {
    _m: new Map(Object.entries(initialStorage || {})),
    get length() { return this._m.size; },
    key(i) { return Array.from(this._m.keys())[i] ?? null; },
    getItem(k) { return this._m.has(k) ? this._m.get(k) : null; },
    setItem(k, v) { this._m.set(k, String(v)); },
    removeItem(k) { this._m.delete(k); },
    clear() { this._m.clear(); },
  };

  const fakeNavigator = {
    clipboard: { writeText: async () => {} },
    serviceWorker: {
      register: async () => ({
        pushManager: {
          getSubscription: async () => null,
          subscribe: async () => ({ toJSON: () => ({ endpoint: "https://push.test/1", keys: { p256dh: "a", auth: "b" } }), unsubscribe: async () => true }),
        },
      }),
      ready: Promise.resolve({
        pushManager: {
          getSubscription: async () => (pushSubscribed ? { endpoint: "https://push.test/active" } : null),
          subscribe: async () => ({ toJSON: () => ({ endpoint: "https://push.test/1", keys: { p256dh: "a", auth: "b" } }), unsubscribe: async () => true }),
        },
      }),
    },
    credentials: {
      create: async () => ({ id: "cred1", rawId: new Uint8Array([1, 2]).buffer, type: "public-key", response: { clientDataJSON: new Uint8Array([3]).buffer, attestationObject: new Uint8Array([4]).buffer, getTransports: () => ["internal"] } }),
      get: async () => ({ id: "cred1", rawId: new Uint8Array([1, 2]).buffer, type: "public-key", response: { clientDataJSON: new Uint8Array([3]).buffer, authenticatorData: new Uint8Array([4]).buffer, signature: new Uint8Array([5]).buffer, userHandle: null } }),
    },
  };

  class FakeAudioContext {
    createOscillator() {
      return { type: "sine", frequency: { setValueAtTime() {} }, connect() {}, start() {}, stop() {} };
    }
    createGain() {
      return { gain: { setValueAtTime() {}, exponentialRampToValueAtTime() {} }, connect() {} };
    }
    get currentTime() { return 0; }
    get destination() { return {}; }
  }

  assignGlobal("window", win);
  assignGlobal("document", doc);
  assignGlobal("location", win.location);
  assignGlobal("history", win.history);
  assignGlobal("localStorage", fakeStorage);
  assignGlobal("sessionStorage", win.sessionStorage);
  assignGlobal("navigator", fakeNavigator);
  assignGlobal("fetch", fakeFetch);
  assignGlobal("WebSocket", FakeWebSocket);
  assignGlobal("Event", win.Event);
  assignGlobal("KeyboardEvent", win.KeyboardEvent);
  assignGlobal("MouseEvent", win.MouseEvent);
  assignGlobal("Node", win.Node);
  assignGlobal("NodeFilter", win.NodeFilter);
  assignGlobal("HTMLElement", win.HTMLElement);
  assignGlobal("FormData", win.FormData);
  assignGlobal("File", win.File);
  assignGlobal("Blob", win.Blob);
  assignGlobal("URL", win.URL);
  assignGlobal("CSS", { escape: (s) => String(s).replace(/[^a-zA-Z0-9_-]/g, "\\$&") });
  assignGlobal("AudioContext", FakeAudioContext);
  assignGlobal("Notification", Object.assign(function Notification() {}, { permission: "granted", requestPermission: async () => "granted" }));
  assignGlobal("PublicKeyCredential", function PublicKeyCredential() {});
  assignGlobal("PushManager", function PushManager() {});
  assignGlobal("confirm", () => true);
  assignGlobal("prompt", (...a) => (globalThis.__promptOverride ? globalThis.__promptOverride(...a) : "My Profile"));
  assignGlobal("alert", () => {});
  assignGlobal("setInterval", trackedSetInterval);
  assignGlobal("setTimeout", trackedSetTimeout);
  assignGlobal("requestAnimationFrame", (cb) => trackedSetTimeout(cb, 0));
  assignGlobal("cancelAnimationFrame", (id) => clearTimeout(id));
  assignGlobal("requestIdleCallback", (cb) => trackedSetTimeout(() => cb({ timeRemaining: () => 50 }), 0));
  assignGlobal("cancelIdleCallback", (id) => clearTimeout(id));
  assignGlobal("marked", { parse: (s) => `<p>${s}</p>` });
  assignGlobal("hljs", { highlightElement: () => {} });
  assignGlobal("mermaid", { initialize: () => {}, run: async () => {} });
  assignGlobal("Chart", class { constructor(canvas, config) { this.canvas = canvas; this.config = config; } destroy() {} });
  assignGlobal("Terminal", class {
    loadAddon() {}
    open() {}
    onData(cb) { this._onData = cb; }
    onResize(cb) { this._onResize = cb; }
    focus() {}
    write() {}
    dispose() {}
    cols = 80;
    rows = 24;
  });
  assignGlobal("FitAddon", { FitAddon: class { fit() {} } });

  for (const { absPath, code } of SCRIPT_FILES) {
    if (absPath.endsWith("purify.min.js")) {
      win.eval(code);
    } else {
      vm.runInThisContext(code, { filename: absPath });
    }
  }
  // Drive the real custom promptText / confirmDialog modals in legacy tests that
  // rely on auto-answering dialogs (or globalThis.__promptOverride). Pass
  // { autoDialogs: false } to interact with modals manually.
  if (autoDialogs && win.Agy) {
    const origPromptText = win.Agy.promptText;
    const origConfirmDialog = win.Agy.confirmDialog;
    if (typeof origPromptText === "function") {
      win.Agy.promptText = (title, defVal = "", dOpts = {}) => {
        const p = origPromptText(title, defVal, dOpts);
        const ans = globalThis.__promptOverride ? globalThis.__promptOverride(title, defVal) : "My Profile";
        const overlay = [...win.document.querySelectorAll(".modal-overlay")].pop();
        if (overlay) {
          if (ans === null) {
            overlay.querySelector(".dlg-cancel")?.click();
          } else {
            const inp = overlay.querySelector('input[type="text"]');
            if (inp) inp.value = String(ans);
            overlay.querySelector("form")?.dispatchEvent(new win.Event("submit", { bubbles: true, cancelable: true }));
          }
        }
        return p;
      };
    }
    if (typeof origConfirmDialog === "function") {
      win.Agy.confirmDialog = (msg, dOpts = {}) => {
        const p = origConfirmDialog(msg, dOpts);
        const overlay = [...win.document.querySelectorAll(".modal-overlay")].pop();
        if (overlay) overlay.querySelector(".dlg-ok")?.click();
        return p;
      };
    }
  }

  return {
    dom,
    window: win,
    document: doc,
    fetchCalls,
    wsInstances,
    setRoute(key, fn) {
      routeMap.set(key, fn);
    },
    async flush(n = 8) {
      await flush(n);
    },
    cleanup() {
      intervals.forEach((id) => clearInterval(id));
      timeouts.forEach((id) => clearTimeout(id));
      delete globalThis.Agy;
      try { delete win.Agy; } catch {}
      for (const [k, desc] of Object.entries(prev)) {
        if (desc) Object.defineProperty(globalThis, k, desc);
        else delete globalThis[k];
      }
      dom.window.close();
    },
  };
}
