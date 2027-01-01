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

test("engines: vLLM preset appears in #conn-type and applies hints", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const doc = ctx.document;
    const sel = doc.getElementById("conn-type");
    assert.ok([...sel.options].some((o) => o.value === "vllm"), "missing vllm option");
    ctx.window.Agy.applyConnectionTypeUI("vllm", false);
    assert.match(doc.getElementById("conn-base-url").placeholder, /:8000\/v1/);
    assert.match(doc.getElementById("conn-base-url-hint").textContent, /VLLM_SERVER_DEV_MODE/);
  } finally {
    ctx.cleanup();
  }
});

test("engines: status displays sleeping, standby, auth error, and context/VRAM telemetry", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const doc = ctx.document;

    ctx.setRoute("GET /api/status", () =>
      okJson({
        provider_type: "ollama",
        provider_label: "Ollama",
        desktop_reachable: true,
        loaded: true,
        sleeping: false,
        model: "qwen3:8b",
        engine_mode: "native",
        host: "127.0.0.1",
        context_native: 32768,
        vram_used_mib: 5120,
      })
    );
    await ctx.window.Agy.refreshStatus({ force: true });
    assert.equal(doc.getElementById("provider-badge").textContent, "Ollama");
    assert.match(doc.getElementById("status-primary").textContent, /qwen3:8b · Ready/);
    assert.match(doc.getElementById("status-secondary").textContent, /32k ctx/);
    assert.match(doc.getElementById("status-secondary").textContent, /5120 MiB VRAM/);
    assert.equal(ctx.window.Agy.state.contextNative, 32768);

    ctx.setRoute("GET /api/status", () =>
      okJson({
        provider_type: "llama_cpp",
        provider_label: "llama.cpp (llama-server)",
        desktop_reachable: true,
        loaded: false,
        sleeping: true,
        model: "muse-glimmer-1.5",
        engine_mode: "single",
        host: "192.168.2.128",
        context_native: 256256,
      })
    );
    await ctx.window.Agy.refreshStatus({ force: true });
    assert.match(doc.getElementById("status-primary").textContent, /Sleeping/);
    assert.ok(doc.getElementById("status-dot").classList.contains("standby"));

    ctx.setRoute("GET /api/status", () =>
      okJson({
        provider_type: "llama_cpp",
        provider_label: "llama.cpp (llama-server)",
        desktop_reachable: false,
        auth_error: true,
        error: "llama-server rejected the API key (HTTP 401)",
      })
    );
    await ctx.window.Agy.refreshStatus({ force: true });
    assert.match(doc.getElementById("status-primary").textContent, /Auth Error/);
    assert.match(doc.getElementById("status-secondary").textContent, /rejected the API key/);
  } finally {
    ctx.cleanup();
  }
});

test("engines: /unload renders backend unsupported note instead of hardcoded Strata message", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const doc = ctx.document;
    ctx.setRoute("POST /api/strata/unload", () =>
      okJson({ ok: true, unsupported: true, note: "Single-model llama-server stays resident." })
    );
    ctx.setRoute("GET /api/status", () =>
      okJson({ provider_type: "llama_cpp", desktop_reachable: true, loaded: true, model: "m1" })
    );
    await ctx.window.Agy.handleSlashCommand("/unload");
    const lastText = doc.getElementById("messages").lastElementChild.textContent;
    assert.match(lastText, /stays resident/);
    assert.doesNotMatch(lastText, /Strata model unloaded/);
  } finally {
    ctx.cleanup();
  }
});

test("context pill: falls back to tokens_used/context_size and state.contextNative", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const doc = ctx.document;
    ctx.window.Agy.state.contextNative = 65536;
    ctx.window.Agy.resetContextPillState("c1");
    assert.equal(doc.getElementById("context-label").textContent, "0 / 64k (0%)");
    ctx.window.Agy.renderContextPill({ tokens_used: 16384, context_size: 65536, source: "engine" });
    assert.match(doc.getElementById("context-label").textContent, /16\.4k \/ 64k/);
  } finally {
    ctx.cleanup();
  }
});

