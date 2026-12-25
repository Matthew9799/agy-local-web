// TypeScript declarations mirroring `src/contracts.rs` and `app/static/js/contracts.js`.
// Verified against backend contracts by `tests/test_contracts.rs`.

export interface ChatReq {
  prompt?: string;
  message?: string;
  force_compact?: boolean;
  compact?: boolean;
  context_conversation_ids?: string[];
}

export interface CreateConversationReq {
  title?: string;
  workspace?: string;
  proxy_mode?: string;
  backend?: string;
  model?: string;
  persona_id?: string;
  lightweight?: boolean;
  allow_all_tools?: boolean;
  allow_outside_reads?: boolean;
  review_file_edits?: boolean;
  mcp_servers?: string[];
  reasoning_level?: string;
}

export interface RefreshSummaryReq {
  force?: boolean;
}

export interface ForkConversationReq {
  message_id?: string;
}

export interface PasskeyRegBeginReq {
  current_password?: string;
  password?: string;
}

export interface StrataLoadReq {
  model?: string;
  idle_unload_minutes?: number;
  [key: string]: unknown;
}

export interface StrataUnloadReq {
  model?: string;
  [key: string]: unknown;
}

export interface PatchConversationReq {
  title?: string;
  workspace?: string;
  proxy_mode?: string;
  backend?: string;
  model?: string;
  persona_id?: string;
  lightweight?: boolean;
  pinned?: boolean;
  allow_all_tools?: boolean;
  allow_outside_reads?: boolean;
  review_file_edits?: boolean;
  mcp_servers?: string[];
  reasoning_level?: string;
}

export interface PutResumeNoteReq {
  note: string;
}

export interface ResolveApprovalReq {
  approved?: boolean;
  allow?: boolean;
}

export interface ResolveQuestionReq {
  skipped?: boolean;
  skip?: boolean;
  answers?: unknown;
  answer?: unknown;
  text?: string;
}

export interface CreateScheduleReq {
  name?: string;
  cron_expr?: string;
  cron?: string;
  prompt?: string;
  workspace?: string;
  backend?: string;
  persona_id?: string;
  enabled?: boolean;
  steps?: unknown[];
}

export type PatchScheduleReq = Partial<CreateScheduleReq>;

export interface CreateWorkflowReq {
  title?: string;
  steps?: unknown[];
}

export interface SteerTextReq {
  text?: string;
}

export interface CreateWfTemplateReq {
  name?: string;
  steps?: unknown[];
}

export type PatchWfTemplateReq = Partial<CreateWfTemplateReq>;

export interface LaunchWfTemplateReq {
  conversation_id?: string;
}

export interface PatchSkillReq {
  description?: string;
  content?: string;
  enabled?: boolean;
}

export interface PutSubagentSettingsReq {
  enabled?: boolean;
  native_enabled?: boolean;
  orchestrator_only?: boolean;
  max_parallel?: number;
}

export interface CreateSubagentReq {
  prompt?: string;
  title?: string;
  batch_id?: string;
  role?: string;
  model?: string;
  workspace?: string;
  read_only?: boolean;
}

export interface CreateSubagentBatchReq {
  items?: unknown[];
  tasks?: unknown[];
  max_parallel?: number;
}

export interface Fail2BanUnbanReq {
  jail?: string;
  ip?: string;
}

export interface OpsRunScriptReq {
  script?: string;
  name?: string;
}

export interface PatchAutoResumeReq {
  enabled?: boolean;
}

export interface PushSubscribeReq {
  endpoint: string;
  keys?: { p256dh: string; auth: string };
}

export interface PushUnsubscribeReq {
  endpoint?: string;
}

export interface McpScanDirsReq {
  dirs?: string[];
  scan_dirs?: string[];
}

export interface TerminalRunReq {
  command?: string;
  cwd?: string;
}

export interface WriteFileReq {
  path: string;
  content: string;
}

export interface PasskeyRegCompleteReq {
  name?: string;
  credential?: Record<string, unknown>;
}

export interface PasskeyLoginBeginReq {
  username?: string;
}

export interface PasskeyLoginCompleteReq {
  username?: string;
  challenge_id?: string;
  credential?: Record<string, unknown>;
}

export interface ConnectionConfigReq {
  type?: string;
  base_url?: string;
  api_key?: string;
  clear_api_key?: boolean;
  model?: string;
  label?: string;
  strata_host?: string;
  strata_port?: number;
  strata_mac?: string;
  lms_proxy_url?: string;
  lms2_proxy_url?: string;
  extra_headers?: unknown;
}

export interface ConversationRow {
  id: string;
  title: string;
  workspace: string;
  proxy_mode: string;
  backend: string;
  model: string;
  persona_id: string;
  lightweight: boolean;
  allow_all_tools: boolean;
  mcp_servers: string[];
  sdk_conversation_id?: string | null;
  created_at: number;
  updated_at: number;
  pinned: boolean;
  allow_outside_reads: boolean;
  review_file_edits: boolean;
  summary: string;
  summary_updated_at: number;
  reasoning_level: string;
  context_used: number;
  owner_username: string;
}

export interface MessageRow {
  id: string;
  conversation_id: string;
  role: string;
  content: string;
  thoughts: string;
  tools: unknown[];
  usage: Record<string, unknown>;
  segments: unknown[];
  status: string;
  created_at: number;
  hidden: boolean;
  seq: number;
}

export interface ScheduleRow {
  id: string;
  name: string;
  cron_expr: string;
  prompt: string;
  workspace: string;
  backend: string;
  persona_id: string;
  enabled: boolean;
  last_run_at?: number | null;
  last_status: string;
  last_output: string;
  last_conversation_id?: string | null;
  next_run_at?: number | null;
  created_at: number;
  workflow_id: string;
  steps: unknown[];
}
