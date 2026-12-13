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

test("regressions: uploadAttachments unwraps Rust {ok, files} and viewer blocks unsafe URLs", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const { Agy } = ctx.window;

    ctx.setRoute("POST /api/uploads", () =>
      okJson({
        ok: true,
        files: [
          {
            filename: "deadbeef_notes.txt",
            original_name: "notes.txt",
            path: "/data/uploads/deadbeef_notes.txt",
            size: 42,
            is_image: false,
            extracted_text: "hello from rust",
            preview_url: "/api/uploads/deadbeef_notes.txt/preview",
            url: "/api/uploads/deadbeef_notes.txt",
          },
        ],
      })
    );

    const file = new ctx.window.File(["hello from rust"], "notes.txt", { type: "text/plain" });
    await Agy.uploadAttachments([file]);
    assert.equal(Agy.state.attachments.length, 1);
    assert.equal(Agy.state.attachments[0].name, "notes.txt");
    assert.equal(Agy.state.attachments[0].stored_name, "deadbeef_notes.txt");
    assert.equal(Agy.state.attachments[0].text, "hello from rust");

    assert.equal(Agy.isSafeAssetUrl("javascript:alert(1)"), false);
    assert.equal(Agy.isSafeAssetUrl("//evil.example/x"), false);
    assert.equal(Agy.isSafeAssetUrl("/api/uploads/deadbeef_notes.txt"), true);

    await Agy.openUploadViewer({
      name: "evil.pdf",
      is_pdf: true,
      url: "javascript:alert(1)",
      preview_url: "javascript:alert(1)",
    });
    const uvBody = ctx.document.getElementById("uv-body");
    assert.equal(uvBody.querySelector("iframe"), null, "unsafe PDF url must never render in iframe");
  } finally {
    ctx.cleanup();
  }
});

test("regressions: markdown strips NUL placeholders and keeps link URL underscores intact", async () => {
  const ctx = mountApp({ authed: true });
  try {
    await ctx.flush(8);
    const { Agy } = ctx.window;
    const rendered = Agy.renderMarkdown("\u0000CODE0\u0000 and [spec](https://example.com/a_b_c)");
    assert.ok(!rendered.includes("\u0000"), "NUL bytes must be stripped");
    assert.ok(rendered.includes('href="https://example.com/a_b_c"'), `URL underscores corrupted: ${rendered}`);
    assert.ok(!rendered.includes("<em>b</em>"), `emphasis corrupted URL: ${rendered}`);
  } finally {
    ctx.cleanup();
  }
});

test("regressions: readSseFrames parses CRLF/multiline/EOF and purgeSensitiveClientState preserves #empty-state", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const { Agy } = ctx.window;
    const rawSse =
      'event: text\r\ndata: {"part":1}\r\n\r\n' +
      'event: custom\r\ndata: line1\r\ndata: line2\r\n\r\n' +
      'event: done\r\ndata: {"ok":true}';
    const bytes = new TextEncoder().encode(rawSse);
    let readCount = 0;
    const fakeRes = {
      ok: true,
      status: 200,
      body: {
        getReader: () => ({
          read: async () => (readCount++ === 0 ? { done: false, value: bytes } : { done: true, value: undefined }),
        }),
      },
    };
    const seen = [];
    await Agy.readSseFrames(fakeRes, (ev, data) => seen.push([ev, data]));
    assert.deepEqual(seen, [
      ["text", '{"part":1}'],
      ["custom", "line1\nline2"],
      ["done", '{"ok":true}'],
    ]);

    globalThis.localStorage.setItem("agy_boot_cache_v1", "secret");
    globalThis.localStorage.setItem("agy_last_cid", "c1");
    globalThis.localStorage.setItem("agy_draft_c1", "draft");
    globalThis.localStorage.setItem("agy_fc_c1_m1", "1");
    Agy.purgeSensitiveClientState();
    assert.equal(globalThis.localStorage.getItem("agy_boot_cache_v1"), null);
    assert.equal(globalThis.localStorage.getItem("agy_last_cid"), null);
    assert.equal(globalThis.localStorage.getItem("agy_draft_c1"), null);
    assert.equal(globalThis.localStorage.getItem("agy_fc_c1_m1"), null);
    assert.ok(ctx.document.getElementById("empty-state"), "#empty-state must remain attached inside #messages");
  } finally {
    ctx.cleanup();
  }
});

test("regressions: openFilePreview disables editing on partial chunks to prevent truncation overwrites", async () => {
  const ctx = mountApp({ authed: true, initialCid: "c1" });
  try {
    await ctx.flush(10);
    const { Agy } = ctx.window;
    let writeCalled = false;
    ctx.setRoute("GET /api/files/read?path=%2Fworkspace%2Fbig.txt&offset_line=1&limit_lines=400", () =>
      okJson({
        path: "/workspace/big.txt",
        binary: false,
        content: "line 1\n",
        offset_line: 1,
        end_line: 400,
        total_lines: 900,
        size: 10000,
        has_more: true,
      })
    );
    ctx.setRoute("PUT /api/files/write", () => {
      writeCalled = true;
      return okJson({ ok: true });
    });

    await Agy.openFilePreview("/workspace/big.txt", 1, false);
    assert.ok(ctx.document.getElementById("btn-preview-edit").classList.contains("hidden"), "edit button must hide on partial chunks");
    Agy.setFileEditMode(true);
    assert.ok(ctx.document.getElementById("preview-editor").classList.contains("hidden"), "editor must stay closed on partial chunk");
    await Agy.saveEditedFile();
    assert.equal(writeCalled, false, "partial chunk save must be refused");
  } finally {
    ctx.cleanup();
  }
});