test("engines: sidebar shows idle-unload for all local engines and proxy only for strata", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const doc = ctx.document;
    for (const ptype of ["ollama", "llama_cpp", "lm_studio", "vllm"]) {
      ctx.window.Agy.applyProviderChrome(ptype, ptype);
      assert.ok(doc.getElementById("proxy-select-wrap").classList.contains("hidden"), `proxy hidden for ${ptype}`);
      assert.ok(!doc.getElementById("idle-unload-wrap").classList.contains("hidden"), `idle-unload visible for ${ptype}`);
      assert.ok(!doc.getElementById("strata-controls-row").classList.contains("hidden"), `row visible for ${ptype}`);
    }
    ctx.window.Agy.applyProviderChrome("strata", "Strata");
    assert.ok(!doc.getElementById("proxy-select-wrap").classList.contains("hidden"));
    assert.ok(!doc.getElementById("idle-unload-wrap").classList.contains("hidden"));
    assert.ok(!doc.getElementById("strata-controls-row").classList.contains("hidden"));
    for (const ptype of ["gemini", "openai_compat"]) {
      ctx.window.Agy.applyProviderChrome(ptype, ptype);
      assert.ok(doc.getElementById("proxy-select-wrap").classList.contains("hidden"), `proxy hidden for ${ptype}`);
      assert.ok(doc.getElementById("idle-unload-wrap").classList.contains("hidden"), `idle-unload hidden for ${ptype}`);
      assert.ok(doc.getElementById("strata-controls-row").classList.contains("hidden"), `row hidden for ${ptype}`);
    }
  } finally {
    ctx.cleanup();
  }
});

test("context pill: syncs context_native and engine KV/VRAM telemetry even when used is 0", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const doc = ctx.document;
    ctx.window.Agy.resetContextPillState("c1");
    ctx.window.Agy.renderContextPill({
      prompt_tokens: 0,
      context_native: 32768,
      kv_cache_usage_pct: 42.5,
      vram_used_mib: 6144,
      source: "none",
    });
    assert.equal(doc.getElementById("context-label").textContent, "0 / 32k (0%)");
    assert.match(doc.getElementById("usage-kv-label").textContent, /Engine KV: 42\.5%/);
    assert.match(doc.getElementById("usage-kv-label").textContent, /6144 MiB VRAM/);
    ctx.window.Agy.renderContextPill({
      prompt_tokens: 8192,
      cache_n: 4096,
      context_native: 32768,
      kv_cache_usage_pct: 42.5,
      vram_used_mib: 6144,
      source: "engine",
    });
    assert.match(doc.getElementById("usage-kv-label").textContent, /50% KV cache/);
    assert.match(doc.getElementById("usage-kv-label").textContent, /Engine KV: 42\.5%/);
    assert.match(doc.getElementById("usage-kv-label").textContent, /6144 MiB VRAM/);
  } finally {
    ctx.cleanup();
  }
});

test("model sheet: renders >10 models with Loaded badges and refreshes status on pick", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const doc = ctx.document;
    const statusUrls = [];
    ctx.setRoute("GET /api/status", (_opts, u) => {
      statusUrls.push(u.pathname + u.search);
      return okJson({
        provider_type: "ollama",
        provider_label: "Ollama",
        desktop_reachable: true,
        loaded: true,
        model: "m1",
        models: Array.from({ length: 15 }, (_, i) => `m${i + 1}`),
        loaded_models: ["m12"],
        context_native: 32768,
        reasoning_levels: ["none", "low", "medium", "high"],
      });
    });
    await ctx.window.Agy.refreshStatus({ force: true });
    ctx.window.Agy.renderModelSheetList();
    const rows = [...doc.querySelectorAll("#model-sheet-list .ms-row")];
    const localRows = rows.filter((r) => /^m\d+/.test(r.querySelector(".ms-row-name")?.textContent?.trim() || ""));
    assert.equal(localRows.length, 15, `expected all 15 local models rendered, got ${localRows.length}`);
    const m12Row = rows.find((r) => r.textContent.includes("m12"));
    assert.ok(m12Row && m12Row.textContent.includes("Loaded"), "expected Loaded badge on m12");
    statusUrls.length = 0;
    ctx.setRoute("PATCH /api/conversations/c1", () =>
      okJson({ conversation: { id: "c1", backend: "primary", model: "m12" } })
    );
    ctx.setRoute("GET /api/conversations/c1/context", () =>
      okJson({ prompt_tokens: 0, context_native: 32768, source: "none" })
    );
    m12Row.click();
    await ctx.flush(12);
    assert.ok(
      statusUrls.some((u) => u.includes("force=1") && u.includes("model=m12")),
      `expected refreshStatus with model=m12, got: ${JSON.stringify(statusUrls)}`
    );
  } finally {
    ctx.cleanup();
  }
});

