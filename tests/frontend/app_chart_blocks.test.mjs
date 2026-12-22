import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { mountApp } from "./helpers.mjs";

const okJson = (obj, status = 200) => ({
  ok: status >= 200 && status < 300,
  status,
  headers: { get: () => "application/json" },
  json: async () => obj,
  text: async () => JSON.stringify(obj),
});

function mountWithChartMessage(content, extraGlobals = {}) {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  ctx.setRoute("GET /api/conversations/c1", () =>
    okJson({
      conversation: { id: "c1", title: "Chart Chat", workspace: "/workspace", backend: "strata", proxy_mode: "direct", model: "auto", persona_id: "default", lightweight: true, allow_all_tools: true, allow_outside_reads: true, review_file_edits: true, mcp_servers: [] },
      messages: [
        { id: "m1", role: "user", content: "Draw a chart", status: "done", tools: [] },
        { id: "m2", role: "assistant", content, status: "done", tools: [] },
      ],
      total_messages: 2,
      has_more: false,
      oldest_id: "m1",
      running: false,
      queue: [],
      artifacts: [],
      pending_approvals: [],
    })
  );
  // Simulate the vendored Chart.js UMD global loading (tests use a fake canvas-free Chart)
  ctx.window.Chart = class FakeChart {
    constructor(canvas, config) {
      this.canvas = canvas;
      this.config = config;
      ctx.window.__chartConfigs = ctx.window.__chartConfigs || [];
      ctx.window.__chartConfigs.push(config);
    }
    destroy() {}
  };
  for (const [k, v] of Object.entries(extraGlobals)) ctx.window[k] = v;
  return ctx;
}

// Flush pending timers/promises to avoid "async activity after test ended" errors
async function flushAndCleanup(ctx, ticks = 15) {
  for (let i = 0; i < ticks; i++) await new Promise((r) => setTimeout(r, 0));
  ctx.cleanup();
}

test("renderMarkdown converts ```chart blocks into chart placeholders, not code blocks", async () => {
  const chartJson = JSON.stringify({
    kind: "bar",
    title: "Fruit Sales",
    labels: ["Apples", "Oranges"],
    series: [{ label: "Q1", data: [10, 20] }],
  });
  const md = `Before\n\n\`\`\`chart\n${chartJson}\n\`\`\`\n\nAfter`;
  const ctx = mountWithChartMessage(md);
  try {
    const html = ctx.window.Agy.renderMarkdown(md);
    assert.ok(html.includes("md-chart-block"), "chart block should render as md-chart-block");
    assert.ok(html.includes("data-chart-src"), "chart source should be embedded");
    assert.ok(!html.includes("language-chart"), "chart block must not render as a code block");
    assert.ok(html.includes("Before") && html.includes("After"), "surrounding markdown still renders");
  } finally {
    await flushAndCleanup(ctx);
  }
});

test("parseChartData supports compact shape and full Chart.js config", async () => {
  const ctx = mountApp({ authed: true });
  try {
    const { parseChartData, chartConfigFor } = ctx.window.Agy;

    const compact = parseChartData(JSON.stringify({
      kind: "line",
      title: "Trend",
      labels: ["a", "b", "c"],
      series: [{ label: "S1", data: [1, 2, 3] }, { label: "S2", data: [3, 2, 1] }],
    }));
    assert.ok(compact, "compact chart parses");
    assert.equal(compact.config.type, "line");
    assert.equal(compact.config.data.datasets.length, 2);
    assert.deepEqual(compact.config.data.labels, ["a", "b", "c"]);
    const cfg = chartConfigFor(compact.config.type, compact.config, compact.title);
    assert.equal(cfg.options.responsive, true);
    assert.equal(cfg.options.maintainAspectRatio, false);
    assert.equal(cfg.options.plugins.title.text, "Trend");
    assert.ok(cfg.options.scales, "line chart gets scales");

    const full = parseChartData(JSON.stringify({
      type: "pie",
      data: { labels: ["x", "y"], datasets: [{ label: "d", data: [5, 6] }] },
    }));
    assert.ok(full, "full Chart.js config parses");
    assert.equal(full.config.type, "pie");
    const cfg2 = chartConfigFor(full.config.type, full.config, "");
    assert.ok(!cfg2.options.scales, "pie chart skips cartesian scales");

    const area = parseChartData(JSON.stringify({ kind: "area", labels: ["a"], series: [{ label: "s", data: [1] }] }));
    assert.equal(area.config.type, "line");
    assert.equal(area.config.data.datasets[0].fill, true);

    const scatter = parseChartData(JSON.stringify({ kind: "scatter", series: [{ label: "s", data: [{ x: 1, y: 2 }] }] }));
    assert.equal(scatter.config.type, "scatter");
    const cfgS = chartConfigFor("scatter", scatter.config, "");
    assert.equal(cfgS.options.scales.x.type, "linear");
  } finally {
    await flushAndCleanup(ctx);
  }
});

