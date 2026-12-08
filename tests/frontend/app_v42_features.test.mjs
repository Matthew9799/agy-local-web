import test from "node:test";
import assert from "node:assert/strict";
import { mountApp, sseBody } from "./helpers.mjs";

const okJson = (obj, status = 200) => ({
  ok: status >= 200 && status < 300,
  status,
  headers: { get: () => "application/json" },
  json: async () => obj,
  text: async () => JSON.stringify(obj),
});

test("v4.2: Automations tab renders grouped schedules and run history", async () => {
  const ctx = mountApp({
    authed: true,
    routes: {
      "GET /api/automations": () =>
        okJson({
          summary: { total_schedules: 1, enabled_schedules: 1, total_runs: 2, running_runs: 0 },
          schedules: [
            {
              id: "s1",
              name: "Daily Backup Check",
              cron_expr: "0 2 * * *",
              enabled: true,
              run_count: 2,
              runs: [
                { id: "r2", schedule_id: "s1", conversation_id: "c99", status: "done", started_at: 1700000100, finished_at: 1700000110, summary: "Backups healthy" },
              ],
            },
          ],
          runs: [],
        }),
    },
  });
  try {
    await ctx.flush(10);
    const doc = ctx.document;
    doc.getElementById("btn-terminal").click();
    doc.querySelector('.tab-btn[data-tab="automations"]').click();
    await ctx.flush(10);
    assert.ok(!doc.getElementById("tab-automations").classList.contains("hidden"));
    assert.match(doc.getElementById("automations-summary").textContent, /1 automations/);
    assert.match(doc.getElementById("automations-body").textContent, /Daily Backup Check/);
    assert.match(doc.getElementById("automations-body").textContent, /Backups healthy/);
  } finally {
    ctx.cleanup();
  }
});

test("v4.2: Floating pill appears when side panel is maximized and returns to chat", async () => {
  const ctx = mountApp({ authed: true });
  try {
    await ctx.flush(10);
    const doc = ctx.document;
    const drawer = doc.getElementById("tools-drawer");
    const pill = doc.getElementById("floating-agent-pill");
    doc.getElementById("btn-terminal").click();
    assert.ok(pill.classList.contains("hidden"));

    doc.getElementById("btn-drawer-maximize").click();
    assert.ok(drawer.classList.contains("is-maximized"));
    assert.ok(!pill.classList.contains("hidden"));

    doc.getElementById("btn-pill-return-chat").click();
    assert.ok(!drawer.classList.contains("is-maximized"));
    assert.ok(pill.classList.contains("hidden"));
  } finally {
    ctx.cleanup();
  }
});

test("v4.2: Large file preview shows chunk bar and loads next chunk", async () => {
  let reads = 0;
  const ctx = mountApp({
    authed: true,
    routes: {
      "GET /api/files": () =>
        okJson({ path: "/workspace", parent: "/", entries: [{ name: "huge.log", path: "/workspace/huge.log", is_dir: false, size: 2_500_000 }] }),
      "GET /api/files/read": (_opts, u) => {
        reads += 1;
        if (u.search.includes("offset_line=401")) {
          return okJson({
            path: "/workspace/huge.log",
            size: 2_500_000,
            binary: false,
            truncated: false,
            content: "LINE-401\nLINE-800\n",
            offset_line: 401,
            end_line: 800,
            total_lines: 800,
            is_chunked: true,
            has_more: false,
          });
        }
        return okJson({
          path: "/workspace/huge.log",
          size: 2_500_000,
          binary: false,
          truncated: true,
          content: "LINE-1\nLINE-400\n",
          offset_line: 1,
          end_line: 400,
          total_lines: 800,
          is_chunked: true,
          has_more: true,
        });
      },
    },
  });
  try {
    await ctx.flush(10);
    const doc = ctx.document;
    doc.getElementById("btn-terminal").click();
    doc.querySelector('.tab-btn[data-tab="files"]').click();
    await ctx.flush(10);
    doc.querySelector("#files-list > *").click();
    await ctx.flush(10);
    assert.ok(!doc.getElementById("file-chunk-bar").classList.contains("hidden"));
    assert.match(doc.getElementById("file-chunk-info").textContent, /1–400 of 800/);

    doc.getElementById("btn-file-load-more").click();
    await ctx.flush(10);
    assert.equal(reads, 2);
    assert.match(doc.getElementById("preview-content").textContent, /LINE-401/);
    assert.ok(doc.getElementById("btn-file-load-more").classList.contains("hidden"));
  } finally {
    ctx.cleanup();
  }
});

