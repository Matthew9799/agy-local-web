import { test } from "node:test";
import assert from "node:assert/strict";
import { mountApp } from "./helpers.mjs";

// ---------------------------------------------------------------------------
// Markdown rendering: tables, leaked tool_call blocks, inline formatting
// ---------------------------------------------------------------------------

const MD_CONV = {
  conversation: {
    id: "c1", title: "MD Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct",
    model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true,
    allow_outside_reads: true, review_file_edits: true, pinned: false, mcp_servers: [],
  },
  messages: [
    {
      id: "m-md", role: "assistant", status: "done", tools: [],
      content: [
        "Head | Value",
        "|:----|-----:|",
        "| a | b |",
        "",
        "",
        "<tool_call><function=run_command>",
        "<parameter=command_line>",
        "ls -la",
        "</tool_call>",
        "",
        "> quoted line",
        "- item one",
        "1. first",
        "***",
        "text with [link](https://example.test) and `code`",
      ].join("\n"),
    },
  ],
  total_messages: 1, has_more: false, oldest_id: "m-md", running: false, queue: [], artifacts: [], pending_approvals: [],
};

test("markdown tables, leaked tool_call, lists, quotes, inline formatting render correctly", async () => {
  const ctx = mountApp({
    initialCid: "c1",
    routes: { "GET /api/conversations/c1": () => ({ ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => MD_CONV, text: async () => JSON.stringify(MD_CONV) }) },
  });
  try {
    await ctx.flush(12);
    const box = ctx.document.getElementById("messages");
    // Table with alignment
    const table = box.querySelector(".md-table");
    assert.ok(table, "expected md-table");
    const ths = table.querySelectorAll("thead th");
    assert.equal(ths.length, 2);
    assert.ok(ths[0].getAttribute("style").includes("text-align:left"));
    assert.ok(ths[1].getAttribute("style").includes("text-align:right"));
    const tds = table.querySelectorAll("tbody td");
    assert.equal(tds.length, 2);
    // Leaked tool call card
    const leak = box.querySelector("details.leaked-tool-card");
    assert.ok(leak, "expected leaked-tool-card");
    assert.ok(leak.textContent.includes("run_command"));
    // Blockquote, list, hr
    assert.ok(box.querySelector("blockquote"));
    assert.ok(box.querySelector("ul li"));
    assert.ok(box.querySelector("ol li"));
    assert.ok(box.querySelector("hr"));
    // Inline link + code
    const a = box.querySelector('.md-body a[href="https://example.test"]');
    assert.ok(a, "expected inline link");
    assert.ok(box.querySelector(".md-body code"));
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// api() edge branches: 401 session expiry, non-JSON body, FormData headers
// ---------------------------------------------------------------------------

test("api handles 401 by showing login and non-JSON bodies as raw text", async () => {
  const ctx = mountApp({
    routes: {
      "POST /api/conversations/c1/chat": () => ({ ok: false, status: 401, headers: { get: () => "text/plain" }, json: async () => ({}), text: async () => "expired" }),
    },
  });
  try {
    await ctx.flush(12);
    // sendPrompt fetches chat directly; 401 -> showLogin
    const input = ctx.document.getElementById("prompt-input");
    input.value = "hello";
    ctx.document.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { bubbles: true, cancelable: true }));
    await ctx.flush(10);
    assert.ok(!ctx.document.getElementById("login-view").classList.contains("hidden"), "expected login view shown on 401");

    // Non-JSON success body -> api returns {raw} without crashing; used by /api/terminal/run
    ctx.setRoute("POST /api/terminal/run", () => ({ ok: true, status: 200, headers: { get: () => "text/plain" }, json: async () => { throw new Error("no json"); }, text: async () => "plain text result" }));
    ctx.document.getElementById("login-view").classList.add("hidden");
    ctx.document.getElementById("app-view").classList.remove("hidden");
    input.value = "!echo hi";
    ctx.document.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { bubbles: true, cancelable: true }));
    await ctx.flush(8);
    const out = ctx.document.querySelector(".slash-output-body");
    assert.ok(out, "expected shell output card");
    // api() fell back to {raw: text} (stdout undefined) -> "(no output)" without crashing
    assert.ok(out.textContent.includes("(no output)"), `expected raw fallback output, got: ${out.textContent}`);
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// Passkeys: register error toast, login error, delete passkey
// ---------------------------------------------------------------------------

test("passkey register/login/delete error and delete flows", async () => {
  const ctx = mountApp({
    routes: {
      "POST /api/auth/passkey/register/options": () => ({ ok: false, status: 500, headers: { get: () => "application/json" }, json: async () => ({ detail: "server exploded" }), text: async () => JSON.stringify({ detail: "server exploded" }) }),
    },
  });
  try {
    await ctx.flush(10);
    // Open security modal -> passkeys tab loads list
    ctx.setRoute("GET /api/security/passkeys", () => ({ ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => ({ passkeys: [] }), text: async () => JSON.stringify({ passkeys: [] }) }));
    ctx.document.getElementById("btn-security").click();
    await ctx.flush(10);
    // Register with failing options endpoint -> error toast (non-NotAllowedError)
    ctx.document.getElementById("btn-passkey-register").click();
    await ctx.flush(2);
    const pwInput = ctx.document.querySelector('.modal-overlay input[type="password"][autocomplete="current-password"]');
    if (pwInput) {
      pwInput.value = "test-pw";
      pwInput.closest("form").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    }
    await ctx.flush(8);
    assert.ok(ctx.document.querySelector(".toast")?.textContent.includes("Passkey error"), "expected passkey error toast");

    // With one passkey present, delete it
    ctx.setRoute("GET /api/security/passkeys", () => ({ ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => ({ passkeys: [{ id: "pk1", name: "iPhone", created_at: 1700000000, last_used_at: null }] }), text: async () => JSON.stringify({ passkeys: [{ id: "pk1", name: "iPhone", created_at: 1700000000, last_used_at: null }] }) }));
    let delCalled = false;
    ctx.setRoute("DELETE /api/security/passkeys/pk1", (opts) => { delCalled = true; return { ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => ({ ok: true }), text: async () => JSON.stringify({ ok: true }) }; });
    // reload list via modal reopen
    ctx.document.getElementById("btn-close-security").click();
    ctx.document.getElementById("btn-security").click();
    await ctx.flush(10);
    const delBtn = ctx.document.querySelector(".btn-del-pk");
    assert.ok(delBtn, "expected delete passkey button");
    delBtn.click();
    await ctx.flush(6);
    assert.ok(delCalled, "expected DELETE /api/security/passkeys/pk1");
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// refreshStatus: strata + GPU, offline + auth_error, fetch failure
// ---------------------------------------------------------------------------

test("refreshStatus handles strata/gpu, offline/auth_error, and failure", async () => {
  const ctx = mountApp();
  try {
    await ctx.flush(10);
    const primary = ctx.document.getElementById("status-primary");
    const secondary = ctx.document.getElementById("status-secondary");

    // strata + gpu
    const stStrata = { provider_type: "strata", provider_label: "Strata", desktop_reachable: true, loaded: true, model: "qwen", engine: "v3", host: "10.0.0.5", port: 1234, gpu: { name: "RTX 3090", used_mib: 12000, total_mib: 24000, temp_c: 66, util_pct: 40 }, models: ["qwen"] };
    ctx.setRoute("GET /api/status", () => ({ ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => stStrata, text: async () => JSON.stringify(stStrata) }));
    ctx.document.getElementById("btn-refresh-status").click();
    await ctx.flush(6);
    assert.ok(primary.textContent.includes("qwen"), `strata primary: ${primary.textContent}`);
    assert.ok(secondary.textContent.includes("RTX 3090"), `gpu secondary: ${secondary.textContent}`);

    // offline + auth_error (strata)
    const stAuth = { provider_type: "strata", provider_label: "Strata", desktop_reachable: false, auth_error: true, host: "10.0.0.5", port: 1234 };
    ctx.setRoute("GET /api/status", () => ({ ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => stAuth, text: async () => JSON.stringify(stAuth) }));
    ctx.document.getElementById("btn-refresh-status").click();
    await ctx.flush(6);
    assert.ok(primary.textContent.includes("Auth Error"), `auth error: ${primary.textContent}`);
    assert.ok(secondary.textContent.includes("10.0.0.5:1234"), secondary.textContent);

    // offline non-strata with base_url
    const stOff = { provider_type: "ollama", provider_label: "Ollama", desktop_reachable: false, base_url: "http://x:11434/v1" };
    ctx.setRoute("GET /api/status", () => ({ ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => stOff, text: async () => JSON.stringify(stOff) }));
    ctx.document.getElementById("btn-refresh-status").click();
    await ctx.flush(6);
    assert.ok(primary.textContent.includes("Offline"), primary.textContent);
    assert.ok(secondary.textContent.includes("http://x:11434/v1"), secondary.textContent);

    // fetch failure -> catch branch
    ctx.setRoute("GET /api/status", () => { throw new Error("status boom"); });
    ctx.document.getElementById("btn-refresh-status").click();
    await ctx.flush(6);
    assert.equal(primary.textContent, "Status unavailable");
    assert.equal(secondary.textContent, "status boom");
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// Templates: row click sets prompt, del button deletes
// ---------------------------------------------------------------------------

test("template row click fills prompt and delete removes template", async () => {
  const ctx = mountApp();
  try {
    await ctx.flush(10);
    ctx.document.getElementById("btn-templates").click();
    const rows = ctx.document.querySelectorAll("#templates-list .tpl-row");
    assert.ok(rows.length >= 1, "expected template rows");
    rows[0].click();
    assert.equal(ctx.document.getElementById("prompt-input").value, "Check health");

    let deletedId = null;
    ctx.setRoute("DELETE /api/templates/t1", (opts, u) => { deletedId = u.pathname; return { ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => ({ ok: true }), text: async () => "{}" }; });
    const delBtn = rows[0].querySelector(".del");
    assert.ok(delBtn, "expected del button on non-builtin template");
    delBtn.click();
    await ctx.flush(6);
    assert.equal(deletedId, "/api/templates/t1");
    assert.equal(ctx.document.querySelectorAll("#templates-list .tpl-row").length, 0);
  } finally { ctx.cleanup(); }
});

// ---------------------------------------------------------------------------
// MCP table: enable toggle (success + failure), delete, scan-dirs remove,
// loadMcpSettings error path
// ---------------------------------------------------------------------------

test("MCP table toggle, delete, scan-dir removal, and load error", async () => {
  const srv = { id: "audit", name: "Audit", enabled: false, transport: "stdio", command: "python3", args: [], description: "audit things", source: "manual" };
  const mcpData = { servers: [srv], scan_dirs: ["/etc/mcp", "/home/matt/mcp"] };
  const ctx = mountApp({
    routes: {
      "GET /api/mcp/servers": () => ({ ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => mcpData, text: async () => JSON.stringify(mcpData) }),
    },
  });
  try {
    await ctx.flush(10);
    ctx.document.getElementById("btn-security").click();
    await ctx.flush(30);
    // switch to mcp tab
    ctx.document.querySelector('.settings-tab[data-stab="mcp"]').click();
    await ctx.flush(20);
    const chk = ctx.document.querySelector("#mcp-table-body .mcp-enable-chk");
    assert.ok(chk, "expected mcp enable checkbox");

    // PATCH failure -> checkbox reverts + toast
    ctx.setRoute("PATCH /api/mcp/servers/audit", () => ({ ok: false, status: 500, headers: { get: () => "application/json" }, json: async () => ({ detail: "patch died" }), text: async () => '{"detail":"patch died"}' }));
    chk.checked = true;
    chk.dispatchEvent(new ctx.window.Event("change", { bubbles: true }));
    await ctx.flush(6);
    assert.equal(chk.checked, false, "checkbox should revert on failure");

    // PATCH success
    ctx.setRoute("PATCH /api/mcp/servers/audit", () => ({ ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => ({ servers: [{ ...srv, enabled: true }] }), text: async () => JSON.stringify({ servers: [{ ...srv, enabled: true }] }) }));
    chk.checked = true;
    chk.dispatchEvent(new ctx.window.Event("change", { bubbles: true }));
    await ctx.flush(6);
    assert.ok(ctx.document.querySelector("#mcp-enabled-badge").textContent.includes("1 enabled"));

    // Delete with confirm
    let delCalled = false;
    ctx.setRoute("DELETE /api/mcp/servers/audit", () => { delCalled = true; return { ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => ({ servers: [] }), text: async () => JSON.stringify({ servers: [] }) }; });
    ctx.document.querySelector("#mcp-table-body .btn-mcp-del").click();
    await ctx.flush(6);
    assert.ok(delCalled, "expected DELETE mcp server");

    // Scan-dir chip removal
    let putBody = null;
    ctx.setRoute("PUT /api/mcp/scan-dirs", (opts) => { putBody = opts.body; return { ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => ({ scan_dirs: ["/home/matt/mcp"] }), text: async () => JSON.stringify({ scan_dirs: ["/home/matt/mcp"] }) }; });
    const chipX = ctx.document.querySelector("#mcp-scan-dirs-list .mcp-dir-chip button");
    assert.ok(chipX, "expected scan dir chip");
    chipX.click();
    await ctx.flush(6);
    assert.ok(putBody, "expected PUT /api/mcp/scan-dirs");
    const dirsSent = JSON.parse(putBody).dirs;
    assert.ok(Array.isArray(dirsSent) && dirsSent.length === 1, `expected one remaining dir, got: ${putBody}`);

    // loadMcpSettings error path
    ctx.setRoute("GET /api/mcp/servers", () => ({ ok: false, status: 500, headers: { get: () => "application/json" }, json: async () => ({ detail: "mcp list dead" }), text: async () => '{"detail":"mcp list dead"}' }));
    ctx.document.getElementById("btn-mcp-scan").click();
    await ctx.flush(8);
    assert.ok([...ctx.document.querySelectorAll(".toast")].some((t) => t.textContent.includes("mcp list dead")), "expected error toast");
  } finally { ctx.cleanup(); }
});
