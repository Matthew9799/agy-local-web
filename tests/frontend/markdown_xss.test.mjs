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
import { JSDOM } from "jsdom";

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
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    url: "https://agy.local/",
    runScripts: "outside-only",
  });
  const purifySrc = fs.readFileSync(path.resolve("app/static/vendor/purify.min.js"), "utf-8");
  const coreSrc = fs.readFileSync(path.resolve("app/static/js/core.js"), "utf-8");
  const mdSrc = fs.readFileSync(path.resolve("app/static/js/markdown.js"), "utf-8");
  dom.window.eval(purifySrc);
  dom.window.eval(coreSrc);
  dom.window.eval(mdSrc);
  const Agy = dom.window.Agy;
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

// Static tripwire (review fix v5.5.9 P2-8, tightened in security audit):
// Every HTML sink assignment/call in app/static/js (`.innerHTML =`,
// `.innerHTML +=`, `.outerHTML =`, `insertAdjacentHTML(`, `.srcdoc =`) must
// verify EVERY `${...}` interpolation individually — no whole-statement
// `SAFE.test(stmt)` bypass and no `stripMarkdownPreview` trust. Each
// interpolation must be a safe wrapper call, a numeric coercion/length,
// a literal, a ternary whose branches are themselves safe, or a local
// variable/fragment whose definition in the same file passes the same check.
test("HTML sink sites validate every interpolation individually (tripwire)", () => {
  const jsDir = path.resolve("app/static/js");
  const files = fs.readdirSync(jsDir).filter((f) => f.endsWith(".js"));
  const offenders = [];
  const SAFE_FN_RE =
    /^(?:escapeHtml|sanitizeHtml|renderMarkdown|iconSvg|buildStepsCardHtml|buildToolCardHtml|buildSubagentGroupHtml|buildSubagentsProgressPanelHtml|buildHunkLinesHtml|formatUnifiedDiffHtml|wfStatusBadge|safeStatusClass|roleClass)\s*\(/;
  const SAFE_DATE_RE =
    /^new\s+Date\([^)]*\)\.(?:toLocaleString|toLocaleDateString|toLocaleTimeString)\s*\(\s*\)$/;
  const isSafeCall = (expr) => {
    const m = expr.match(SAFE_FN_RE);
    if (m) return isBalancedWrapped(expr.slice(m[0].length - 1), "(", ")");
    return SAFE_DATE_RE.test(expr);
  };
  const SAFE_CALL_RE =
    /\b(?:escapeHtml|sanitizeHtml|renderMarkdown|iconSvg|buildStepsCardHtml|buildToolCardHtml|buildSubagentGroupHtml|buildSubagentsProgressPanelHtml|buildHunkLinesHtml|formatUnifiedDiffHtml|wfStatusBadge|safeStatusClass|roleClass|toLocaleString|toLocaleDateString|toLocaleTimeString)\s*\(/;
  const SINK_RE =
    /\.innerHTML\s*\+?=|\.outerHTML\s*=|insertAdjacentHTML\s*\(|\.srcdoc\s*=|document\.write(?:ln)?\s*\(|createContextualFragment\s*\(/g;

  // Proven static-enum class properties returned by local helpers that only
  // emit hardcoded literal class names (verified in attachments.js / tools-ui.js / settings.js).
  const SAFE_STATIC_ENUM_PROPS = new Set(["info.cls", "icon.cls", "meta.keyLabel"]);
  // Known-safe numeric loop/index identifiers from fixed literals.
  const SAFE_NUMERIC_IDS = new Set(["fIdx", "qIdx", "idx", "lvl"]);

  // Extract a single JS statement starting at `startIdx`, respecting strings,
  // template literals (with nested `${...}` and per-frame brace depth),
  // parentheses, and comments so single-line `{ el.innerHTML = ...; }` inside
  // catch blocks stops cleanly and nested `.map(() => { return `...${x}...`; })`
  // never desyncs.
  const extractStmt = (src, startIdx) => {
    let i = startIdx;
    let paren = 0;
    let brace = 0;
    let bracket = 0;
    const stack = []; // "single" | "double" | "tmpl" | { type: "expr", brace: number }
    while (i < src.length && i - startIdx < 6000) {
      const ch = src[i];
      const next = src[i + 1];
      const top = stack[stack.length - 1];
      if (top === "single") {
        if (ch === "\\") { i += 2; continue; }
        if (ch === "'") stack.pop();
        i += 1; continue;
      }
      if (top === "double") {
        if (ch === "\\") { i += 2; continue; }
        if (ch === '"') stack.pop();
        i += 1; continue;
      }
      if (top === "tmpl") {
        if (ch === "\\") { i += 2; continue; }
        if (ch === "$" && next === "{") { stack.push({ type: "expr", brace: 0 }); i += 2; continue; }
        if (ch === "`") stack.pop();
        i += 1; continue;
      }
      // code or template-expression mode
      if (ch === "/" && next === "/") {
        while (i < src.length && src[i] !== "\n") i += 1;
        continue;
      }
      if (ch === "/" && next === "*") {
        i += 2;
        while (i + 1 < src.length && !(src[i] === "*" && src[i + 1] === "/")) i += 1;
        i += 2; continue;
      }
      if (ch === "'") { stack.push("single"); i += 1; continue; }
      if (ch === '"') { stack.push("double"); i += 1; continue; }
      if (ch === "`") { stack.push("tmpl"); i += 1; continue; }
      if (top && top.type === "expr") {
        if (ch === "{") { top.brace += 1; i += 1; continue; }
        if (ch === "}") {
          if (top.brace > 0) top.brace -= 1;
          else stack.pop();
          i += 1; continue;
        }
        i += 1; continue;
      }
      if (ch === "(") paren += 1;
      else if (ch === ")") {
        if (paren > 0) paren -= 1;
      } else if (ch === "[") bracket += 1;
      else if (ch === "]") {
        if (bracket > 0) bracket -= 1;
      } else if (ch === "{") brace += 1;
      else if (ch === "}") {
        if (brace > 0) brace -= 1;
        else return src.slice(startIdx, i);
      } else if (ch === ";" && paren === 0 && bracket === 0 && brace === 0) {
        return src.slice(startIdx, i + 1);
      }
      i += 1;
    }
    return src.slice(startIdx, i);
  };

  // Walk balanced `${...}` interpolations directly inside template literals
  // within `code`, ignoring nested quotes and nested `${...}` contents (the
  // caller recurses into nested template literals as needed).
  const eachTopInterp = (code, fn) => {
    let i = 0;
    while (i < code.length) {
      const ch = code[i];
      if (ch === "'" || ch === '"') {
        const q = ch;
        i += 1;
        while (i < code.length) {
          if (code[i] === "\\") { i += 2; continue; }
          if (code[i] === q) { i += 1; break; }
          i += 1;
        }
        continue;
      }
      if (ch === "`") {
        i += 1;
        while (i < code.length) {
          if (code[i] === "\\") { i += 2; continue; }
          if (code[i] === "`") { i += 1; break; }
          if (code[i] === "$" && code[i + 1] === "{") {
            const start = i + 2;
            let j = start;
            let bDepth = 0;
            const tStack = [];
            while (j < code.length) {
              const c = code[j];
              const tm = tStack[tStack.length - 1];
              if (tm === "'" || tm === '"') {
                if (c === "\\") { j += 2; continue; }
                if (c === tm) tStack.pop();
                j += 1; continue;
              }
              if (tm === "`") {
                if (c === "\\") { j += 2; continue; }
                if (c === "$" && code[j + 1] === "{") { tStack.push({ type: "expr", brace: 0 }); j += 2; continue; }
                if (c === "`") tStack.pop();
                j += 1; continue;
              }
              if (c === "'" || c === '"' || c === "`") { tStack.push(c); j += 1; continue; }
              if (tm && tm.type === "expr") {
                if (c === "{") tm.brace += 1;
                else if (c === "}") {
                  if (tm.brace > 0) tm.brace -= 1;
                  else tStack.pop();
                }
                j += 1; continue;
              }
              if (c === "{") bDepth += 1;
              else if (c === "}") {
                if (bDepth > 0) bDepth -= 1;
                else break;
              }
              j += 1;
            }
            fn(code.slice(start, j));
            i = j + 1;
            continue;
          }
          i += 1;
        }
        continue;
      }
      i += 1;
    }
  };

  // Split an expression on a top-level operator (single char or ternary `?`/`:`).
  const splitTopTernary = (expr) => {
    let paren = 0, bracket = 0, brace = 0, qDepth = 0, qPos = -1;
    const tStack = [];
    for (let i = 0; i < expr.length; i += 1) {
      const c = expr[i];
      const next = expr[i + 1];
      const tm = tStack[tStack.length - 1];
      if (tm === "'" || tm === '"') {
        if (c === "\\") { i += 1; continue; }
        if (c === tm) tStack.pop();
        continue;
      }
      if (tm === "`") {
        if (c === "\\") { i += 1; continue; }
        if (c === "$" && next === "{") { tStack.push("expr"); i += 1; continue; }
        if (c === "`") tStack.pop();
        continue;
      }
      if (tm === "expr") {
        if (c === "{") brace += 1;
        else if (c === "}") { if (brace > 0) brace -= 1; else tStack.pop(); }
        continue;
      }
      if (c === "'" || c === '"' || c === "`") { tStack.push(c); continue; }
      if (c === "(") paren += 1;
      else if (c === ")") paren -= 1;
      else if (c === "[") bracket += 1;
      else if (c === "]") bracket -= 1;
      else if (c === "{") brace += 1;
      else if (c === "}") brace -= 1;
      else if (paren === 0 && bracket === 0 && brace === 0) {
        if (c === "?" && next !== "." && next !== "?") {
          if (qDepth === 0) qPos = i;
          qDepth += 1;
        } else if (c === ":" && qPos !== -1) {
          qDepth -= 1;
          if (qDepth === 0) {
            return {
              thenExpr: expr.slice(qPos + 1, i).trim(),
              elseExpr: expr.slice(i + 1).trim(),
            };
          }
        }
      }
    }
    return null;
  };

  const splitTopPlus = (expr) => {
    const parts = [];
    let start = 0, paren = 0, bracket = 0, brace = 0;
    const tStack = [];
    for (let i = 0; i < expr.length; i += 1) {
      const c = expr[i];
      const next = expr[i + 1];
      const tm = tStack[tStack.length - 1];
      if (tm === "'" || tm === '"') {
        if (c === "\\") { i += 1; continue; }
        if (c === tm) tStack.pop();
        continue;
      }
      if (tm === "`") {
        if (c === "\\") { i += 1; continue; }
        if (c === "$" && next === "{") { tStack.push("expr"); i += 1; continue; }
        if (c === "`") tStack.pop();
        continue;
      }
      if (tm === "expr") {
        if (c === "{") brace += 1;
        else if (c === "}") { if (brace > 0) brace -= 1; else tStack.pop(); }
        continue;
      }
      if (c === "'" || c === '"' || c === "`") { tStack.push(c); continue; }
      if (c === "(") paren += 1;
      else if (c === ")") paren -= 1;
      else if (c === "[") bracket += 1;
      else if (c === "]") bracket -= 1;
      else if (c === "{") brace += 1;
      else if (c === "}") brace -= 1;
      else if (c === "+" && expr[i - 1] !== "+" && next !== "+" && paren === 0 && bracket === 0 && brace === 0) {
        parts.push(expr.slice(start, i).trim());
        start = i + 1;
      }
    }
    if (parts.length) {
      parts.push(expr.slice(start).trim());
      return parts;
    }
    return null;
  };

  const isBalancedWrapped = (s, open, close) => {
    if (!s.startsWith(open) || !s.endsWith(close)) return false;
    let depth = 0;
    const tStack = [];
    for (let i = 0; i < s.length; i += 1) {
      const c = s[i];
      const tm = tStack[tStack.length - 1];
      if (tm === "'" || tm === '"') {
        if (c === "\\") { i += 1; continue; }
        if (c === tm) tStack.pop();
        continue;
      }
      if (tm === "`") {
        if (c === "\\") { i += 1; continue; }
        if (c === "`") tStack.pop();
        continue;
      }
      if (c === "'" || c === '"' || c === "`") { tStack.push(c); continue; }
      if (c === open) depth += 1;
      else if (c === close) {
        depth -= 1;
        if (depth === 0 && i < s.length - 1) return false;
      }
    }
    return depth === 0;
  };

  const findLocalVarInit = (src, varName, maxOffset = -1) => {
    const re = new RegExp(`\\b(?:const|let|var)\\s+${varName}\\s*=\\s*`, "g");
    let best = null;
    let m;
    while ((m = re.exec(src)) !== null) {
      if (maxOffset >= 0 && m.index > maxOffset) break;
      best = m;
      if (maxOffset < 0) break;
    }
    if (!best) return null;
    const init = extractStmt(src, best.index + best[0].length);
    return { init: init.replace(/;\s*$/, "").trim(), offset: best.index };
  };

  // Verify a local variable only ever gets assigned/appended string literals
  // (e.g. `let cls = "diff-line"; cls += " diff-add";`).
  const isLiteralOnlyMutatedVar = (src, varName, varOffset) => {
    const mutRe = new RegExp(`\\b${varName}\\s*\\+?=\\s*([^;\\n]+)`, "g");
    mutRe.lastIndex = Math.max(0, varOffset);
    let m;
    let seen = 0;
    while ((m = mutRe.exec(src)) !== null && m.index - varOffset < 600) {
      seen += 1;
      const val = m[1].trim();
      if (!/^"(?:[^"\\]|\\.)*"$/.test(val) && !/^'(?:[^'\\]|\\.)*'$/.test(val)) return false;
    }
    return seen > 0;
  };

  // Validate every `arr.push(arg)` call in a local scope near `arrOffset`.
  const isSafePushedArray = (src, arrName, arrOffset, seenVars) => {
    const pushRe = new RegExp(`\\b${arrName}\\.push\\s*\\(`, "g");
    pushRe.lastIndex = Math.max(0, arrOffset);
    let count = 0;
    let m;
    while ((m = pushRe.exec(src)) !== null && m.index - arrOffset < 1500) {
      const start = m.index + m[0].length;
      let j = start, p = 1;
      const tStack = [];
      while (j < src.length && p > 0) {
        const c = src[j];
        const tm = tStack[tStack.length - 1];
        if (tm === "'" || tm === '"') { if (c === "\\") { j += 2; continue; } if (c === tm) tStack.pop(); j += 1; continue; }
        if (tm === "`") { if (c === "\\") { j += 2; continue; } if (c === "`") tStack.pop(); j += 1; continue; }
        if (c === "'" || c === '"' || c === "`") { tStack.push(c); j += 1; continue; }
        if (c === "(") p += 1;
        else if (c === ")") p -= 1;
        j += 1;
      }
      const arg = src.slice(start, j - 1).trim();
      count += 1;
      if (arg.includes("${")) {
        let ok = true;
        eachTopInterp(arg, (inner) => {
          if (!isSafeExpr(inner, src, seenVars, m.index)) ok = false;
        });
        if (!ok) return false;
      } else if (!isSafeExpr(arg, src, seenVars, m.index)) {
        return false;
      }
    }
    return count > 0;
  };

  // Validate that an expression (used as a `${...}` interpolation or a
  // fragment variable initializer) cannot inject unescaped HTML.
  const isSafeExpr = (rawExpr, src, seenVars = new Set(), nearOffset = -1) => {
    let expr = rawExpr.trim();
    if (!expr) return true;
    while (isBalancedWrapped(expr, "(", ")")) {
      expr = expr.slice(1, -1).trim();
    }
    // Pure single/double string literal
    if (/^"(?:[^"\\]|\\.)*"$/.test(expr) || /^'(?:[^'\\]|\\.)*'$/.test(expr)) {
      return true;
    }
    // Numeric literal
    if (/^-?\d+(?:\.\d+)?$/.test(expr)) return true;
    // Template literal: recursively validate EVERY `${...}` inside it.
    if (expr.startsWith("`") && expr.endsWith("`")) {
      let ok = true;
      eachTopInterp(expr, (inner) => {
        if (!isSafeExpr(inner, src, seenVars, nearOffset)) ok = false;
      });
      // Ensure this was a single template literal, not ``a` + `b``
      const plusCheck = splitTopPlus(expr);
      if (!plusCheck && ok) return true;
    }
    // Top-level ternary: BOTH branches must be safe.
    const tern = splitTopTernary(expr);
    if (tern) {
      return isSafeExpr(tern.thenExpr, src, seenVars, nearOffset) && isSafeExpr(tern.elseExpr, src, seenVars, nearOffset);
    }
    // Top-level `+` concatenation: EVERY operand must be safe.
    const plusParts = splitTopPlus(expr);
    if (plusParts) {
      return plusParts.every((p) => isSafeExpr(p, src, seenVars, nearOffset));
    }
    // Known safe direct wrapper call (single call expression, balanced parens)
    if (isSafeCall(expr)) return true;
    // `.trim()` on a safe expression
    const trimmed = expr.replace(/\.trim\s*\(\s*\)$/, "");
    if (trimmed !== expr) return isSafeExpr(trimmed, src, seenVars, nearOffset);
    // `arr.join("...")` where `arr` is initialized as `[]` and every `.push()` is safe
    const joinMatch = expr.match(/^([A-Za-z_$][\w$]*)\.join\(["'][^"']*["']\)$/);
    if (joinMatch) {
      const found = findLocalVarInit(src, joinMatch[1], nearOffset);
      if (found && found.init === "[]") {
        return isSafePushedArray(src, joinMatch[1], found.offset, seenVars);
      }
    }
    // Hardcoded numeric/string array `.map((n) => ...).join("")`
    const litMapMatch = expr.match(/^\[[\d,\s"'`]+\]\.map\(\(\s*([A-Za-z_$][\w$]*)\s*\)\s*=>\s*([\s\S]+)\)\.join\(["'][^"']*["']\)$/);
    if (litMapMatch) {
      const nextVars = new Set(seenVars);
      nextVars.add(`__SAFE_LIT__:${litMapMatch[1]}`);
      return isSafeExpr(litMapMatch[2], src, nextVars, nearOffset);
    }
    // Top-level `||` fallback (e.g. `Number(s.step_no) || 0`): BOTH sides must be safe.
    if (expr.includes("||") && !splitTopTernary(expr)) {
      let paren = 0, bracket = 0, brace = 0;
      const parts = [];
      let start = 0;
      for (let i = 0; i < expr.length; i += 1) {
        const c = expr[i];
        if (c === "(") paren += 1;
        else if (c === ")") paren -= 1;
        else if (c === "[") bracket += 1;
        else if (c === "]") bracket -= 1;
        else if (c === "{") brace += 1;
        else if (c === "}") brace -= 1;
        else if (c === "|" && expr[i + 1] === "|" && paren === 0 && bracket === 0 && brace === 0) {
          parts.push(expr.slice(start, i).trim());
          start = i + 2;
          i += 1;
        }
      }
      if (parts.length) {
        parts.push(expr.slice(start).trim());
        return parts.every((p) => isSafeExpr(p, src, seenVars, nearOffset));
      }
    }
    // Any `.map(...).join(...)` expression: recursively verify every `${...}`
    // inside the `.map(...)` callback!
    if (/\.map\s*\(/.test(expr) && /\.join\s*\(\s*["'][^"']*["']\s*\)$/.test(expr)) {
      let allOk = true;
      let sawInterp = false;
      eachTopInterp(expr, (inner) => {
        sawInterp = true;
        if (!isSafeExpr(inner, src, seenVars, nearOffset)) allOk = false;
      });
      if (sawInterp) return allOk;
    }
    // Direct numeric coercion / Math calls / `.length`
    if (/^Number\s*\(/.test(expr) && isBalancedWrapped(expr.slice(expr.indexOf("(")), "(", ")")) {
      return true;
    }
    if (/^Math\.(?:max|min|round|floor|ceil|trunc|abs)\s*\(/.test(expr) && isBalancedWrapped(expr.slice(expr.indexOf("(")), "(", ")")) {
      return true;
    }
    if (expr.endsWith(".length") && !/^[A-Za-z_$][\w$]*$/.test(expr)) {
      const prefix = expr.slice(0, -".length".length);
      if (/^[A-Za-z_$(][\w$?.()\[\]\s|&=>!'"`:]*$/.test(prefix)) return true;
    }
    // Proven safe static-enum class property (`info.cls`, `icon.cls`, `meta.keyLabel`)
    if (SAFE_STATIC_ENUM_PROPS.has(expr)) return true;
    // Explicit safe numeric indices (`fIdx`, `qIdx`, `idx`, `lvl`) or literal map param
    if (SAFE_NUMERIC_IDS.has(expr) || seenVars.has(`__SAFE_LIT__:${expr}`)) return true;
    // Local variable identifier: verify its initializer in the same file.
    if (/^[A-Za-z_$][\w$]*$/.test(expr)) {
      if (seenVars.has(expr)) return false;
      const found = findLocalVarInit(src, expr, nearOffset);
      if (!found) return false;
      const { init, offset } = found;
      const nextSeen = new Set(seenVars);
      nextSeen.add(expr);
      // Handle `let cls = "diff-line"; cls += " diff-add";`
      if (/^"(?:[^"\\]|\\.)*"$|^'(?:[^'\\]|\\.)*'$/.test(init)) {
        return isLiteralOnlyMutatedVar(src, expr, offset);
      }
      // Handle `.map(...).join("")` fragment builders where every template
      // interpolation inside the builder passes `isSafeExpr`.
      if (/\.map\s*\(/.test(init) && /\.join\s*\(/.test(init)) {
        let allOk = true;
        let sawInterp = false;
        eachTopInterp(init, (inner) => {
          sawInterp = true;
          if (!isSafeExpr(inner, src, nextSeen, offset + init.length)) allOk = false;
        });
        if (sawInterp) return allOk;
      }
      // Handle numeric clamping pattern: `Number.isFinite(...) ? Math.max(...) : 0`
      if (/^Number\.isFinite\s*\(/.test(init)) {
        const t = splitTopTernary(init);
        if (t && isSafeExpr(t.thenExpr, src, nextSeen, offset) && isSafeExpr(t.elseExpr, src, nextSeen, offset)) {
          return true;
        }
      }
      return isSafeExpr(init, src, nextSeen, Math.max(nearOffset, offset + init.length));
    }
    return false;
  };

  for (const file of files) {
    const src = fs.readFileSync(path.join(jsDir, file), "utf-8");
    const lines = src.split("\n");
    for (let i = 0; i < lines.length; i += 1) {
      SINK_RE.lastIndex = 0;
      let m;
      while ((m = SINK_RE.exec(lines[i])) !== null) {
      // Compute absolute offset of the sink match within `src`.
      const lineStartOffset = lines.slice(0, i).reduce((acc, l) => acc + l.length + 1, 0);
      const matchOffset = lineStartOffset + m.index;
      const stmt = extractStmt(src, matchOffset);
      // Strip sink prefix and (for insertAdjacentHTML) the closing `)`.
      const isInsertAdj = /^insertAdjacentHTML\s*\(/.test(stmt);
      const isDocWrite = /^document\.write(?:ln)?\s*\(|^createContextualFragment\s*\(/.test(stmt);
      let rhs = stmt
        .replace(/^(?:\.innerHTML\s*\+?=|\.outerHTML\s*=|\.srcdoc\s*=|insertAdjacentHTML\s*\(\s*["'][^"']*["']\s*,|document\.write(?:ln)?\s*\(|createContextualFragment\s*\()/, "")
        .replace(/;\s*$/, "")
        .trim();
      if ((isInsertAdj || isDocWrite) && rhs.endsWith(")")) rhs = rhs.slice(0, -1).trim();
      // Clearing (`= ""`) and static literals (no `${` interpolation) are fine.
      if (/^""$|^''$/.test(rhs)) continue;
      const stmtEndOffset = matchOffset + stmt.length;
      if (!rhs.includes("${")) {
        if (/^`(?:[^`\\]|\\.)*`$/.test(rhs) || /^"(?:[^"\\]|\\.)*"$/.test(rhs) || /^'(?:[^'\\]|\\.)*'$/.test(rhs)) {
          continue;
        }
        if (!isSafeExpr(rhs, src, new Set(), stmtEndOffset)) {
          offenders.push(`${file}:${i + 1}: unverified sink rhs: ${rhs.replace(/\s+/g, " ").slice(0, 100)}`);
        }
        continue;
      }
      // Verify EVERY top-level `${...}` interpolation individually.
      eachTopInterp(rhs, (content) => {
        if (!isSafeExpr(content, src, new Set(), stmtEndOffset)) {
          offenders.push(`${file}:${i + 1}: unsafe interpolation \${${content.trim().replace(/\s+/g, " ").slice(0, 90)}}`);
        }
      });
      }
    }
  }
  assert.deepEqual(
    offenders,
    [],
    `HTML sink sites with unescaped or unverified interpolations:\n${offenders.join("\n")}`
  );
});

test("vendored DOMPurify 3.2.4 powers Agy.sanitizeHtml and strips active XSS payloads", () => {
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    url: "https://agy.local/",
    runScripts: "outside-only",
  });
  const purifySrc = fs.readFileSync(path.resolve("app/static/vendor/purify.min.js"), "utf-8");
  const coreSrc = fs.readFileSync(path.resolve("app/static/js/core.js"), "utf-8");
  const mdSrc = fs.readFileSync(path.resolve("app/static/js/markdown.js"), "utf-8");
  dom.window.eval(purifySrc);
  dom.window.eval(coreSrc);
  dom.window.eval(mdSrc);

  const { sanitizeHtml, setSafeHtml, renderMarkdown, iconSvg } = dom.window.Agy;
  assert.ok(dom.window.DOMPurify && dom.window.DOMPurify.isSupported, "DOMPurify must load");

  const dirty = [
    '<script>alert("xss")</script>',
    '<img src="x" onerror="alert(1)">',
    '<svg onload="alert(1)"><circle r="5"/></svg>',
    '<iframe srcdoc="<script>alert(1)</script>"></iframe>',
    '<a href="javascript:alert(1)">bad</a>',
    '<form action="https://evil.test"><input name="pw"></form>',
    '<p>safe <strong>text</strong></p>',
  ].join("");

  const clean = sanitizeHtml(dirty);
  assert.ok(!/<script/i.test(clean), `script leaked: ${clean}`);
  assert.ok(!/<iframe/i.test(clean), `iframe leaked: ${clean}`);
  assert.ok(!/<form/i.test(clean), `form leaked: ${clean}`);
  assert.ok(!/\son[a-z]+\s*=/i.test(clean), `event handler leaked: ${clean}`);
  assert.ok(!/javascript:/i.test(clean), `javascript: URL leaked: ${clean}`);
  assert.ok(clean.includes("safe <strong>text</strong>"), `safe markup stripped: ${clean}`);

  // Inline UI icon SVG + rendered markdown links/tables survive intact.
  const safeUi = `${iconSvg("bolt")}${renderMarkdown("See [docs](https://example.com) and `code`.")}`;
  const el = dom.window.document.createElement("div");
  setSafeHtml(el, safeUi);
  assert.ok(el.querySelector("svg.agy-ic-bolt"), "UI SVG icon must survive DOMPurify");
  const link = el.querySelector("a");
  assert.equal(link?.getAttribute("href"), "https://example.com");
  assert.equal(link?.getAttribute("target"), "_blank");
  assert.equal(link?.getAttribute("rel"), "noopener noreferrer");
});

test("Agy.sanitizeHtml fails closed when DOMPurify is missing or unsupported", () => {
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    url: "https://agy.local/",
    runScripts: "outside-only",
  });
  const coreSrc = fs.readFileSync(path.resolve("app/static/js/core.js"), "utf-8");
  dom.window.eval(coreSrc);
  const { sanitizeHtml } = dom.window.Agy;
  const payload = '<img src="x" onerror="alert(1)">';
  const out = sanitizeHtml(payload);
  assert.ok(!out.includes("<img"), `fail-closed must escape raw tags: ${out}`);
  assert.ok(out.includes("&lt;img"), `expected HTML-escaped output: ${out}`);

  dom.window.DOMPurify = { isSupported: false, sanitize: () => payload };
  const out2 = sanitizeHtml(payload);
  assert.ok(!out2.includes("<img"), `unsupported DOMPurify must fail closed: ${out2}`);
});

test("Agy.api enforces default timeout and respects timeoutMs override", async () => {
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    url: "https://agy.local/",
    runScripts: "outside-only",
  });
  dom.window.fetch = (_url, opts) =>
    new Promise((_resolve, reject) => {
      if (opts?.signal) {
        opts.signal.addEventListener("abort", () => {
          reject(opts.signal.reason || new Error("aborted"));
        });
      }
    });
  const coreSrc = fs.readFileSync(path.resolve("app/static/js/core.js"), "utf-8");
  dom.window.eval(coreSrc);
  await assert.rejects(
    () => dom.window.Agy.api("/api/health", { timeoutMs: 25 }),
    /timed out|abort/i
  );
});