/**
 * Frontend tests for the deterministic workflow feature:
 * - Workflow builder modal (open, rows, launch POST payload)
 * - Topbar chip + list panel rendering (statuses, step rows, actions)
 * - workflow_update SSE handling
 * - Cancel/delete/retry-step actions hit the right endpoints
 */

import test from "node:test";
import assert from "node:assert/strict";
import { mountApp, sseBody } from "./helpers.mjs";

const jsonRoute = (data, status = 200) => () => ({
  ok: status >= 200 && status < 300,
  status,
  headers: { get: () => "application/json" },
  text: async () => JSON.stringify(data),
  json: async () => data,
});

const WF = {
  id: "wf1",
  parent_conversation_id: "c1",
  title: "Audit pipeline",
  status: "running",
  created_at: Math.floor(Date.now() / 1000) - 10,
};
const WF_STEPS = [
  { id: "s1", workflow_id: "wf1", step_no: 1, title: "Scan", prompt: "scan repo", status: "done", result: "found 3 issues", error: "", use_subagent: 1, exec_mode: "auto", on_error: "stop", max_retries: 0, tokens: 100 },
  { id: "s2", workflow_id: "wf1", step_no: 2, title: "Report", prompt: "write {{prev}}", status: "running", result: "", error: "", use_subagent: 0, exec_mode: "auto", on_error: "stop", max_retries: 0, tokens: 0 },
];
const WF_STATS = { workflow_id: "wf1", total: 2, done: 1, failed: 0, running: 1, pending: 0, tokens: 100, finished: false };

function baseRoutes(extra = {}) {
  return {
    "GET /api/workflows": jsonRoute({ workflows: [WF] }),
    "GET /api/workflows/wf1": jsonRoute({ workflow: WF, steps: WF_STEPS, stats: WF_STATS }),
    ...extra,
  };
}

test("workflow builder modal opens, collects rows, and launches", async () => {
  let launched = null;
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: baseRoutes({
      "POST /api/conversations/c1/workflows": (opts) => {
        launched = JSON.parse(opts.body);
        return jsonRoute({ ok: true, workflow: WF, steps: WF_STEPS, stats: WF_STATS })(opts);
      },
    }),
  });
  try {
    await ctx.flush(25);
    const doc = ctx.document;

    // New-workflow button visible with an active conversation
    const newBtn = doc.getElementById("btn-workflow-new");
    assert.ok(newBtn, "workflow-new button exists");
    assert.equal(newBtn.classList.contains("hidden"), false, "visible when conversation active");

    newBtn.dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(5);
    const modal = doc.getElementById("workflow-modal");
    assert.equal(modal.classList.contains("hidden"), false, "modal opens");
    assert.equal(doc.querySelectorAll("#wf-rows .wf-row").length, 2, "starts with two step rows");

    // Fill the second row, leave first blank (blank rows are skipped)
    doc.getElementById("wf-title").value = "Test pipe";
    const rows = doc.querySelectorAll("#wf-rows .wf-row");
    rows[1].querySelector(".wf-row-prompt").value = "summarize {{prev}}";
    rows[1].querySelector(".wf-row-sub").checked = true;

    doc.getElementById("btn-wf-launch").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(15);

    assert.ok(launched, "launch POST fired");
    assert.equal(launched.title, "Test pipe");
    assert.equal(launched.steps.length, 1, "blank row skipped");
    assert.equal(launched.steps[0].prompt, "summarize {{prev}}");
    assert.equal(launched.steps[0].use_subagent, true);
    assert.equal(modal.classList.contains("hidden"), true, "modal closes on launch");

    // List panel auto-opened with the new workflow
    const pop = doc.getElementById("workflow-list-pop");
    assert.equal(pop.classList.contains("hidden"), false, "list panel opens after launch");
    assert.ok(pop.textContent.includes("Audit pipeline"), "workflow card rendered");
  } finally {
    ctx.cleanup();
  }
});

