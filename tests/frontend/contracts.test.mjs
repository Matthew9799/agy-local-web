import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";

function loadContracts(apiImpl) {
  const calls = [];
  const sandbox = {
    window: null,
    Agy: {
      api: async (url, opts) => {
        calls.push({ url, opts });
        return apiImpl ? apiImpl(url, opts) : { ok: true };
      },
    },
  };
  sandbox.window = sandbox;
  sandbox.window.Agy = sandbox.Agy;
  const code = fs.readFileSync(path.resolve("app/static/js/contracts.js"), "utf-8");
  vm.runInNewContext(code, sandbox, { filename: "contracts.js" });
  return { Agy: sandbox.window.Agy, calls };
}

test("Contracts.validateContract accepts valid request payloads", () => {
  const { Agy } = loadContracts();
  const res = Agy.Contracts.validateContract("PatchConversationReq", {
    title: "Hello",
    pinned: true,
    mcp_servers: ["web_search"],
  });
  assert.equal(res.title, "Hello");
  assert.equal(res.pinned, true);

  const note = Agy.Contracts.validateContract("PutResumeNoteReq", {
    note: "continue here",
  });
  assert.equal(note.note, "continue here");
});

test("Contracts.validateContract rejects missing required fields", () => {
  const { Agy } = loadContracts();
  assert.throws(
    () => Agy.Contracts.validateContract("PutResumeNoteReq", {}),
    /missing required field 'note'/
  );
  assert.throws(
    () => Agy.Contracts.validateContract("WriteFileReq", { path: "a.txt" }),
    /missing required field 'content'/
  );
});

test("Contracts.validateContract rejects wrong types and unknown keys", () => {
  const { Agy } = loadContracts();
  assert.throws(
    () => Agy.Contracts.validateContract("CreateScheduleReq", { enabled: "yes" }),
    /expected bool/
  );
  assert.throws(
    () => Agy.Contracts.validateContract("PutSubagentSettingsReq", { max_parallel: 2.5 }),
    /expected int/
  );
  assert.throws(
    () => Agy.Contracts.validateContract("PatchConversationReq", { mcp_servers: [123] }),
    /expected string\[\]/
  );
  assert.throws(
    () => Agy.Contracts.validateContract("PatchConversationReq", { typo_field: true }),
    /unexpected unknown field 'typo_field'/
  );
  assert.throws(
    () => Agy.Contracts.validateContract("ForkConversationReq", { up_to_message_id: "m1" }),
    /unexpected unknown field 'up_to_message_id'/
  );
  assert.throws(
    () => Agy.Contracts.validateContract("NonExistentReq", {}),
    /Unknown contract/
  );
});

test("typedApi validates before calling Agy.api and serializes body", async () => {
  const { Agy, calls } = loadContracts();
  await assert.rejects(
    async () => Agy.typedApi("PutResumeNoteReq", "/api/conversations/c1/resume-note", { note: 42 }),
    /expected string/
  );
  assert.equal(calls.length, 0, "Agy.api must not be called when contract validation fails");

  await Agy.typedApi("PutResumeNoteReq", "/api/conversations/c1/resume-note", { note: "ok" }, { method: "PUT" });
  assert.equal(calls.length, 1);
  assert.equal(calls[0].url, "/api/conversations/c1/resume-note");
  assert.equal(calls[0].opts.method, "PUT");
  assert.equal(calls[0].opts.body, JSON.stringify({ note: "ok" }));
});

test("ratchet: Agy.typedApi adoption and cap on raw untyped JSON mutations", () => {
  const jsDir = path.resolve("app/static/js");
  const files = fs.readdirSync(jsDir).filter((f) => f.endsWith(".js") && f !== "contracts.js");
  let typedCalls = 0;
  let rawJsonMutations = 0;
  const rawRe = /\bapi\([^;\n]*JSON\.stringify/g;
  for (const f of files) {
    const src = fs.readFileSync(path.join(jsDir, f), "utf-8");
    typedCalls += (src.match(/Agy\.typedApi\(/g) || []).length;
    rawJsonMutations += (src.match(rawRe) || []).length;
  }
  assert.ok(
    typedCalls >= 13,
    `expected >= 13 Agy.typedApi call sites in app/static/js/, got ${typedCalls}`
  );
  assert.ok(
    rawJsonMutations <= 11,
    `raw untyped api(... JSON.stringify) count in app/static/js/ regressed to ${rawJsonMutations} (ceiling: 11); use Agy.typedApi instead`
  );
});