test("settings: populates #conn-model-datalist on open and save with force refresh", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const doc = ctx.document;
    const statusUrls = [];
    ctx.setRoute("GET /api/status", (_opts, u) => {
      statusUrls.push(u.pathname + u.search);
      return okJson({ provider_type: "ollama", desktop_reachable: true, loaded: true, model: "llama3:8b", models: ["llama3:8b", "qwen3:8b"] });
    });
    ctx.setRoute("GET /api/settings/connection", () =>
      okJson({ connection: { type: "ollama", base_url: "http://127.0.0.1:11434/v1", model: "auto", has_api_key: false }, presets: {} })
    );
    ctx.setRoute("PUT /api/settings/connection", () =>
      okJson({
        ok: true,
        connection: { type: "ollama", label: "Ollama", base_url: "http://127.0.0.1:11434/v1", model: "auto", has_api_key: false },
        models: { ok: true, models: ["saved-model-a", "saved-model-b"] },
      })
    );
    await ctx.window.Agy.refreshStatus({ force: true });
    doc.getElementById("conn-model-datalist").innerHTML = "";
    await ctx.window.Agy.openSecurityModal("conn");
    await ctx.flush(8);
    assert.deepEqual(
      [...doc.getElementById("conn-model-datalist").options].map((o) => o.value),
      ["llama3:8b", "qwen3:8b"]
    );
    statusUrls.length = 0;
    doc.getElementById("btn-conn-save").click();
    await ctx.flush(12);
    assert.deepEqual(
      [...doc.getElementById("conn-model-datalist").options].map((o) => o.value),
      ["saved-model-a", "saved-model-b"]
    );
    assert.ok(statusUrls.some((u) => u.includes("force=1")), `expected force=1 status refresh, got ${JSON.stringify(statusUrls)}`);
  } finally {
    ctx.cleanup();
  }
});

test("engines: DB-restored reasoning levels survive an idle/unloaded poll", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const doc = ctx.document;
    // Live probe first: native caps with xhigh.
    ctx.setRoute("GET /api/status", () =>
      okJson({
        provider_type: "llama_cpp",
        provider_label: "llama.cpp",
        desktop_reachable: true,
        loaded: true,
        model: "muse-glimmer-1.5",
        reasoning_levels: ["off", "low", "xhigh"],
        default_reasoning_level: "low",
        reasoning_caps_source: "live",
      })
    );
    await ctx.window.Agy.refreshStatus({ force: true });
    assert.deepEqual(ctx.window.Agy.state.reasoningLevels, ["off", "low", "xhigh"]);
    assert.equal(ctx.window.Agy.state.defaultReasoningLevel, "low");
    assert.equal(ctx.window.Agy.state.reasoningCapsSource, "live");

    // Idle poll: server sleeping, levels restored from DB (no heuristic default).
    ctx.setRoute("GET /api/status", () =>
      okJson({
        provider_type: "llama_cpp",
        provider_label: "llama.cpp",
        desktop_reachable: true,
        loaded: false,
        sleeping: true,
        model: "muse-glimmer-1.5",
        reasoning_levels: ["off", "low", "xhigh"],
        default_reasoning_level: "low",
        reasoning_caps_source: "db",
      })
    );
    await ctx.window.Agy.refreshStatus({ force: true });
    assert.deepEqual(ctx.window.Agy.state.reasoningLevels, ["off", "low", "xhigh"]);
    assert.equal(ctx.window.Agy.state.defaultReasoningLevel, "low");
    assert.equal(ctx.window.Agy.state.reasoningCapsSource, "db");

    // A live empty response (no stored snapshot) still clears the list.
    ctx.setRoute("GET /api/status", () =>
      okJson({
        provider_type: "llama_cpp",
        provider_label: "llama.cpp",
        desktop_reachable: true,
        loaded: false,
        sleeping: true,
        model: "muse-glimmer-1.5",
        reasoning_levels: [],
        default_reasoning_level: "",
        reasoning_caps_source: "live",
      })
    );
    await ctx.window.Agy.refreshStatus({ force: true });
    assert.deepEqual(ctx.window.Agy.state.reasoningLevels, []);
    assert.equal(ctx.window.Agy.state.defaultReasoningLevel, "");
    void doc;
  } finally {
    ctx.cleanup();
  }
});
