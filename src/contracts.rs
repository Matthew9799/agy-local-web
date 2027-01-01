//! Shared, strongly typed API request DTOs, DB row DTOs, and canonical
//! cross-language contract registry (`src/contracts.rs` <-> `app/static/js/contracts.js`).
//!
//! Every `POST`/`PUT`/`PATCH` handler in `src/server/` deserializes into one of
//! the typed structs below instead of raw `Json<serde_json::Value>`, so missing
//! or wrong-typed fields fail loudly at the Axum boundary (`422`) rather than
//! silently defaulting via `.as_str().unwrap_or(...)`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

// ===========================================================================
// Request DTOs (Frontend -> Backend)
// ===========================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PasskeyRegCompleteReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub credential: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PasskeyLoginBeginReq {
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PasskeyLoginCompleteReq {
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub challenge_id: Option<String>,
    #[serde(default)]
    pub credential: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateScheduleReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cron_expr: Option<String>,
    #[serde(default)]
    pub cron: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub persona_id: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub steps: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchScheduleReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cron_expr: Option<String>,
    #[serde(default)]
    pub cron: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub persona_id: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub steps: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fail2BanUnbanReq {
    #[serde(default)]
    pub jail: Option<String>,
    #[serde(default)]
    pub ip: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpsRunScriptReq {
    #[serde(default)]
    pub script: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateWorkflowReq {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub steps: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SteerTextReq {
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateWfTemplateReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub steps: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchWfTemplateReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub steps: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchWfTemplateReq {
    #[serde(default)]
    pub conversation_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchSkillReq {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutSubagentSettingsReq {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub native_enabled: Option<bool>,
    #[serde(default)]
    pub orchestrator_only: Option<bool>,
    #[serde(default)]
    pub max_parallel: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSubagentReq {
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub read_only: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSubagentBatchReq {
    #[serde(default)]
    pub items: Option<Vec<Value>>,
    #[serde(default)]
    pub tasks: Option<Vec<Value>>,
    #[serde(default)]
    pub max_parallel: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchAutoResumeReq {
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PushSubscribeReq {
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub keys: Option<PushKeysDto>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushKeysDto {
    #[serde(default)]
    pub p256dh: String,
    #[serde(default)]
    pub auth: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushUnsubscribeReq {
    #[serde(default)]
    pub endpoint: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpServerUpsertReq {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpImportReq {
    #[serde(default)]
    pub auto_enable: Option<bool>,
    #[serde(default)]
    pub json_text: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpScanDirsReq {
    #[serde(default)]
    pub dirs: Option<Vec<String>>,
    #[serde(default)]
    pub scan_dirs: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PatchSettingsReq(pub Map<String, Value>);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConnectionConfigReq {
    #[serde(default, rename = "type")]
    pub conn_type: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: Option<bool>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub strata_host: Option<String>,
    #[serde(default)]
    pub strata_port: Option<u64>,
    #[serde(default)]
    pub strata_mac: Option<String>,
    #[serde(default)]
    pub lms_proxy_url: Option<String>,
    #[serde(default)]
    pub lms2_proxy_url: Option<String>,
    #[serde(default)]
    pub extra_headers: Option<Value>,
    #[serde(default)]
    pub compaction_token_threshold: Option<u64>,
    #[serde(default)]
    pub wol_enabled: Option<bool>,
    #[serde(default)]
    pub wol_broadcasts: Option<Vec<String>>,
    #[serde(default)]
    pub proxy_mode: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SaveProfileReq {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, rename = "type")]
    pub conn_type: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub connection: Option<Value>,
    #[serde(default)]
    pub strata_host: Option<String>,
    #[serde(default)]
    pub lms_proxy_url: Option<String>,
    #[serde(default)]
    pub lms2_proxy_url: Option<String>,
    #[serde(default)]
    pub extra_headers: Option<Value>,
    #[serde(default)]
    pub compaction_token_threshold: Option<u64>,
    #[serde(default)]
    pub wol_enabled: Option<bool>,
    #[serde(default)]
    pub wol_broadcasts: Option<Vec<String>>,
    #[serde(default)]
    pub proxy_mode: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchConversationReq {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub proxy_mode: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub persona_id: Option<String>,
    #[serde(default)]
    pub lightweight: Option<bool>,
    #[serde(default)]
    pub pinned: Option<bool>,
    #[serde(default)]
    pub allow_all_tools: Option<bool>,
    #[serde(default)]
    pub allow_outside_reads: Option<bool>,
    #[serde(default)]
    pub review_file_edits: Option<bool>,
    #[serde(default)]
    pub mcp_servers: Option<Vec<String>>,
    #[serde(default)]
    pub reasoning_level: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveApprovalReq {
    #[serde(default)]
    pub approved: Option<bool>,
    #[serde(default)]
    pub allow: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResolveQuestionReq {
    #[serde(default)]
    pub skipped: Option<bool>,
    #[serde(default)]
    pub skip: Option<bool>,
    #[serde(default)]
    pub answers: Option<Value>,
    #[serde(default)]
    pub answer: Option<Value>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatReq {
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub force_compact: Option<bool>,
    #[serde(default)]
    pub compact: Option<bool>,
    #[serde(default)]
    pub context_conversation_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutResumeNoteReq {
    pub note: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalRunReq {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteFileReq {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateConversationReq {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub proxy_mode: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub persona_id: Option<String>,
    #[serde(default)]
    pub lightweight: Option<bool>,
    #[serde(default)]
    pub allow_all_tools: Option<bool>,
    #[serde(default)]
    pub allow_outside_reads: Option<bool>,
    #[serde(default)]
    pub review_file_edits: Option<bool>,
    #[serde(default)]
    pub mcp_servers: Option<Vec<String>>,
    #[serde(default)]
    pub reasoning_level: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshSummaryReq {
    #[serde(default)]
    pub force: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForkConversationReq {
    #[serde(default)]
    pub message_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PasskeyRegBeginReq {
    #[serde(default)]
    pub current_password: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub totp_code: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StrataLoadReq {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub idle_unload_minutes: Option<u64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StrataUnloadReq {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

// ===========================================================================
// Canonical DB Row DTOs (aligned with `src/db/schema.rs` PG_TABLES)
// ===========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationRow {
    pub id: String,
    pub title: String,
    pub workspace: String,
    pub proxy_mode: String,
    pub backend: String,
    pub model: String,
    pub persona_id: String,
    pub lightweight: bool,
    pub allow_all_tools: bool,
    pub mcp_servers: Vec<String>,
    pub sdk_conversation_id: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
    pub pinned: bool,
    pub allow_outside_reads: bool,
    pub review_file_edits: bool,
    pub summary: String,
    pub summary_updated_at: f64,
    pub reasoning_level: String,
    pub context_used: i64,
    pub owner_username: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageRow {
    pub id: String,
    pub conversation_id: String,
    pub role: String,
    pub content: String,
    pub thoughts: String,
    pub tools: Vec<Value>,
    pub usage: Value,
    pub segments: Vec<Value>,
    pub status: String,
    pub created_at: f64,
    pub hidden: bool,
    pub seq: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelReasoningCapsRow {
    pub key: String,
    pub provider_type: String,
    pub base_url: String,
    pub model: String,
    pub reasoning_levels: Vec<String>,
    pub default_reasoning_level: String,
    pub native_reasoning_effort: bool,
    pub reasoning_effort_rejected: Vec<String>,
    pub supports_thinking_toggle: bool,
    pub capabilities: Value,
    pub source: String,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleRow {
    pub id: String,
    pub name: String,
    pub cron_expr: String,
    pub prompt: String,
    pub workspace: String,
    pub backend: String,
    pub persona_id: String,
    pub enabled: bool,
    pub last_run_at: Option<f64>,
    pub last_status: String,
    pub last_output: String,
    pub last_conversation_id: Option<String>,
    pub next_run_at: Option<f64>,
    pub created_at: f64,
    pub workflow_id: String,
    pub steps_json: String,
    pub steps: Vec<Value>,
}

impl ConversationRow {
    pub fn try_from_value(v: &Value) -> Result<Self, serde_json::Error> {
        serde_json::from_value(v.clone())
    }
}

impl MessageRow {
    pub fn try_from_value(v: &Value) -> Result<Self, serde_json::Error> {
        serde_json::from_value(v.clone())
    }
}

impl ModelReasoningCapsRow {
    pub fn try_from_value(v: &Value) -> Result<Self, serde_json::Error> {
        serde_json::from_value(v.clone())
    }
}

impl ScheduleRow {
    pub fn try_from_value(v: &Value) -> Result<Self, serde_json::Error> {
        serde_json::from_value(v.clone())
    }
}

// ===========================================================================
// Machine-Readable Cross-Language Contract Registry
// (single source of truth: `UPDATE_CONTRACTS=1 cargo test --test test_contracts`
//  regenerates `app/static/js/contracts.js` and `app/static/js/types.d.ts`)
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldSpec {
    pub ty: &'static str,
    pub required: bool,
}

const fn f(ty: &'static str, required: bool) -> FieldSpec {
    FieldSpec { ty, required }
}

/// Canonical field specifications for every API request contract and core DB DTO.
/// Types use a simple shared vocabulary:
/// `string`, `bool`, `int`, `float`, `string[]`, `object`, `array`, `any`.
pub fn contract_specs() -> BTreeMap<&'static str, BTreeMap<&'static str, FieldSpec>> {
    let mut m: BTreeMap<&'static str, BTreeMap<&'static str, FieldSpec>> = BTreeMap::new();

    let mut insert = |name: &'static str, fields: &[(&'static str, FieldSpec)]| {
        let mut fm = BTreeMap::new();
        for &(k, ref v) in fields {
            fm.insert(k, v.clone());
        }
        m.insert(name, fm);
    };

    // Request contracts
    insert(
        "ChatReq",
        &[
            ("prompt", f("string", false)),
            ("message", f("string", false)),
            ("force_compact", f("bool", false)),
            ("compact", f("bool", false)),
            ("context_conversation_ids", f("string[]", false)),
        ],
    );
    insert(
        "CreateConversationReq",
        &[
            ("title", f("string", false)),
            ("workspace", f("string", false)),
            ("proxy_mode", f("string", false)),
            ("backend", f("string", false)),
            ("model", f("string", false)),
            ("persona_id", f("string", false)),
            ("lightweight", f("bool", false)),
            ("allow_all_tools", f("bool", false)),
            ("allow_outside_reads", f("bool", false)),
            ("review_file_edits", f("bool", false)),
            ("mcp_servers", f("string[]", false)),
            ("reasoning_level", f("string", false)),
        ],
    );
    insert("RefreshSummaryReq", &[("force", f("bool", false))]);
    insert("ForkConversationReq", &[("message_id", f("string", false))]);
    insert(
        "PasskeyRegBeginReq",
        &[
            ("current_password", f("string", false)),
            ("password", f("string", false)),
            ("totp_code", f("string", false)),
        ],
    );
    insert(
        "StrataLoadReq",
        &[
            ("model", f("string", false)),
            ("idle_unload_minutes", f("int", false)),
        ],
    );
    insert("StrataUnloadReq", &[("model", f("string", false))]);
    insert(
        "PatchConversationReq",
        &[
            ("title", f("string", false)),
            ("workspace", f("string", false)),
            ("proxy_mode", f("string", false)),
            ("backend", f("string", false)),
            ("model", f("string", false)),
            ("persona_id", f("string", false)),
            ("lightweight", f("bool", false)),
            ("pinned", f("bool", false)),
            ("allow_all_tools", f("bool", false)),
            ("allow_outside_reads", f("bool", false)),
            ("review_file_edits", f("bool", false)),
            ("mcp_servers", f("string[]", false)),
            ("reasoning_level", f("string", false)),
        ],
    );
    insert("PutResumeNoteReq", &[("note", f("string", true))]);
    insert(
        "ResolveApprovalReq",
        &[("approved", f("bool", false)), ("allow", f("bool", false))],
    );
    insert(
        "ResolveQuestionReq",
        &[
            ("skipped", f("bool", false)),
            ("skip", f("bool", false)),
            ("answers", f("any", false)),
            ("answer", f("any", false)),
            ("text", f("string", false)),
        ],
    );
    insert(
        "CreateScheduleReq",
        &[
            ("name", f("string", false)),
            ("cron_expr", f("string", false)),
            ("cron", f("string", false)),
            ("prompt", f("string", false)),
            ("workspace", f("string", false)),
            ("backend", f("string", false)),
            ("persona_id", f("string", false)),
            ("enabled", f("bool", false)),
            ("steps", f("array", false)),
        ],
    );
    insert(
        "PatchScheduleReq",
        &[
            ("name", f("string", false)),
            ("cron_expr", f("string", false)),
            ("cron", f("string", false)),
            ("prompt", f("string", false)),
            ("workspace", f("string", false)),
            ("backend", f("string", false)),
            ("persona_id", f("string", false)),
            ("enabled", f("bool", false)),
            ("steps", f("array", false)),
        ],
    );
    insert(
        "CreateWorkflowReq",
        &[("title", f("string", false)), ("steps", f("array", false))],
    );
    insert("SteerTextReq", &[("text", f("string", false))]);
    insert(
        "CreateWfTemplateReq",
        &[("name", f("string", false)), ("steps", f("array", false))],
    );
    insert(
        "PatchWfTemplateReq",
        &[("name", f("string", false)), ("steps", f("array", false))],
    );
    insert(
        "LaunchWfTemplateReq",
        &[("conversation_id", f("string", false))],
    );
    insert(
        "PatchSkillReq",
        &[
            ("description", f("string", false)),
            ("content", f("string", false)),
            ("enabled", f("bool", false)),
        ],
    );
    insert(
        "PutSubagentSettingsReq",
        &[
            ("enabled", f("bool", false)),
            ("native_enabled", f("bool", false)),
            ("orchestrator_only", f("bool", false)),
            ("max_parallel", f("int", false)),
        ],
    );
    insert(
        "CreateSubagentReq",
        &[
            ("prompt", f("string", false)),
            ("title", f("string", false)),
            ("batch_id", f("string", false)),
            ("role", f("string", false)),
            ("model", f("string", false)),
            ("workspace", f("string", false)),
            ("read_only", f("bool", false)),
        ],
    );
    insert(
        "CreateSubagentBatchReq",
        &[
            ("items", f("array", false)),
            ("tasks", f("array", false)),
            ("max_parallel", f("int", false)),
        ],
    );
    insert(
        "Fail2BanUnbanReq",
        &[("jail", f("string", false)), ("ip", f("string", false))],
    );
    insert(
        "OpsRunScriptReq",
        &[("script", f("string", false)), ("name", f("string", false))],
    );
    insert("PatchAutoResumeReq", &[("enabled", f("bool", false))]);
    insert(
        "PushKeysDto",
        &[("p256dh", f("string", true)), ("auth", f("string", true))],
    );
    insert(
        "PushSubscribeReq",
        &[
            ("endpoint", f("string", true)),
            ("keys", f("object", false)),
        ],
    );
    insert("PushUnsubscribeReq", &[("endpoint", f("string", false))]);
    insert(
        "McpScanDirsReq",
        &[
            ("dirs", f("string[]", false)),
            ("scan_dirs", f("string[]", false)),
        ],
    );
    insert(
        "TerminalRunReq",
        &[("command", f("string", false)), ("cwd", f("string", false))],
    );
    insert(
        "WriteFileReq",
        &[("path", f("string", true)), ("content", f("string", true))],
    );
    insert(
        "PasskeyRegCompleteReq",
        &[
            ("name", f("string", false)),
            ("credential", f("object", false)),
        ],
    );
    insert("PasskeyLoginBeginReq", &[("username", f("string", false))]);
    insert(
        "PasskeyLoginCompleteReq",
        &[
            ("username", f("string", false)),
            ("challenge_id", f("string", false)),
            ("credential", f("object", false)),
        ],
    );
    insert(
        "ConnectionConfigReq",
        &[
            ("type", f("string", false)),
            ("base_url", f("string", false)),
            ("api_key", f("string", false)),
            ("clear_api_key", f("bool", false)),
            ("model", f("string", false)),
            ("label", f("string", false)),
            ("strata_host", f("string", false)),
            ("strata_port", f("int", false)),
            ("strata_mac", f("string", false)),
            ("lms_proxy_url", f("string", false)),
            ("lms2_proxy_url", f("string", false)),
            ("extra_headers", f("any", false)),
            ("compaction_token_threshold", f("int", false)),
            ("wol_enabled", f("bool", false)),
            ("wol_broadcasts", f("string[]", false)),
            ("proxy_mode", f("string", false)),
        ],
    );

    // Core DB Row DTOs (verified against live Postgres `information_schema.columns`)
    insert(
        "ConversationRow",
        &[
            ("id", f("string", true)),
            ("title", f("string", true)),
            ("workspace", f("string", true)),
            ("proxy_mode", f("string", true)),
            ("backend", f("string", true)),
            ("model", f("string", true)),
            ("persona_id", f("string", true)),
            ("lightweight", f("bool", true)),
            ("allow_all_tools", f("bool", true)),
            ("mcp_servers", f("string[]", true)),
            ("sdk_conversation_id", f("string", false)),
            ("created_at", f("float", true)),
            ("updated_at", f("float", true)),
            ("pinned", f("bool", true)),
            ("allow_outside_reads", f("bool", true)),
            ("review_file_edits", f("bool", true)),
            ("summary", f("string", true)),
            ("summary_updated_at", f("float", true)),
            ("reasoning_level", f("string", true)),
            ("context_used", f("int", true)),
            ("owner_username", f("string", true)),
        ],
    );
    insert(
        "MessageRow",
        &[
            ("id", f("string", true)),
            ("conversation_id", f("string", true)),
            ("role", f("string", true)),
            ("content", f("string", true)),
            ("thoughts", f("string", true)),
            ("tools", f("array", true)),
            ("usage", f("object", true)),
            ("segments", f("array", true)),
            ("status", f("string", true)),
            ("created_at", f("float", true)),
            ("hidden", f("bool", true)),
            ("seq", f("int", true)),
        ],
    );
    insert(
        "ModelReasoningCapsRow",
        &[
            ("key", f("string", true)),
            ("provider_type", f("string", true)),
            ("base_url", f("string", true)),
            ("model", f("string", true)),
            ("reasoning_levels", f("string[]", true)),
            ("default_reasoning_level", f("string", true)),
            ("native_reasoning_effort", f("bool", true)),
            ("reasoning_effort_rejected", f("string[]", true)),
            ("supports_thinking_toggle", f("bool", true)),
            ("capabilities", f("object", true)),
            ("source", f("string", true)),
            ("updated_at", f("float", true)),
        ],
    );
    insert(
        "ScheduleRow",
        &[
            ("id", f("string", true)),
            ("name", f("string", true)),
            ("cron_expr", f("string", true)),
            ("prompt", f("string", true)),
            ("workspace", f("string", true)),
            ("backend", f("string", true)),
            ("persona_id", f("string", true)),
            ("enabled", f("bool", true)),
            ("last_run_at", f("float", false)),
            ("last_status", f("string", true)),
            ("last_output", f("string", true)),
            ("last_conversation_id", f("string", false)),
            ("next_run_at", f("float", false)),
            ("created_at", f("float", true)),
            ("workflow_id", f("string", true)),
            ("steps_json", f("string", true)),
            ("steps", f("array", true)),
        ],
    );

    m
}