test("v4.2: Drag-and-drop conversation attaches context chip and sends context_conversation_ids", async () => {
  let sentBody = null;
  const ctx = mountApp({
    authed: true,
    routes: {
      "GET /api/conversations": () =>
        okJson({
          conversations: [
            { id: "c1", title: "Current Chat", workspace: "/workspace", backend: "strata", persona_id: "default", message_count: 0 },
            { id: "c2", title: "Previous Research", workspace: "/workspace", backend: "strata", persona_id: "default", message_count: 4 },
          ],
        }),
      "POST /api/conversations/c1/chat": (opts) => {
        sentBody = JSON.parse(opts.body);
        return sseBody([{ event: "done", data: { message_id: "m1", content: "OK" } }]);
      },
    },
  });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    const dropZone = doc.getElementById("chat-drop-zone");
    const dropEv = new ctx.window.Event("drop", { bubbles: true, cancelable: true });
    dropEv.dataTransfer = {
      getData: (t) => (t === "application/x-agy-conv" ? JSON.stringify({ id: "c2", title: "Previous Research" }) : ""),
      files: [],
    };
    dropZone.dispatchEvent(dropEv);
    await ctx.flush(6);
    const chip = doc.querySelector('.attach-chip.conv-ctx-chip[data-conv-context-id="c2"]');
    assert.ok(chip, "expected dropped conversation context chip");
    assert.match(chip.textContent, /Previous Research/);

    doc.getElementById("prompt-input").value = "Continue this work";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { bubbles: true, cancelable: true }));
    await ctx.flush(12);
    assert.ok(sentBody, "expected chat POST");
    assert.deepEqual(sentBody.context_conversation_ids, ["c2"]);
  } finally {
    ctx.cleanup();
  }
});

test("v4.2: Settings General loads Auto Resume toggle and Shared Skills CRUD", async () => {
  let autoResumeVal = true;
  const skillList = [];
  const ctx = mountApp({
    authed: true,
    routes: {
      "GET /api/settings/auto-resume": () => okJson({ enabled: autoResumeVal }),
      "PATCH /api/settings/auto-resume": (opts) => {
        autoResumeVal = JSON.parse(opts.body).enabled;
        return okJson({ ok: true, enabled: autoResumeVal });
      },
      "GET /api/skills": () => okJson({ directory: "/data/shared_skills", skills: skillList }),
      "POST /api/skills": (opts) => {
        const b = JSON.parse(opts.body);
        const item = { name: b.name, description: b.description, content: b.content, enabled: true, path: `/data/shared_skills/${b.name}/SKILL.md` };
        skillList.push(item);
        return okJson({ skill: item });
      },
    },
  });
  try {
    await ctx.flush(10);
    const doc = ctx.document;
    doc.getElementById("btn-security").click();
    doc.querySelector('.settings-tab[data-stab="general"]').click();
    await ctx.flush(10);

    const toggle = doc.getElementById("toggle-auto-resume");
    assert.equal(toggle.checked, true);
    toggle.checked = false;
    toggle.dispatchEvent(new ctx.window.Event("change", { bubbles: true }));
    await ctx.flush(6);
    assert.equal(autoResumeVal, false);

    doc.getElementById("skill-name").value = "deploy-checks";
    doc.getElementById("skill-desc").value = "Verify health after deploy";
    doc.getElementById("skill-content").value = "Always curl /api/health";
    doc.getElementById("skill-form").dispatchEvent(new ctx.window.Event("submit", { bubbles: true, cancelable: true }));
    await ctx.flush(10);
    assert.match(doc.getElementById("shared-skills-list").textContent, /deploy-checks/);
  } finally {
    ctx.cleanup();
  }
});


