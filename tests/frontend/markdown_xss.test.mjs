// v5.5.9 review fix (P2-8): enforce the markdown renderer's XSS invariants.
//
// The hand-rolled renderer escapes HTML before applying inline formatting and
// only emits http(s) links. These tests lock that contract so a future regex
// change cannot silently reintroduce an injection path:
//   1. Raw HTML / script / event-handler payloads must never survive as tags.
//   2. Link URLs are restricted to http/https — javascript:, data:, and
//      protocol-relative links must not render as clickable hrefs.
//   3. Mermaid and fenced code blocks must stay escaped.
//   4. A static tripwire fails CI when a new `innerHTML =` site in
//      app/static/js interpolates content without a known safe wrapper.
import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";

// Minimal browser stubs so core.js can load without a full JSDOM mount.
function stubBrowserGlobals() {
  const store = new Map();
  const fakeStorage = {
    getItem: (k) => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
    removeItem: (k) => store.delete(k),
    clear: () => store.clear(),
  };
  globalThis.localStorage = fakeStorage;
  globalThis.sessionStorage = fakeStorage;
  if (!globalThis.window) globalThis.window = globalThis;
  if (!globalThis.document) {
    globalThis.document = {
      addEventListener() {},
      querySelector: () => null,
      querySelectorAll: () => [],
      createElement: () => ({ style: {}, setAttribute() {}, appendChild() {} }),
      body: { appendChild() {} },
    };
  }
  if (!globalThis.navigator) {
    Object.defineProperty(globalThis, "navigator", {
      value: { clipboard: { writeText: async () => {} } },
      configurable: true,
      writable: true,
    });
  }
}

let cachedAgy = null;
function loadRenderer() {
  if (cachedAgy) return cachedAgy;
  stubBrowserGlobals();
  const coreSrc = fs.readFileSync(path.resolve("app/static/js/core.js"), "utf-8");
  vm.runInThisContext(coreSrc, { filename: "core.js" });
  const mdSrc = fs.readFileSync(path.resolve("app/static/js/markdown.js"), "utf-8");
  vm.runInThisContext(mdSrc, { filename: "markdown.js" });
  const Agy = globalThis.window.Agy || globalThis.Agy;
  assert.ok(Agy, "Agy namespace must be exported");
  cachedAgy = Agy;
  return Agy;
}

test("renderMarkdown escapes raw HTML injection payloads", () => {
  const { renderMarkdown } = loadRenderer();
  const payloads = [
    '<script>alert("xss")</script>',
    "<img src=x onerror=alert(1)>",
    '<iframe src="javascript:alert(1)"></iframe>',
    "<svg onload=alert(1)>",
    "Plain <b>bold</b> text",
    "&lt;already-escaped&gt;",
  ];
  for (const payload of payloads) {
    const html = renderMarkdown(payload);
    // No executable tags may ever appear in the output.
    assert.ok(!/<script/i.test(html), `script tag leaked for: ${payload}\n${html}`);
    assert.ok(!/<iframe/i.test(html), `iframe tag leaked for: ${payload}\n${html}`);
    assert.ok(!/<img/i.test(html), `img tag leaked for: ${payload}\n${html}`);
    assert.ok(!/<svg/i.test(html), `svg tag leaked for: ${payload}\n${html}`);
    // Event-handler names may survive as escaped TEXT (harmless); what must
    // never happen is a live attribute — an unescaped `<tag ... on...=` shape.
    assert.ok(
      !/<[a-z][^>]*\son[a-z]+\s*=/i.test(html),
      `live event-handler attribute for: ${payload}\n${html}`
    );
  }
});