test("enhanceRenderedMarkdown instantiates a Chart per chart block with dark-theme options", async () => {
  const chartJson = JSON.stringify({
    kind: "bar",
    title: "Revenue",
    labels: ["Jan", "Feb"],
    series: [{ label: "2026", data: [5, 7] }],
  });
  const ctx = mountWithChartMessage(`\`\`\`chart\n${chartJson}\n\`\`\``);
  try {
    await ctx.flush(20);
    const doc = ctx.document;
    const block = doc.querySelector(".md-chart-block");
    assert.ok(block, "chart block rendered in message");
    assert.equal(block.dataset.chartDone, "1");
    const canvas = block.querySelector("canvas");
    assert.ok(canvas, "canvas injected into chart block");
    const configs = ctx.window.__chartConfigs || [];
    assert.equal(configs.length, 1);
    assert.equal(configs[0].type, "bar");
    assert.equal(configs[0].options.plugins.title.text, "Revenue");
    assert.equal(configs[0].options.plugins.legend.labels.color, "#9aa4b2");
    assert.ok(configs[0].options.scales.x, "bar chart gets x scale");
  } finally {
    await flushAndCleanup(ctx);
  }
});

test("enhanceRenderedMarkdown falls back gracefully when Chart.js is unavailable", async () => {
  const chartJson = JSON.stringify({ kind: "bar", labels: ["a"], series: [{ label: "s", data: [1] }] });
  const ctx = mountWithChartMessage(`\`\`\`chart\n${chartJson}\n\`\`\``);
  try {
    delete ctx.window.Chart;
    await ctx.flush(20);
    const block = ctx.document.querySelector(".md-chart-block");
    assert.ok(block);
    // Script load will fail in jsdom (no network); block must not throw and shows fallback or placeholder
    await ctx.flush(10);
    assert.ok(block.isConnected, "chart block stays mounted");
  } finally {
    await flushAndCleanup(ctx);
  }
});

test("renderMarkdown keeps mermaid detection and non-chart languages as code blocks", async () => {
  const ctx = mountApp({ authed: true });
  try {
    const { renderMarkdown } = ctx.window.Agy;
    const mermaidHtml = renderMarkdown("```mermaid\ngraph TD; A-->B;\n```");
    assert.ok(mermaidHtml.includes("mermaid-wrap"));

    // Unknown language with mermaid-looking source still renders as diagram
    const bareMermaid = renderMarkdown("```\ngraph TD; A-->B;\n```");
    assert.ok(bareMermaid.includes("mermaid-wrap"));

    const py = renderMarkdown("```py\nprint(1)\n```");
    assert.ok(py.includes("language-py"));
    assert.ok(!py.includes("md-chart-block"));

    const textBlock = renderMarkdown("```text\ngraph TD; A-->B;\n```");
    assert.ok(textBlock.includes("language-text") || textBlock.includes(">text<"), "text lang stays code");
    assert.ok(!textBlock.includes("mermaid-wrap"));
  } finally {
    await flushAndCleanup(ctx);
  }
});

test("mermaid diagrams render full chat width, overriding the inline max-width cap", async () => {
  const ctx = mountApp({ authed: true });
  try {
    const css = fs.readFileSync(path.resolve("app/static/css/markdown.css"), "utf-8");
    // Mermaid caps the SVG with an inline style="max-width: <intrinsic>px";
    // the wrapper must stretch the SVG to 100% of the chat column. The
    // !important declarations are required to beat the inline style.
    assert.match(css, /\.mermaid-wrap\s+svg\s*\{[^}]*width:\s*100% !important[^}]*max-width:\s*none !important[^}]*height:\s*auto !important/s,
      "mermaid SVG must stretch to full wrapper width");
    const { renderMarkdown } = ctx.window.Agy;
    assert.ok(renderMarkdown("```mermaid\ngraph TD; A-->B;\n```").includes("mermaid-wrap"));
  } finally {
    await flushAndCleanup(ctx);
  }
});

test("chart blocks inside streaming partial output do not throw", async () => {
  const ctx = mountApp({ authed: true });
  try {
    const { renderMarkdown } = ctx.window.Agy;
    const partial = "```chart\n{\"kind\": \"bar\", \"labels\": [\"a\", ";
    const html = renderMarkdown(partial, true);
    assert.equal(typeof html, "string");
  } finally {
    await flushAndCleanup(ctx);
  }
});

// Audit F8: full Chart.js configs must use an allowlisted type, same as the
// compact shape — a hostile model-supplied type must not reach new Chart().
test("parseChartData rejects non-allowlisted full-config chart types", async () => {
  const ctx = mountApp({ authed: true });
  try {
    const { parseChartData } = ctx.window.Agy;
    const bad = parseChartData(JSON.stringify({
      type: "bubble",
      data: { labels: ["x"], datasets: [{ label: "d", data: [{ x: 1, y: 2 }] }] },
    }));
    assert.equal(bad, null, "non-allowlisted type must be rejected");
    const good = parseChartData(JSON.stringify({
      type: "bar",
      data: { labels: ["x"], datasets: [{ label: "d", data: [1] }] },
    }));
    assert.ok(good, "allowlisted full-config type must still parse");
    assert.equal(good.config.type, "bar");
  } finally {
    await flushAndCleanup(ctx);
  }
});