test("v4.2.1: Premium composer hides bottom meta bar, shows brand icon + reasoning level, and opens Model/Usage sheets", async () => {
  let patchedReasoning = null;
  const ctx = mountApp({
    authed: true,
    routes: {
      "GET /api/status": () => okJson({ desktop_reachable: true, loaded: true, model: "Qwen3.5-27B", provider_type: "strata", provider_label: "Strata", gemini_configured: true }),
      "PATCH /api/conversations/c1": (opts) => {
        const body = JSON.parse(opts.body);
        patchedReasoning = body.reasoning_level || patchedReasoning;
        return okJson({ conversation: { id: "c1", title: "First Chat", workspace: "/workspace", backend: "primary", reasoning_level: patchedReasoning || "medium" } });
      },
    },
  });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    // No .composer-meta row under the chat anymore
    assert.equal(doc.querySelector(".composer-meta"), null);
    // Brand icon resolves to Qwen SVG
    assert.match(doc.getElementById("composer-model-icon").getAttribute("src"), /\/static\/models\/qwen\.svg$/);
    assert.match(doc.getElementById("composer-model-name").textContent, /Qwen3\.5-27B/);

    // Open model sheet and switch reasoning level to High
    doc.getElementById("btn-model-picker").click();
    await ctx.flush(6);
    assert.ok(!doc.getElementById("model-sheet-modal").classList.contains("hidden"));
    doc.querySelector('.reasoning-opt[data-reasoning="high"]').click();
    await ctx.flush(8);
    assert.equal(patchedReasoning, "high");
    assert.equal(doc.getElementById("composer-reasoning-label").textContent, "High");

    // Navigate to Usage sheet & back
    doc.getElementById("btn-open-usage-view").click();
    await ctx.flush(4);
    assert.ok(!doc.getElementById("model-sheet-usage").classList.contains("hidden"));
    assert.ok(doc.getElementById("model-sheet-main").classList.contains("hidden"));

    doc.getElementById("btn-usage-back").click();
    await ctx.flush(4);
    assert.ok(!doc.getElementById("model-sheet-main").classList.contains("hidden"));
    doc.getElementById("btn-close-model-sheet").click();
    assert.ok(doc.getElementById("model-sheet-modal").classList.contains("hidden"));
  } finally {
    ctx.cleanup();
  }
});


test("v4.2.2: Dynamic reasoning levels from /api/status, robust regex brand mapping, and no topbar wake/load/unload", async () => {
  let patchedReasoning = null;
  const ctx = mountApp({
    authed: true,
    routes: {
      "GET /api/status": () =>
        okJson({
          desktop_reachable: true,
          loaded: true,
          model: "unsloth/qwen4-35b-a3b-ud-q4_k_xl.gguf",
          provider_type: "strata",
          provider_label: "Strata",
          reasoning_levels: ["off", "low", "high", "xhigh"],
          default_reasoning_level: "high",
          gemini_configured: true,
        }),
      "PATCH /api/conversations/c1": (opts) => {
        const body = JSON.parse(opts.body);
        patchedReasoning = body.reasoning_level || patchedReasoning;
        return okJson({ conversation: { id: "c1", title: "First Chat", workspace: "/workspace", backend: "primary", reasoning_level: patchedReasoning } });
      },
    },
  });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    // Topbar wake/load/unload buttons are removed
    assert.equal(doc.getElementById("btn-wake"), null);
    assert.equal(doc.getElementById("btn-load"), null);
    assert.equal(doc.getElementById("btn-unload"), null);

    // Qwen4 GGUF maps cleanly to qwen.svg
    assert.match(doc.getElementById("composer-model-icon").getAttribute("src"), /\/static\/models\/qwen\.svg$/);
    // Unsupported 'medium' snaps to probed default 'high'
    assert.equal(doc.getElementById("composer-reasoning-label").textContent, "High");

    // Dynamic reasoning segment renders exact probed options: Off | Low | High | X-High
    doc.getElementById("btn-model-picker").click();
    await ctx.flush(6);
    const opts = [...doc.querySelectorAll("#model-sheet-reasoning-seg .reasoning-opt")].map((b) => b.dataset.reasoning);
    assert.deepEqual(opts, ["off", "low", "high", "xhigh"]);

    doc.querySelector('.reasoning-opt[data-reasoning="xhigh"]').click();
    await ctx.flush(8);
    assert.equal(patchedReasoning, "xhigh");
    assert.equal(doc.getElementById("composer-reasoning-label").textContent, "X-High");
  } finally {
    ctx.cleanup();
  }
});