test("chip shows running count and list panel renders steps + actions", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1", routes: baseRoutes() });
  try {
    await ctx.flush(25);
    const doc = ctx.document;

    // Chip becomes visible because one workflow is running
    const chip = doc.getElementById("btn-workflows");
    assert.equal(chip.classList.contains("hidden"), false, "chip visible for running workflow");
    assert.ok(doc.getElementById("workflows-label").textContent.includes("running"), "label mentions running");

    chip.dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(10);
    const pop = doc.getElementById("workflow-list-pop");
    assert.equal(pop.classList.contains("hidden"), false, "panel toggles open");
    const card = pop.querySelector(".wf-card");
    assert.ok(card, "workflow card rendered");
    assert.ok(card.textContent.includes("1/2 steps"), "stats line rendered");

    // Expand steps
    card.querySelector("[data-wf-toggle]").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(5);
    const stepRows = pop.querySelectorAll(".wf-step-row");
    assert.equal(stepRows.length, 2, "both step rows rendered");
    assert.ok(pop.textContent.includes("Scan"), "step title rendered");
    assert.ok(pop.querySelector(".agy-ic-bolt"), "subagent badge SVG rendered");

    // Cancel button hits the cancel endpoint
    let cancelled = null;
    ctx.setRoute("POST /api/workflows/wf1/cancel", (opts) => {
      cancelled = opts;
      return jsonRoute({ ok: true })(opts);
    });
    pop.querySelector("[data-wf-cancel]").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(10);
    assert.ok(cancelled, "cancel POST fired");
  } finally {
    ctx.cleanup();
  }
});

test("retry-step action posts to the step retry endpoint", async () => {
  const doneWf = { ...WF, status: "error" };
  const doneSteps = WF_STEPS.map((s) => (s.step_no === 1 ? { ...s, status: "error", error: "boom" } : s));
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/workflows": jsonRoute({ workflows: [doneWf] }),
      "GET /api/workflows/wf1": jsonRoute({ workflow: doneWf, steps: doneSteps, stats: { ...WF_STATS, running: 0, failed: 1, finished: true } }),
    },
  });
  try {
    await ctx.flush(25);
    const doc = ctx.document;
    doc.getElementById("btn-workflows").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(10);
    const pop = doc.getElementById("workflow-list-pop");
    pop.querySelector("[data-wf-toggle]").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(5);
    const retryBtn = pop.querySelector("[data-wf-retry-step]");
    assert.ok(retryBtn, "retry button shown for errored step");
    assert.equal(retryBtn.dataset.wfId, "wf1");
    assert.equal(retryBtn.dataset.wfRetryStep, "1");

    let retried = null;
    ctx.setRoute("POST /api/workflows/wf1/steps/1/retry", (opts) => {
      retried = opts;
      return jsonRoute({ ok: true, step: doneSteps[0] })(opts);
    });
    retryBtn.dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(10);
    assert.ok(retried, "retry POST fired");
  } finally {
    ctx.cleanup();
  }
});

test("workflow_update SSE event updates chip without reload", async () => {
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      ...baseRoutes(),
      "POST /api/conversations/c1/chat": () => ({
        ok: true,
        status: 200,
        headers: { get: () => "text/event-stream" },
        body: sseBody([
          ["start", { user_message_id: "u1", assistant_message_id: "a1" }],
          ["workflow_update", { workflow: { ...WF, status: "done" } }],
          ["done", {}],
        ]),
      }),
    },
  });
  try {
    await ctx.flush(25);
    const doc = ctx.document;
    doc.getElementById("prompt-input").value = "go";
    doc.getElementById("composer").dispatchEvent(new ctx.window.Event("submit", { cancelable: true }));
    await ctx.flush(25);
    // The SSE workflow_update should have been absorbed into the cache;
    // chip still visible (workflow exists) and no crash.
    const chip = doc.getElementById("btn-workflows");
    assert.equal(chip.classList.contains("hidden"), false, "chip stays visible after SSE update");
  } finally {
    ctx.cleanup();
  }
});

