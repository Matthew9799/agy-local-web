/* Shared API & DB Data Contracts — AUTO-GENERATED from src/contracts.rs.
* DO NOT EDIT BY HAND. Run: make gen-contracts
* Enforced byte-for-byte by tests/test_contracts.rs. */
(() => {
"use strict";
const Agy = (window.Agy = window.Agy || {});

// Shared type vocabulary: "string" | "bool" | "int" | "float" | "string[]" | "object" | "array" | "any"
const CONTRACT_SPECS = Object.freeze({
    ChatReq: {
      compact: { ty: "bool", required: false },
      context_conversation_ids: { ty: "string[]", required: false },
      force_compact: { ty: "bool", required: false },
      message: { ty: "string", required: false },
      prompt: { ty: "string", required: false },
    },
    ConnectionConfigReq: {
      api_key: { ty: "string", required: false },
      base_url: { ty: "string", required: false },
      clear_api_key: { ty: "bool", required: false },
      compaction_token_threshold: { ty: "int", required: false },
      extra_headers: { ty: "any", required: false },
      label: { ty: "string", required: false },
      lms2_proxy_url: { ty: "string", required: false },
      lms_proxy_url: { ty: "string", required: false },
      model: { ty: "string", required: false },
      proxy_mode: { ty: "string", required: false },
      strata_host: { ty: "string", required: false },
      strata_mac: { ty: "string", required: false },
      strata_port: { ty: "int", required: false },
      type: { ty: "string", required: false },
      wol_broadcasts: { ty: "string[]", required: false },
      wol_enabled: { ty: "bool", required: false },
    },
    ConversationRow: {
      allow_all_tools: { ty: "bool", required: true },
      allow_outside_reads: { ty: "bool", required: true },
      backend: { ty: "string", required: true },
      context_used: { ty: "int", required: true },
      created_at: { ty: "float", required: true },
      id: { ty: "string", required: true },
      lightweight: { ty: "bool", required: true },
      mcp_servers: { ty: "string[]", required: true },
      model: { ty: "string", required: true },
      owner_username: { ty: "string", required: true },
      persona_id: { ty: "string", required: true },
      pinned: { ty: "bool", required: true },
      proxy_mode: { ty: "string", required: true },
      reasoning_level: { ty: "string", required: true },
      review_file_edits: { ty: "bool", required: true },
      sdk_conversation_id: { ty: "string", required: false },
      summary: { ty: "string", required: true },
      summary_updated_at: { ty: "float", required: true },
      title: { ty: "string", required: true },
      updated_at: { ty: "float", required: true },
      workspace: { ty: "string", required: true },
    },
    CreateConversationReq: {
      allow_all_tools: { ty: "bool", required: false },
      allow_outside_reads: { ty: "bool", required: false },
      backend: { ty: "string", required: false },
      lightweight: { ty: "bool", required: false },
      mcp_servers: { ty: "string[]", required: false },
      model: { ty: "string", required: false },
      persona_id: { ty: "string", required: false },
      proxy_mode: { ty: "string", required: false },
      reasoning_level: { ty: "string", required: false },
      review_file_edits: { ty: "bool", required: false },
      title: { ty: "string", required: false },
      workspace: { ty: "string", required: false },
    },
    CreateScheduleReq: {
      backend: { ty: "string", required: false },
      cron: { ty: "string", required: false },
      cron_expr: { ty: "string", required: false },
      enabled: { ty: "bool", required: false },
      name: { ty: "string", required: false },
      persona_id: { ty: "string", required: false },
      prompt: { ty: "string", required: false },
      steps: { ty: "array", required: false },
      workspace: { ty: "string", required: false },
    },
    CreateSubagentBatchReq: {
      items: { ty: "array", required: false },
      max_parallel: { ty: "int", required: false },
      tasks: { ty: "array", required: false },
    },
    CreateSubagentReq: {
      batch_id: { ty: "string", required: false },
      model: { ty: "string", required: false },
      prompt: { ty: "string", required: false },
      read_only: { ty: "bool", required: false },
      role: { ty: "string", required: false },
      title: { ty: "string", required: false },
      workspace: { ty: "string", required: false },
    },
    CreateWfTemplateReq: {
      name: { ty: "string", required: false },
      steps: { ty: "array", required: false },
    },
    CreateWorkflowReq: {
      steps: { ty: "array", required: false },
      title: { ty: "string", required: false },
    },
    Fail2BanUnbanReq: {
      ip: { ty: "string", required: false },
      jail: { ty: "string", required: false },
    },
    ForkConversationReq: {
      message_id: { ty: "string", required: false },
    },
    LaunchWfTemplateReq: {
      conversation_id: { ty: "string", required: false },
    },
    McpScanDirsReq: {
      dirs: { ty: "string[]", required: false },
      scan_dirs: { ty: "string[]", required: false },
    },
    MessageRow: {
      content: { ty: "string", required: true },
      conversation_id: { ty: "string", required: true },
      created_at: { ty: "float", required: true },
      hidden: { ty: "bool", required: true },
      id: { ty: "string", required: true },
      role: { ty: "string", required: true },
      segments: { ty: "array", required: true },
      seq: { ty: "int", required: true },
      status: { ty: "string", required: true },
      thoughts: { ty: "string", required: true },
      tools: { ty: "array", required: true },
      usage: { ty: "object", required: true },
    },
    ModelReasoningCapsRow: {
      base_url: { ty: "string", required: true },
      capabilities: { ty: "object", required: true },
      default_reasoning_level: { ty: "string", required: true },
      key: { ty: "string", required: true },
      model: { ty: "string", required: true },
      native_reasoning_effort: { ty: "bool", required: true },
      provider_type: { ty: "string", required: true },
      reasoning_effort_rejected: { ty: "string[]", required: true },
      reasoning_levels: { ty: "string[]", required: true },
      source: { ty: "string", required: true },
      supports_thinking_toggle: { ty: "bool", required: true },
      updated_at: { ty: "float", required: true },
    },
    OpsRunScriptReq: {
      name: { ty: "string", required: false },
      script: { ty: "string", required: false },
    },
    PasskeyLoginBeginReq: {
      username: { ty: "string", required: false },
    },
    PasskeyLoginCompleteReq: {
      challenge_id: { ty: "string", required: false },
      credential: { ty: "object", required: false },
      username: { ty: "string", required: false },
    },
    PasskeyRegBeginReq: {
      current_password: { ty: "string", required: false },
      password: { ty: "string", required: false },
      totp_code: { ty: "string", required: false },
    },
    PasskeyRegCompleteReq: {
      credential: { ty: "object", required: false },
      name: { ty: "string", required: false },
    },
    PatchAutoResumeReq: {
      enabled: { ty: "bool", required: false },
    },
    PatchConversationReq: {
      allow_all_tools: { ty: "bool", required: false },
      allow_outside_reads: { ty: "bool", required: false },
      backend: { ty: "string", required: false },
      lightweight: { ty: "bool", required: false },
      mcp_servers: { ty: "string[]", required: false },
      model: { ty: "string", required: false },
      persona_id: { ty: "string", required: false },
      pinned: { ty: "bool", required: false },
      proxy_mode: { ty: "string", required: false },
      reasoning_level: { ty: "string", required: false },
      review_file_edits: { ty: "bool", required: false },
      title: { ty: "string", required: false },
      workspace: { ty: "string", required: false },
    },
    PatchScheduleReq: {
      backend: { ty: "string", required: false },
      cron: { ty: "string", required: false },
      cron_expr: { ty: "string", required: false },
      enabled: { ty: "bool", required: false },
      name: { ty: "string", required: false },
      persona_id: { ty: "string", required: false },
      prompt: { ty: "string", required: false },
      steps: { ty: "array", required: false },
      workspace: { ty: "string", required: false },
    },
    PatchSkillReq: {
      content: { ty: "string", required: false },
      description: { ty: "string", required: false },
      enabled: { ty: "bool", required: false },
    },
    PatchWfTemplateReq: {
      name: { ty: "string", required: false },
      steps: { ty: "array", required: false },
    },
    PushKeysDto: {
      auth: { ty: "string", required: true },
      p256dh: { ty: "string", required: true },
    },
    PushSubscribeReq: {
      endpoint: { ty: "string", required: true },
      keys: { ty: "object", required: false },
    },
    PushUnsubscribeReq: {
      endpoint: { ty: "string", required: false },
    },
    PutResumeNoteReq: {
      note: { ty: "string", required: true },
    },
    PutSubagentSettingsReq: {
      enabled: { ty: "bool", required: false },
      max_parallel: { ty: "int", required: false },
      native_enabled: { ty: "bool", required: false },
      orchestrator_only: { ty: "bool", required: false },
    },
    RefreshSummaryReq: {
      force: { ty: "bool", required: false },
    },
    ResolveApprovalReq: {
      allow: { ty: "bool", required: false },
      approved: { ty: "bool", required: false },
    },
    ResolveQuestionReq: {
      answer: { ty: "any", required: false },
      answers: { ty: "any", required: false },
      skip: { ty: "bool", required: false },
      skipped: { ty: "bool", required: false },
      text: { ty: "string", required: false },
    },
    ScheduleRow: {
      backend: { ty: "string", required: true },
      created_at: { ty: "float", required: true },
      cron_expr: { ty: "string", required: true },
      enabled: { ty: "bool", required: true },
      id: { ty: "string", required: true },
      last_conversation_id: { ty: "string", required: false },
      last_output: { ty: "string", required: true },
      last_run_at: { ty: "float", required: false },
      last_status: { ty: "string", required: true },
      name: { ty: "string", required: true },
      next_run_at: { ty: "float", required: false },
      persona_id: { ty: "string", required: true },
      prompt: { ty: "string", required: true },
      steps: { ty: "array", required: true },
      steps_json: { ty: "string", required: true },
      workflow_id: { ty: "string", required: true },
      workspace: { ty: "string", required: true },
    },
    SteerTextReq: {
      text: { ty: "string", required: false },
    },
    StrataLoadReq: {
      idle_unload_minutes: { ty: "int", required: false },
      model: { ty: "string", required: false },
    },
    StrataUnloadReq: {
      model: { ty: "string", required: false },
    },
    TerminalRunReq: {
      command: { ty: "string", required: false },
      cwd: { ty: "string", required: false },
    },
    WriteFileReq: {
      content: { ty: "string", required: true },
      path: { ty: "string", required: true },
    },
  });

function matchesType(val, ty) {
if (ty === "any") return true;
if (ty === "string") return typeof val === "string";
if (ty === "bool") return typeof val === "boolean";
if (ty === "int") return typeof val === "number" && Number.isInteger(val);
if (ty === "float") return typeof val === "number" && Number.isFinite(val);
if (ty === "array") return Array.isArray(val);
if (ty === "string[]") return Array.isArray(val) && val.every((x) => typeof x === "string");
if (ty === "object") return val !== null && typeof val === "object" && !Array.isArray(val);
return false;
}

function validateContract(name, obj, opts = {}) {
const spec = CONTRACT_SPECS[name];
if (!spec) throw new TypeError(`Unknown contract: ${name}`);
if (!obj || typeof obj !== "object" || Array.isArray(obj)) {
throw new TypeError(`Contract ${name}: expected plain object`);
}
const allowUnknown = Boolean(opts.allowUnknown);
for (const [field, rule] of Object.entries(spec)) {
const val = obj[field];
if (val === undefined || val === null) {
if (rule.required) {
throw new TypeError(`Contract ${name}: missing required field '${field}' (${rule.ty})`);
}
continue;
}
if (!matchesType(val, rule.ty)) {
throw new TypeError(`Contract ${name}: field '${field}' expected ${rule.ty}, got ${Array.isArray(val) ? "array" : typeof val}`);
}
}
if (!allowUnknown) {
for (const k of Object.keys(obj)) {
if (!(k in spec)) {
throw new TypeError(`Contract ${name}: unexpected unknown field '${k}'`);
}
}
}
return obj;
}

function typedApi(contractName, path, payload, opts = {}) {
const checked = validateContract(contractName, payload, opts);
return Agy.api(path, {
...opts,
body: JSON.stringify(checked),
});
}

Agy.Contracts = Object.freeze({
SPECS: CONTRACT_SPECS,
matchesType,
validateContract,
});
Agy.typedApi = typedApi;
})();