test("v4.2.3: Assistant footer hides token speed/cache usage pill and work expansion shows file-type SVG icons + descriptive verbs", async () => {
  const ctx = mountApp({
    authed: true,
    routes: {
      "GET /api/conversations/c1": () =>
        okJson({
          conversation: { id: "c1", title: "Work Audit", workspace: "/workspace", backend: "strata", persona_id: "default" },
          messages: [
            { id: "u1", role: "user", content: "Inspect files", status: "done" },
            {
              id: "a1",
              role: "assistant",
              content: "Done inspecting.",
              status: "done",
              usage: { prompt_tokens: 12000, completion_tokens: 340, predicted_per_second: 118.4, cache_n: 10000 },
              tools: [
                { id: "t1", name: "read_file", status: "done", args: { Path: "/app/strata.py", StartLine: 1, EndLine: 120 } },
                { id: "t2", name: "edit_file", status: "done", args: { Path: "/app/static/index.html" } },
                { id: "t3", name: "view_file", status: "done", args: { Path: "/app/static/styles.css", StartLine: 640, EndLine: 675 } },
                { id: "t4", name: "run_command", status: "done", args: { toolSummary: "inspect live Strata status" } },
                { id: "t5", name: "search_web", status: "done", args: { query: "qwen4 reasoning_effort" } },
              ],
            },
          ],
          has_more: false,
          total: 2,
        }),
    },
  });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    // Token speed / cache usage bar is removed from assistant footer
    assert.equal(doc.querySelector(".msg-footer .usage-pill"), null);

    // Rich filetype SVG icons + plain-English verbs in work expansion
    const rows = [...doc.querySelectorAll(".agy-act-row")];
    assert.equal(rows.length, 5);
    assert.ok(rows[0].querySelector(".ft-py"), "expected Python filetype SVG");
    assert.match(rows[0].textContent, /Analyzed.*strata\.py.*#L1-120/s);
    assert.ok(rows[1].querySelector(".ft-html"), "expected HTML filetype SVG");
    assert.match(rows[1].textContent, /Edited.*index\.html/s);
    assert.ok(rows[2].querySelector(".ft-css"), "expected CSS filetype SVG");
    assert.match(rows[2].textContent, /Analyzed.*styles\.css.*#L640-675/s);
    assert.match(rows[3].textContent, /Ran.*inspect live Strata status/s);
    assert.match(rows[4].textContent, /Searched web.*qwen4 reasoning_effort/s);
  } finally {
    ctx.cleanup();
  }
});


test("v4.2.6: Uploaded PDF/Office/Code files render as color-coded cards in composer and chat, and open File Viewer modal", async () => {
  const ctx = mountApp({
    authed: true,
    routes: {
      "GET /api/conversations/c1": () =>
        okJson({
          conversation: { id: "c1", title: "Estimate Review", workspace: "/workspace", backend: "strata", persona_id: "default" },
          messages: [
            {
              id: "u1",
              role: "user",
              content: "Review\n\n[Attached file: Estimate_1284.pdf (/data/uploads/a1b2c3d4_Estimate_1284.pdf)]\n```\nEstimate #1284\n```",
              status: "done",
            },
            { id: "a1", role: "assistant", content: "Looks good.", status: "done" },
          ],
          has_more: false,
          total: 2,
        }),
      "GET /api/uploads/a1b2c3d4_Estimate_1284.pdf/preview": () =>
        okJson({
          name: "Estimate_1284.pdf",
          stored_name: "a1b2c3d4_Estimate_1284.pdf",
          ext: "pdf",
          size: 42000,
          is_pdf: true,
          is_image: false,
          url: "/api/uploads/a1b2c3d4_Estimate_1284.pdf",
          content: "Estimate #1284",
        }),
    },
  });
  try {
    await ctx.flush(12);
    const doc = ctx.document;
    // User bubble shows only clean 'Review' text, while PDF renders as a clickable card above it
    const bubble = doc.querySelector(".msg-bubble.user");
    assert.equal(bubble.textContent.trim(), "Review");
    const card = doc.querySelector(".chat-upload-card");
    assert.ok(card, "expected clickable .chat-upload-card above user bubble");
    assert.ok(card.querySelector(".upload-badge.ub-pdf"), "expected red PDF badge");
    assert.match(card.textContent, /Estimate_1284\.pdf/);

    // Clicking the card opens the File Viewer modal with PDF iframe
    card.click();
    await ctx.flush(10);
    assert.ok(!doc.getElementById("upload-viewer-modal").classList.contains("hidden"));
    assert.ok(doc.querySelector("#uv-body iframe.uv-pdf-frame"), "expected native PDF iframe in viewer modal");
    doc.getElementById("btn-close-upload-viewer").click();
    assert.ok(doc.getElementById("upload-viewer-modal").classList.contains("hidden"));
  } finally {
    ctx.cleanup();
  }
});

test("v5.0: run_command & all tool types render hardcoded verbs, representative filetype icons, and fallbacks", async () => {
  const ctx = mountApp({
    authed: true,
    routes: {
      "GET /api/conversations/c1": () =>
        okJson({
          conversation: { id: "c1", title: "Shell Ops", workspace: "/workspace", backend: "strata", persona_id: "default" },
          messages: [
            { id: "u1", role: "user", content: "Inspect everything", status: "done" },
            {
              id: "a1",
              role: "assistant",
              content: "Done.",
              status: "done",
              tools: [
                { id: "s1", name: "run_command", status: "done", args: { CommandLine: "git status" } },
                { id: "s2", name: "run_command", status: "done", args: { CommandLine: "cargo test --locked" } },
                { id: "s3", name: "run_command", status: "done", args: { CommandLine: "docker compose up -d --build" } },
                { id: "s4", name: "run_command", status: "done", args: { CommandLine: "cat /app/main.py" } },
                { id: "s5", name: "run_command", status: "done", args: { CommandLine: "pytest tests/test_unit.py" } },
                { id: "s6", name: "list_dir", status: "done", args: { DirectoryPath: "/workspace/src" } },
                { id: "s7", name: "grep_search", status: "done", args: { Query: "LiveTurn", SearchPath: "/workspace/src/agent.rs" } },
                { id: "s8", name: "command_status", status: "done", args: { CommandId: "cmd_42" } },
                { id: "s9", name: "mcp_custom__sync_records", status: "done", args: { target: "billing" } },
              ],
            },
          ],
          has_more: false,
          total: 2,
        }),
    },
  });
  try {
    await ctx.flush(15);
    const doc = ctx.document;
    const rows = [...doc.querySelectorAll(".agy-act-row")];
    assert.equal(rows.length, 9);

    assert.match(rows[0].textContent, /Checked Git status.*working tree/s);
    assert.ok(rows[0].querySelector(".agy-ic-git-branch"), "expected git branch SVG");

    assert.match(rows[1].textContent, /Ran Rust tests.*cargo test/s);
    assert.ok(rows[1].querySelector(".ft-code"), "expected Rust filetype SVG");

    assert.match(rows[2].textContent, /Deployed Docker.*containers/s);
    assert.ok(rows[2].querySelector(".ft-docker"), "expected Docker filetype SVG");

    assert.match(rows[3].textContent, /Inspected file.*main\.py/s);
    assert.ok(rows[3].querySelector(".ft-py"), "expected Python filetype SVG from shell file target");

    assert.match(rows[4].textContent, /Ran Python tests.*test_unit\.py/s);
    assert.ok(rows[4].querySelector(".ft-py"), "expected Python filetype SVG for pytest");

    assert.match(rows[5].textContent, /Listed.*src/s);
    assert.ok(rows[5].querySelector(".agy-ic-folder"), "expected folder icon for list_dir");

    assert.match(rows[6].textContent, /Searched.*"LiveTurn" in agent\.rs/s);
    assert.ok(rows[6].querySelector(".ft-code"), "expected Rust filetype icon for grep_search on .rs file");

    assert.match(rows[7].textContent, /Checked command.*cmd_42/s);
    assert.ok(rows[7].querySelector(".agy-ic-activity"), "expected activity icon for command_status");

    assert.match(rows[8].textContent, /Sync records.*billing/s);
    assert.ok(rows[8].querySelector(".agy-ic-bolt"), "expected fallback bolt SVG for unrecognized MCP tool");
  } finally {
    ctx.cleanup();
  }
});