test("steer action prompts for text and posts to the step steer endpoint", async () => {
  const runningSteps = WF_STEPS.map((s) => (s.step_no === 1 ? { ...s, status: "running" } : { ...s, status: "pending" }));
  const runningWf = { ...WF };
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/workflows": jsonRoute({ workflows: [runningWf] }),
      "GET /api/workflows/wf1": jsonRoute({ workflow: runningWf, steps: runningSteps, stats: { ...WF_STATS, done: 0, running: 1, pending: 1 } }),
    },
  });
  try {
    await ctx.flush(25);
    const doc = ctx.document;
    doc.getElementById("btn-workflows").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(10);
    const pop = doc.getElementById("workflow-list-pop");
    pop.querySelector("[data-wf-toggle]").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(5);
    const steerBtn = pop.querySelector("[data-wf-steer-step]");
    assert.ok(steerBtn, "steer button shown for running step");
    assert.equal(steerBtn.dataset.wfId, "wf1");
    assert.equal(steerBtn.dataset.wfSteerStep, "1");

    // override the helper's default prompt stub for this interaction
    globalThis.__promptOverride = () => "wrap up and summarize";
    let steered = null;
    try {
      ctx.setRoute("POST /api/workflows/wf1/steps/1/steer", (opts) => {
        steered = opts;
        return jsonRoute({ ok: true, step: { ...runningSteps[0], steer_text: "wrap up and summarize" } })(opts);
      });
      steerBtn.dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
      await ctx.flush(10);
    } finally {
      delete globalThis.__promptOverride;
    }
    assert.ok(steered, "steer POST fired");
    assert.equal(JSON.parse(steered.body).text, "wrap up and summarize");
  } finally {
    ctx.cleanup();
  }
});

test("steered steps show the steered indicator after a steer lands", async () => {
  const steeredSteps = WF_STEPS.map((s) => (s.step_no === 2 ? { ...s, steer_text: "focus on security" } : s));
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      "GET /api/workflows": jsonRoute({ workflows: [WF] }),
      "GET /api/workflows/wf1": jsonRoute({ workflow: WF, steps: steeredSteps, stats: WF_STATS }),
    },
  });
  try {
    await ctx.flush(25);
    const doc = ctx.document;
    doc.getElementById("btn-workflows").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(10);
    const pop = doc.getElementById("workflow-list-pop");
    pop.querySelector("[data-wf-toggle]").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(5);
    const row2 = pop.querySelector("[data-wf-steer-step]")?.closest(".wf-step-row");
    assert.ok(row2, "running step row rendered");
    const flag = row2.querySelector(".wf-step-steered");
    assert.ok(flag, "steered indicator shown on the steered row");
    assert.match(flag.getAttribute("title") || "", /focus on security/);
  } finally {
    ctx.cleanup();
  }
});

// ------------------------------------------------------------ templates
const TPL = {
  id: "tpl1",
  name: "Nightly audit",
  steps: [
    { title: "Scan", prompt: "scan repo", level: 0, use_subagent: false, on_error: "stop", max_retries: 0 },
    { title: "Report", prompt: "summarize {{prev}}", level: 1, use_subagent: false, on_error: "stop", max_retries: 0 },
  ],
  created_at: 1,
  updated_at: 2,
};

function tplRoutes(extra = {}) {
  return {
    "GET /api/workflow-templates": jsonRoute({ templates: [TPL] }),
    ...extra,
  };
}

test("builder modal shows template bar and saves rows as a template", async () => {
  let saved = null;
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: tplRoutes({
      "POST /api/workflow-templates": (opts) => {
        saved = JSON.parse(opts.body);
        return jsonRoute({ ok: true, template: TPL })(opts);
      },
    }),
  });
  try {
    await ctx.flush(25);
    const doc = ctx.document;
    doc.getElementById("btn-workflow-new").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(15);

    // template select populated from the API
    const sel = doc.getElementById("wf-template-select");
    assert.ok(sel, "template select exists");
    assert.ok([...sel.options].some((o) => o.value === "tpl1"), "template listed in select");

    // fill row prompts, then save as template using the title as name
    doc.getElementById("wf-title").value = "My pipe";
    const rows = doc.querySelectorAll("#wf-rows .wf-row");
    rows[0].querySelector(".wf-row-prompt").value = "step one prompt";
    doc.getElementById("btn-wf-tpl-save").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(15);

    assert.ok(saved, "template POST fired");
    assert.equal(saved.name, "My pipe");
    assert.equal(saved.steps.length, 1);
    assert.equal(saved.steps[0].prompt, "step one prompt");
  } finally {
    ctx.cleanup();
  }
});

