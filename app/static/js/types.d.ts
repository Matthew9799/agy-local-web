// TypeScript declarations — AUTO-GENERATED from src/contracts.rs.
// DO NOT EDIT BY HAND. Run: make gen-contracts
// Enforced byte-for-byte by tests/test_contracts.rs.

export interface ChatReq {
  compact?: boolean | null;
  context_conversation_ids?: string[] | null;
  force_compact?: boolean | null;
  message?: string | null;
  prompt?: string | null;
}

export interface ConnectionConfigReq {
  api_key?: string | null;
  base_url?: string | null;
  clear_api_key?: boolean | null;
  compaction_token_threshold?: number | null;
  extra_headers?: unknown | null;
  label?: string | null;
  lms2_proxy_url?: string | null;
  lms_proxy_url?: string | null;
  model?: string | null;
  proxy_mode?: string | null;
  strata_host?: string | null;
  strata_mac?: string | null;
  strata_port?: number | null;
  type?: string | null;
  wol_broadcasts?: string[] | null;
  wol_enabled?: boolean | null;
}

export interface ConversationRow {
  allow_all_tools: boolean;
  allow_outside_reads: boolean;
  backend: string;
  context_used: number;
  created_at: number;
  id: string;
  lightweight: boolean;
  mcp_servers: string[];
  model: string;
  owner_username: string;
  persona_id: string;
  pinned: boolean;
  proxy_mode: string;
  reasoning_level: string;
  review_file_edits: boolean;
  sdk_conversation_id?: string | null;
  summary: string;
  summary_updated_at: number;
  title: string;
  updated_at: number;
  workspace: string;
}

export interface CreateConversationReq {
  allow_all_tools?: boolean | null;
  allow_outside_reads?: boolean | null;
  backend?: string | null;
  lightweight?: boolean | null;
  mcp_servers?: string[] | null;
  model?: string | null;
  persona_id?: string | null;
  proxy_mode?: string | null;
  reasoning_level?: string | null;
  review_file_edits?: boolean | null;
  title?: string | null;
  workspace?: string | null;
}

export interface CreateScheduleReq {
  backend?: string | null;
  cron?: string | null;
  cron_expr?: string | null;
  enabled?: boolean | null;
  name?: string | null;
  persona_id?: string | null;
  prompt?: string | null;
  steps?: unknown[] | null;
  workspace?: string | null;
}

export interface CreateSubagentBatchReq {
  items?: unknown[] | null;
  max_parallel?: number | null;
  tasks?: unknown[] | null;
}

export interface CreateSubagentReq {
  batch_id?: string | null;
  model?: string | null;
  prompt?: string | null;
  read_only?: boolean | null;
  role?: string | null;
  title?: string | null;
  workspace?: string | null;
}

export interface CreateWfTemplateReq {
  name?: string | null;
  steps?: unknown[] | null;
}

export interface CreateWorkflowReq {
  steps?: unknown[] | null;
  title?: string | null;
}

export interface Fail2BanUnbanReq {
  ip?: string | null;
  jail?: string | null;
}

export interface ForkConversationReq {
  message_id?: string | null;
}

export interface LaunchWfTemplateReq {
  conversation_id?: string | null;
}

export interface McpScanDirsReq {
  dirs?: string[] | null;
  scan_dirs?: string[] | null;
}

export interface MessageRow {
  content: string;
  conversation_id: string;
  created_at: number;
  hidden: boolean;
  id: string;
  role: string;
  segments: unknown[];
  seq: number;
  status: string;
  thoughts: string;
  tools: unknown[];
  usage: Record<string, unknown>;
}

export interface ModelReasoningCapsRow {
  base_url: string;
  capabilities: Record<string, unknown>;
  default_reasoning_level: string;
  key: string;
  model: string;
  native_reasoning_effort: boolean;
  provider_type: string;
  reasoning_effort_rejected: string[];
  reasoning_levels: string[];
  source: string;
  supports_thinking_toggle: boolean;
  updated_at: number;
}

export interface OpsRunScriptReq {
  name?: string | null;
  script?: string | null;
}

export interface PasskeyLoginBeginReq {
  username?: string | null;
}

export interface PasskeyLoginCompleteReq {
  challenge_id?: string | null;
  credential?: Record<string, unknown> | null;
  username?: string | null;
}

export interface PasskeyRegBeginReq {
  current_password?: string | null;
  password?: string | null;
  totp_code?: string | null;
}

export interface PasskeyRegCompleteReq {
  credential?: Record<string, unknown> | null;
  name?: string | null;
}

export interface PatchAutoResumeReq {
  enabled?: boolean | null;
}

export interface PatchConversationReq {
  allow_all_tools?: boolean | null;
  allow_outside_reads?: boolean | null;
  backend?: string | null;
  lightweight?: boolean | null;
  mcp_servers?: string[] | null;
  model?: string | null;
  persona_id?: string | null;
  pinned?: boolean | null;
  proxy_mode?: string | null;
  reasoning_level?: string | null;
  review_file_edits?: boolean | null;
  title?: string | null;
  workspace?: string | null;
}

export interface PatchScheduleReq {
  backend?: string | null;
  cron?: string | null;
  cron_expr?: string | null;
  enabled?: boolean | null;
  name?: string | null;
  persona_id?: string | null;
  prompt?: string | null;
  steps?: unknown[] | null;
  workspace?: string | null;
}

export interface PatchSkillReq {
  content?: string | null;
  description?: string | null;
  enabled?: boolean | null;
}

export interface PatchWfTemplateReq {
  name?: string | null;
  steps?: unknown[] | null;
}

export interface PushKeysDto {
  auth: string;
  p256dh: string;
}

export interface PushSubscribeReq {
  endpoint: string;
  keys?: Record<string, unknown> | null;
}

export interface PushUnsubscribeReq {
  endpoint?: string | null;
}

export interface PutResumeNoteReq {
  note: string;
}

export interface PutSubagentSettingsReq {
  enabled?: boolean | null;
  max_parallel?: number | null;
  native_enabled?: boolean | null;
  orchestrator_only?: boolean | null;
}

export interface RefreshSummaryReq {
  force?: boolean | null;
}

export interface ResolveApprovalReq {
  allow?: boolean | null;
  approved?: boolean | null;
}

export interface ResolveQuestionReq {
  answer?: unknown | null;
  answers?: unknown | null;
  skip?: boolean | null;
  skipped?: boolean | null;
  text?: string | null;
}

export interface ScheduleRow {
  backend: string;
  created_at: number;
  cron_expr: string;
  enabled: boolean;
  id: string;
  last_conversation_id?: string | null;
  last_output: string;
  last_run_at?: number | null;
  last_status: string;
  name: string;
  next_run_at?: number | null;
  persona_id: string;
  prompt: string;
  steps: unknown[];
  steps_json: string;
  workflow_id: string;
  workspace: string;
}

export interface SteerTextReq {
  text?: string | null;
}

export interface StrataLoadReq {
  idle_unload_minutes?: number | null;
  model?: string | null;
}

export interface StrataUnloadReq {
  model?: string | null;
}

export interface TerminalRunReq {
  command?: string | null;
  cwd?: string | null;
}

export interface WriteFileReq {
  content: string;
  path: string;
}

