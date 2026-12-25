/* Shared API & DB Data Contracts (synced 1:1 with src/contracts.rs — enforced by tests/test_contracts.rs). */
(() => {
  "use strict";
  const Agy = (window.Agy = window.Agy || {});

  // Canonical field specs: { [ContractName]: { [field]: { ty, required } } }
  // Shared type vocabulary: "string" | "bool" | "int" | "float" | "string[]" | "object" | "array" | "any"
  const CONTRACT_SPECS = Object.freeze({
    ChatReq: {
      prompt: { ty: "string", required: false },
      message: { ty: "string", required: false },
      force_compact: { ty: "bool", required: false },
      compact: { ty: "bool", required: false },
      context_conversation_ids: { ty: "string[]", required: false },
    },
    CreateConversationReq: {
      title: { ty: "string", required: false },
      workspace: { ty: "string", required: false },
      proxy_mode: { ty: "string", required: false },
      backend: { ty: "string", required: false },
      model: { ty: "string", required: false },
      persona_id: { ty: "string", required: false },
      lightweight: { ty: "bool", required: false },
      allow_all_tools: { ty: "bool", required: false },
      allow_outside_reads: { ty: "bool", required: false },
      review_file_edits: { ty: "bool", required: false },
      mcp_servers: { ty: "string[]", required: false },
      reasoning_level: { ty: "string", required: false },
    },
    RefreshSummaryReq: {
      force: { ty: "bool", required: false },
    },
    ForkConversationReq: {
      message_id: { ty: "string", required: false },
    },
    PasskeyRegBeginReq: {
      current_password: { ty: "string", required: false },
      password: { ty: "string", required: false },
    },
    StrataLoadReq: {
      model: { ty: "string", required: false },
      idle_unload_minutes: { ty: "int", required: false },
    },
    StrataUnloadReq: {
      model: { ty: "string", required: false },
    },
    PatchConversationReq: {
      title: { ty: "string", required: false },
      workspace: { ty: "string", required: false },
      proxy_mode: { ty: "string", required: false },
      backend: { ty: "string", required: false },
      model: { ty: "string", required: false },
      persona_id: { ty: "string", required: false },
      lightweight: { ty: "bool", required: false },
      pinned: { ty: "bool", required: false },
      allow_all_tools: { ty: "bool", required: false },
      allow_outside_reads: { ty: "bool", required: false },
      review_file_edits: { ty: "bool", required: false },
      mcp_servers: { ty: "string[]", required: false },
      reasoning_level: { ty: "string", required: false },
    },
    PutResumeNoteReq: {
      note: { ty: "string", required: true },
    },
    ResolveApprovalReq: {
      approved: { ty: "bool", required: false },
      allow: { ty: "bool", required: false },
    },
    ResolveQuestionReq: {
      skipped: { ty: "bool", required: false },
      skip: { ty: "bool", required: false },
      answers: { ty: "any", required: false },
      answer: { ty: "any", required: false },
      text: { ty: "string", required: false },
    },
    CreateScheduleReq: {
      name: { ty: "string", required: false },
      cron_expr: { ty: "string", required: false },
      cron: { ty: "string", required: false },
      prompt: { ty: "string", required: false },
      workspace: { ty: "string", required: false },
      backend: { ty: "string", required: false },
      persona_id: { ty: "string", required: false },
      enabled: { ty: "bool", required: false },
      steps: { ty: "array", required: false },
    },
    PatchScheduleReq: {
      name: { ty: "string", required: false },
      cron_expr: { ty: "string", required: false },
      cron: { ty: "string", required: false },
      prompt: { ty: "string", required: false },
      workspace: { ty: "string", required: false },
      backend: { ty: "string", required: false },
      persona_id: { ty: "string", required: false },
      enabled: { ty: "bool", required: false },
      steps: { ty: "array", required: false },
    },
    CreateWorkflowReq: {
      title: { ty: "string", required: false },
      steps: { ty: "array", required: false },
    },
    SteerTextReq: {
      text: { ty: "string", required: false },
    },
    CreateWfTemplateReq: {
      name: { ty: "string", required: false },
      steps: { ty: "array", required: false },
    },
    PatchWfTemplateReq: {
      name: { ty: "string", required: false },
      steps: { ty: "array", required: false },
    },
    LaunchWfTemplateReq: {
      conversation_id: { ty: "string", required: false },
    },
    PatchSkillReq: {
      description: { ty: "string", required: false },
      content: { ty: "string", required: false },
      enabled: { ty: "bool", required: false },
    },
    PutSubagentSettingsReq: {
      enabled: { ty: "bool", required: false },
      native_enabled: { ty: "bool", required: false },
      orchestrator_only: { ty: "bool", required: false },
      max_parallel: { ty: "int", required: false },
    },
    CreateSubagentReq: {
      prompt: { ty: "string", required: false },
      title: { ty: "string", required: false },
      batch_id: { ty: "string", required: false },
      role: { ty: "string", required: false },
      model: { ty: "string", required: false },
      workspace: { ty: "string", required: false },
      read_only: { ty: "bool", required: false },
    },
    CreateSubagentBatchReq: {
      items: { ty: "array", required: false },
      tasks: { ty: "array", required: false },
      max_parallel: { ty: "int", required: false },
    },
    Fail2BanUnbanReq: {
      jail: { ty: "string", required: false },
      ip: { ty: "string", required: false },
    },
    OpsRunScriptReq: {
      script: { ty: "string", required: false },
      name: { ty: "string", required: false },
    },
    PatchAutoResumeReq: {
      enabled: { ty: "bool", required: false },
    },
    PushSubscribeReq: {
      endpoint: { ty: "string", required: true },
      keys: { ty: "object", required: false },
    },
    PushUnsubscribeReq: {
      endpoint: { ty: "string", required: false },
    },
    McpScanDirsReq: {
      dirs: { ty: "string[]", required: false },
      scan_dirs: { ty: "string[]", required: false },
    },
    TerminalRunReq: {
      command: { ty: "string", required: false },
      cwd: { ty: "string", required: false },
    },
    WriteFileReq: {
      path: { ty: "string", required: true },
      content: { ty: "string", required: true },
    },
    PasskeyRegCompleteReq: {
      name: { ty: "string", required: false },
      credential: { ty: "object", required: false },
    },
    PasskeyLoginBeginReq: {
      username: { ty: "string", required: false },
    },
    PasskeyLoginCompleteReq: {
      username: { ty: "string", required: false },
      challenge_id: { ty: "string", required: false },
      credential: { ty: "object", required: false },
    },
    ConnectionConfigReq: {
      type: { ty: "string", required: false },
      base_url: { ty: "string", required: false },
      api_key: { ty: "string", required: false },
      clear_api_key: { ty: "bool", required: false },
      model: { ty: "string", required: false },
      label: { ty: "string", required: false },
      strata_host: { ty: "string", required: false },
      strata_port: { ty: "int", required: false },
      strata_mac: { ty: "string", required: false },
      lms_proxy_url: { ty: "string", required: false },
      lms2_proxy_url: { ty: "string", required: false },
      extra_headers: { ty: "any", required: false },
    },
    ConversationRow: {
      id: { ty: "string", required: true },
      title: { ty: "string", required: true },
      workspace: { ty: "string", required: true },
      proxy_mode: { ty: "string", required: true },
      backend: { ty: "string", required: true },
      model: { ty: "string", required: true },
      persona_id: { ty: "string", required: true },
      lightweight: { ty: "bool", required: true },
      allow_all_tools: { ty: "bool", required: true },
      mcp_servers: { ty: "string[]", required: true },
      sdk_conversation_id: { ty: "string", required: false },
      created_at: { ty: "float", required: true },
      updated_at: { ty: "float", required: true },
      pinned: { ty: "bool", required: true },
      allow_outside_reads: { ty: "bool", required: true },
      review_file_edits: { ty: "bool", required: true },
      summary: { ty: "string", required: true },
      summary_updated_at: { ty: "float", required: true },
      reasoning_level: { ty: "string", required: true },
      context_used: { ty: "int", required: true },
      owner_username: { ty: "string", required: true },
    },
    MessageRow: {
      id: { ty: "string", required: true },
      conversation_id: { ty: "string", required: true },
      role: { ty: "string", required: true },
      content: { ty: "string", required: true },
      thoughts: { ty: "string", required: true },
      tools: { ty: "array", required: true },
      usage: { ty: "object", required: true },
      segments: { ty: "array", required: true },
      status: { ty: "string", required: true },
      created_at: { ty: "float", required: true },
      hidden: { ty: "bool", required: true },
      seq: { ty: "int", required: true },
    },
    ScheduleRow: {
      id: { ty: "string", required: true },
      name: { ty: "string", required: true },
      cron_expr: { ty: "string", required: true },
      prompt: { ty: "string", required: true },
      workspace: { ty: "string", required: true },
      backend: { ty: "string", required: true },
      persona_id: { ty: "string", required: true },
      enabled: { ty: "bool", required: true },
      last_run_at: { ty: "float", required: false },
      last_status: { ty: "string", required: true },
      last_output: { ty: "string", required: true },
      last_conversation_id: { ty: "string", required: false },
      next_run_at: { ty: "float", required: false },
      created_at: { ty: "float", required: true },
      workflow_id: { ty: "string", required: true },
      steps: { ty: "array", required: true },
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