test("load template fills the builder rows and title", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1", routes: tplRoutes() });
  try {
    await ctx.flush(25);
    const doc = ctx.document;
    doc.getElementById("btn-workflow-new").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(15);

    const sel = doc.getElementById("wf-template-select");
    sel.value = "tpl1";
    doc.getElementById("btn-wf-tpl-load").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(10);

    assert.equal(doc.getElementById("wf-title").value, "Nightly audit", "title filled from template");
    const rows = doc.querySelectorAll("#wf-rows .wf-row");
    assert.equal(rows.length, 2, "template steps loaded into rows");
    assert.equal(rows[1].querySelector(".wf-row-prompt").value, "summarize {{prev}}");
  } finally {
    ctx.cleanup();
  }
});

test("template list panel renders launch/edit/schedule/delete actions and launches", async () => {
  let launched = null;
  const ctx = mountApp({
    authed: true,
    initialCid: "c1",
    routes: {
      ...tplRoutes(),
      "GET /api/workflows": jsonRoute({ workflows: [WF] }),
      "GET /api/workflows/wf1": jsonRoute({ workflow: WF, steps: WF_STEPS, stats: WF_STATS }),
      "POST /api/workflow-templates/tpl1/launch": (opts) => {
        launched = JSON.parse(opts.body);
        return jsonRoute({ ok: true, workflow: WF, steps: WF_STEPS, stats: WF_STATS })(opts);
      },
    },
  });
  try {
    await ctx.flush(25);
    const doc = ctx.document;
    doc.getElementById("btn-workflows").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(15);

    const pop = doc.getElementById("workflow-list-pop");
    const tplCard = pop.querySelector("#wf-tpl-list .wf-card");
    assert.ok(tplCard, "template card rendered in list panel");
    assert.ok(tplCard.textContent.includes("Nightly audit"), "template name shown");
    assert.ok(tplCard.querySelector("[data-wf-tpl-launch]"), "launch button present");
    assert.ok(tplCard.querySelector("[data-wf-tpl-edit]"), "edit button present");
    assert.ok(tplCard.querySelector("[data-wf-tpl-sched]"), "schedule button present");
    assert.ok(tplCard.querySelector("[data-wf-tpl-del]"), "delete button present");

    tplCard.querySelector("[data-wf-tpl-launch]").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(15);
    assert.ok(launched, "launch POST fired");
    assert.equal(launched.conversation_id, "c1");
  } finally {
    ctx.cleanup();
  }
});

test("schedule button prompts for cron and posts a workflow schedule", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1", routes: tplRoutes() });
  try {
    await ctx.flush(25);
    const doc = ctx.document;
    doc.getElementById("btn-workflows").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
    await ctx.flush(15);

    globalThis.__promptOverride = () => "0 8 * * *";
    let posted = null;
    try {
      ctx.setRoute("POST /api/schedules", (opts) => {
        posted = JSON.parse(opts.body);
        return jsonRoute({ ok: true, schedule: { id: "sc1" } })(opts);
      });
      doc.querySelector("#wf-tpl-list [data-wf-tpl-sched]").dispatchEvent(new ctx.window.MouseEvent("click", { bubbles: true }));
      await ctx.flush(15);
    } finally {
      delete globalThis.__promptOverride;
    }

    assert.ok(posted, "schedule POST fired");
    assert.equal(posted.cron_expr, "0 8 * * *");
    assert.equal(posted.name, "Nightly audit");
    assert.equal(posted.steps.length, 2, "template steps attached to the schedule");
    assert.equal(posted.prompt, undefined, "no prompt for a workflow schedule");
  } finally {
    ctx.cleanup();
  }
});
