// TypeScript declarations — AUTO-GENERATED from src/contracts.rs.
// DO NOT EDIT BY HAND. Run: make gen-contracts
// Enforced byte-for-byte by tests/test_contracts.rs.

export interface ChatReq {
  compact?: boolean;
  context_conversation_ids?: string[];
  force_compact?: boolean;
  message?: string;
  prompt?: string;
}

export interface ConnectionConfigReq {
  api_key?: string;
  base_url?: string;
  clear_api_key?: boolean;
  compaction_token_threshold?: number;
  extra_headers?: unknown;
  label?: string;
  lms2_proxy_url?: string;
  lms_proxy_url?: string;
  model?: string;
  proxy_mode?: string;
  strata_host?: string;
  strata_mac?: string;
  strata_port?: number;
  type?: string;
  wol_broadcasts?: string[];
  wol_enabled?: boolean;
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
  allow_all_tools?: boolean;
  allow_outside_reads?: boolean;
  backend?: string;
  lightweight?: boolean;
  mcp_servers?: string[];
  model?: string;
  persona_id?: string;
  proxy_mode?: string;
  reasoning_level?: string;
  review_file_edits?: boolean;
  title?: string;
  workspace?: string;
}

export interface CreateScheduleReq {
  backend?: string;
  cron?: string;
  cron_expr?: string;
  enabled?: boolean;
  name?: string;
  persona_id?: string;
  prompt?: string;
  steps?: unknown[];
  workspace?: string;
}

export interface CreateSubagentBatchReq {
  items?: unknown[];
  max_parallel?: number;
  tasks?: unknown[];
}

export interface CreateSubagentReq {
  batch_id?: string;
  model?: string;
  prompt?: string;
  read_only?: boolean;
  role?: string;
  title?: string;
  workspace?: string;
}

export interface CreateWfTemplateReq {
  name?: string;
  steps?: unknown[];
}

export interface CreateWorkflowReq {
  steps?: unknown[];
  title?: string;
}

export interface Fail2BanUnbanReq {
  ip?: string;
  jail?: string;
}

export interface ForkConversationReq {
  message_id?: string;
}

export interface LaunchWfTemplateReq {
  conversation_id?: string;
}

export interface McpScanDirsReq {
  dirs?: string[];
  scan_dirs?: string[];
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

export interface OpsRunScriptReq {
  name?: string;
  script?: string;
}

export interface PasskeyLoginBeginReq {
  username?: string;
}

export interface PasskeyLoginCompleteReq {
  challenge_id?: string;
  credential?: Record<string, unknown>;
  username?: string;
}

export interface PasskeyRegBeginReq {
  current_password?: string;
  password?: string;
  totp_code?: string;
}

export interface PasskeyRegCompleteReq {
  credential?: Record<string, unknown>;
  name?: string;
}

export interface PatchAutoResumeReq {
  enabled?: boolean;
}

export interface PatchConversationReq {
  allow_all_tools?: boolean;
  allow_outside_reads?: boolean;
  backend?: string;
  lightweight?: boolean;
  mcp_servers?: string[];
  model?: string;
  persona_id?: string;
  pinned?: boolean;
  proxy_mode?: string;
  reasoning_level?: string;
  review_file_edits?: boolean;
  title?: string;
  workspace?: string;
}

export interface PatchScheduleReq {
  backend?: string;
  cron?: string;
  cron_expr?: string;
  enabled?: boolean;
  name?: string;
  persona_id?: string;
  prompt?: string;
  steps?: unknown[];
  workspace?: string;
}

export interface PatchSkillReq {
  content?: string;
  description?: string;
  enabled?: boolean;
}

export interface PatchWfTemplateReq {
  name?: string;
  steps?: unknown[];
}

export interface PushKeysDto {
  auth: string;
  p256dh: string;
}

export interface PushSubscribeReq {
  endpoint: string;
  keys?: Record<string, unknown>;
}

export interface PushUnsubscribeReq {
  endpoint?: string;
}

export interface PutResumeNoteReq {
  note: string;
}

export interface PutSubagentSettingsReq {
  enabled?: boolean;
  max_parallel?: number;
  native_enabled?: boolean;
  orchestrator_only?: boolean;
}

export interface RefreshSummaryReq {
  force?: boolean;
}

export interface ResolveApprovalReq {
  allow?: boolean;
  approved?: boolean;
}

export interface ResolveQuestionReq {
  answer?: unknown;
  answers?: unknown;
  skip?: boolean;
  skipped?: boolean;
  text?: string;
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
  workflow_id: string;
  workspace: string;
}

export interface SteerTextReq {
  text?: string;
}

export interface StrataLoadReq {
  idle_unload_minutes?: number;
  model?: string;
}

export interface StrataUnloadReq {
  model?: string;
}

export interface TerminalRunReq {
  command?: string;
  cwd?: string;
}

export interface WriteFileReq {
  content: string;
  path: string;
}