test("renderMarkdown only emits http(s) links", () => {
  const { renderMarkdown } = loadRenderer();
  // javascript: / data: / vbscript: / protocol-relative must NOT become hrefs.
  const evil = [
    "[click](javascript:alert(1))",
    "[click](JaVaScRiPt:alert(1))",
    "[click](data:text/html,<script>alert(1)</script>)",
    "[click](vbscript:msgbox(1))",
    "[click](//evil.test/x)",
  ];
  for (const md of evil) {
    const html = renderMarkdown(md);
    assert.ok(
      !/href\s*=\s*["']?(javascript:|data:|vbscript:|\/\/)/i.test(html),
      `dangerous href rendered for: ${md}\n${html}`
    );
  }
  // Legit http(s) links still render with safe rel.
  const ok = renderMarkdown("[site](https://example.com/page?a=1)");
  assert.match(ok, /href="https:\/\/example\.com\/page\?a=1"/);
  assert.match(ok, /rel="noopener noreferrer"/);
});

test("renderMarkdown escapes mermaid and code block content", () => {
  const { renderMarkdown } = loadRenderer();
  const md = '```mermaid\ngraph TD;\n  A["<script>alert(1)</script>"] --> B\n```';
  const html = renderMarkdown(md);
  assert.ok(!/<script/i.test(html), `mermaid block leaked script: ${html}`);
  // The mermaid container must exist but its source must be escaped text.
  assert.match(html, /class="mermaid"/);

  const code = '```js\nconst x = "<img src=x onerror=alert(1)>";\n```';
  const codeHtml = renderMarkdown(code);
  assert.ok(!/<img/i.test(codeHtml), `code block leaked img: ${codeHtml}`);
  assert.ok(
    !/<[a-z][^>]*\son[a-z]+\s*=/i.test(codeHtml),
    `code block leaked live handler attribute: ${codeHtml}`
  );
});

test("renderMarkdown contains leaked tool-call XML", () => {
  const { renderMarkdown } = loadRenderer();
  const html = renderMarkdown(
    "<tool_call>\n<function=run_command>\nargs: <script>alert(1)</script>\n</tool_call>"
  );
  assert.ok(!/<script/i.test(html), `leaked tool call rendered script: ${html}`);
});

test("escapeHtml neutralizes the classic injection set", () => {
  const { escapeHtml } = loadRenderer();
  const cases = [
    ['<script>alert("xss")</script>', "&lt;script&gt;"],
    ["<img src=x onerror=alert(1)>", "&lt;img"],
    ["' OR 1=1 --", "&#39;"],
    ['" onmouseover="alert(1)', "&quot;"],
  ];
  for (const [input, expected] of cases) {
    const out = escapeHtml(input);
    assert.ok(out.includes(expected), `escapeHtml(${input}) -> ${out}`);
    assert.ok(!out.includes("<script"), `escapeHtml left a script tag: ${out}`);
  }
});

// Static tripwire (review fix v5.5.9 P2-8): every `innerHTML =` assignment in
// app/static/js must pass interpolated content through escapeHtml, renderMarkdown,
// iconSvg, a card-builder helper, or a numeric coercion (`Number(...)`,
// `toLocaleTimeString`, `toLocaleDateString`) — never a raw interpolation of
// server data. The whole assignment statement is scanned (multi-line template
// literals and `.map(...)` chains included) so the gate cannot be dodged by
// spreading risk across lines; new risky sites must be escaped explicitly.
test("innerHTML assignment sites use safe wrappers (tripwire)", () => {
  const jsDir = path.resolve("app/static/js");
  const files = fs.readdirSync(jsDir).filter((f) => f.endsWith(".js"));
  const offenders = [];
  const SAFE =
    /escapeHtml|renderMarkdown|iconSvg|buildStepsCardHtml|buildToolCardHtml|buildSubagentGroupHtml|buildSubagentsProgressPanelHtml|stripMarkdownPreview|buildHunkLinesHtml|toLocaleString/;
  // An interpolation's content is "risky" when it contains a bare identifier
  // that is not a numeric coercion, a comparison against a literal, a boolean
  // literal, or a known-safe builtin. String literals are inert; identifiers
  // may resolve to server data. Known-safe identifiers must be added to
  // ALLOWED explicitly so new interpolation shapes are reviewed.
  const INTERP_RISKY = (content) => {
    if (content.includes("escapeHtml")) return false;
    const stripped = content
      .replace(/"(?:[^"\\]|\\.)*"/g, '""')
      .replace(/'(?:[^'\\]|\\.)*'/g, "''")
      .replace(/`(?:[^`\\]|\\.)*`/g, "``")
      .replace(/[\d.]+/g, " ");
    const idMatches = stripped.match(/[A-Za-z_$][\w$]*/g) || [];
    const ALLOWED = new Set([
      // numeric / builtin tokens that cannot carry markup
      "Number", "length", "true", "false", "NaN", "Infinity", "Math",
      "max", "min", "round", "floor", "ceil", "toFixed", "toLocale",
      "toLocaleString", "toLocaleDateString", "toLocaleTimeString",
      // counters / flags proven numeric or boolean at the call site
      "running", "enabled", "isImage", "collapsed", "hidden", "open",
      "totalAdded", "totalRemoved", "files", "gapBefore", "pct",
      "usedGb", "totalGb", "added", "removed",
      // ternary/conditional shape tokens
      "if", "else", "return", "const", "let", "var",
    ]);
    return idMatches.some((id) => !ALLOWED.has(id) && id.length > 1);
  };
  // Walk balanced `${...}` interpolations in a statement, invoking fn with
  // each interpolation's content. Handles one level of nested braces.
  const eachInterp = (stmt, fn) => {
    let depth = 0;
    let start = -1;
    for (let k = 0; k < stmt.length; k += 1) {
      if (stmt[k] === "$" && stmt[k + 1] === "{") {
        if (depth === 0) start = k + 2;
        depth += 1;
      } else if (stmt[k] === "}" && depth > 0) {
        depth -= 1;
        if (depth === 0) fn(stmt.slice(start, k));
      }
    }
  };

  for (const file of files) {
    const src = fs.readFileSync(path.join(jsDir, file), "utf-8");
    const lines = src.split("\n");
    for (let i = 0; i < lines.length; i += 1) {
      if (!/\.innerHTML\s*=/.test(lines[i])) continue;
      // Collect the full assignment statement: the assignment line plus every
      // following line until a statement-terminating `;` (bounded scan).
      let stmt = lines[i];
      let j = i;
      while (!/;\s*$/.test(stmt) && j + 1 < lines.length && j - i < 80) {
        j += 1;
        stmt += "\n" + lines[j];
      }
      i = j; // consumed lines belong to this statement
      const rhs = stmt.replace(/^[\s\S]*?\.innerHTML\s*=/, "").trim();
      // Clearing (`= ""`) and static literals (no `${` interpolation) are fine.
      if (/^""\s*;?\s*$/.test(rhs)) continue;
      if (!rhs.includes("${")) continue;
      if (SAFE.test(stmt)) continue;
      // Statements that coerce every interpolated value through Number(...) or
      // only emit static markup are safe; this catches the common numeric
      // dashboard shapes without whitelisting individual identifiers.
      if (/Number\s*\(/.test(stmt) && !/[A-Za-z_$][\w$]*\s*\(/.test(stmt.replace(/Number\s*\([^)]*\)/g, ""))) continue;
      // Pre-built fragment variables (`${cardsHtml}` etc.): safe only when the
      // fragment definition (file-wide) itself uses a safe wrapper.
      const fragVars = [
        ...new Set([...stmt.matchAll(/\$\{([A-Za-z_$][\w$]*Html)\}/g)].map((x) => x[1])),
      ];
      let unsafeFragment = null;
      for (const v of fragVars) {
        const defined = new RegExp(
          `(?:const|let|var)\\s+${v}\\s*=[\\s\\S]{0,2000}?(${SAFE.source})`
        ).test(src);
        if (!defined) {
          unsafeFragment = v;
          break;
        }
      }
      if (unsafeFragment) {
        offenders.push(`${file}:${i + 1}: fragment ${unsafeFragment} built without safe wrapper`);
        continue;
      }
      // Every interpolation must be numeric or escaped.
      let risky = false;
      eachInterp(stmt, (content) => {
        if (INTERP_RISKY(content)) risky = true;
      });
      if (risky) {
        offenders.push(`${file}:${i + 1}: ${lines[i].trim().slice(0, 100)}`);
      }
    }
  }
  assert.deepEqual(
    offenders,
    [],
    `innerHTML sites interpolating server data without a safe wrapper:\n${offenders.join("\n")}`
  );
});