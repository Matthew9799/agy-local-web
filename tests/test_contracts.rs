//! Hard cross-layer contract enforcement tests:
//! 1. Zero untyped `Json<Value>` / `Option<Json<Value>>` request extractors in `src/server/`.
//! 2. Single source of truth: `src/contracts.rs::contract_specs()` deterministically
//!    generates `app/static/js/contracts.js` and `app/static/js/types.d.ts`.
//!    Run `UPDATE_CONTRACTS=1 cargo test --locked --test test_contracts` to regenerate.
//! 3. Exact 1:1 parity between `ConversationRow`/`MessageRow`/`ScheduleRow` DTOs and live
//!    Postgres `information_schema.columns`, plus real DB row round-trip deserialization.
//! 4. Typed Axum handlers reject wrong-typed JSON payloads and unknown typoed keys with HTTP `422`,
//!    while `OptionalJson<T>` still accepts empty bodies cleanly.
//! 5. Every public struct in `src/contracts.rs` is either in `contract_specs()` or explicitly
//!    documented in `FLATTEN_OR_META_STRUCTS`.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use agy_local_web::contracts::{
    contract_specs, ConversationRow, FieldSpec, MessageRow, ScheduleRow,
};
use axum::http::{Method, StatusCode};
use serde_json::{json, Value};

/// Public structs in `src/contracts.rs` intentionally excluded from `contract_specs()`
/// because they either accept dynamic `#[serde(flatten)]` keys or are registry meta-types.
const FLATTEN_OR_META_STRUCTS: &[&str] = &[
    "FieldSpec",
    "McpImportReq",
    "McpServerUpsertReq",
    "PatchSettingsReq",
    "SaveProfileReq",
];

fn walk_rs_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if path.is_dir() {
            walk_rs_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn ts_type(ty: &str) -> &'static str {
    match ty {
        "string" => "string",
        "bool" => "boolean",
        "int" | "float" => "number",
        "string[]" => "string[]",
        "array" => "unknown[]",
        "object" => "Record<string, unknown>",
        "any" => "unknown",
        other => panic!("unknown contract type '{other}'"),
    }
}

fn render_contracts_js(
    specs: &BTreeMap<&'static str, BTreeMap<&'static str, FieldSpec>>,
) -> String {
    let mut out = String::new();
    out.push_str(
        "/* Shared API & DB Data Contracts — AUTO-GENERATED from src/contracts.rs.\n\
         * DO NOT EDIT BY HAND. Run: make gen-contracts\n\
         * Enforced byte-for-byte by tests/test_contracts.rs. */\n\
         (() => {\n\
           \"use strict\";\n\
           const Agy = (window.Agy = window.Agy || {});\n\n\
           // Shared type vocabulary: \"string\" | \"bool\" | \"int\" | \"float\" | \"string[]\" | \"object\" | \"array\" | \"any\"\n\
           const CONTRACT_SPECS = Object.freeze({\n",
    );
    for (name, fields) in specs {
        out.push_str(&format!("    {name}: {{\n"));
        for (field, spec) in fields {
            out.push_str(&format!(
                "      {field}: {{ ty: \"{}\", required: {} }},\n",
                spec.ty, spec.required
            ));
        }
        out.push_str("    },\n");
    }
    out.push_str(
        "  });\n\n\
           function matchesType(val, ty) {\n\
             if (ty === \"any\") return true;\n\
             if (ty === \"string\") return typeof val === \"string\";\n\
             if (ty === \"bool\") return typeof val === \"boolean\";\n\
             if (ty === \"int\") return typeof val === \"number\" && Number.isInteger(val);\n\
             if (ty === \"float\") return typeof val === \"number\" && Number.isFinite(val);\n\
             if (ty === \"array\") return Array.isArray(val);\n\
             if (ty === \"string[]\") return Array.isArray(val) && val.every((x) => typeof x === \"string\");\n\
             if (ty === \"object\") return val !== null && typeof val === \"object\" && !Array.isArray(val);\n\
             return false;\n\
           }\n\n\
           function validateContract(name, obj, opts = {}) {\n\
             const spec = CONTRACT_SPECS[name];\n\
             if (!spec) throw new TypeError(`Unknown contract: ${name}`);\n\
             if (!obj || typeof obj !== \"object\" || Array.isArray(obj)) {\n\
               throw new TypeError(`Contract ${name}: expected plain object`);\n\
             }\n\
             const allowUnknown = Boolean(opts.allowUnknown);\n\
             for (const [field, rule] of Object.entries(spec)) {\n\
               const val = obj[field];\n\
               if (val === undefined || val === null) {\n\
                 if (rule.required) {\n\
                   throw new TypeError(`Contract ${name}: missing required field '${field}' (${rule.ty})`);\n\
                 }\n\
                 continue;\n\
               }\n\
               if (!matchesType(val, rule.ty)) {\n\
                 throw new TypeError(`Contract ${name}: field '${field}' expected ${rule.ty}, got ${Array.isArray(val) ? \"array\" : typeof val}`);\n\
               }\n\
             }\n\
             if (!allowUnknown) {\n\
               for (const k of Object.keys(obj)) {\n\
                 if (!(k in spec)) {\n\
                   throw new TypeError(`Contract ${name}: unexpected unknown field '${k}'`);\n\
                 }\n\
               }\n\
             }\n\
             return obj;\n\
           }\n\n\
           function typedApi(contractName, path, payload, opts = {}) {\n\
             const checked = validateContract(contractName, payload, opts);\n\
             return Agy.api(path, {\n\
               ...opts,\n\
               body: JSON.stringify(checked),\n\
             });\n\
           }\n\n\
           Agy.Contracts = Object.freeze({\n\
             SPECS: CONTRACT_SPECS,\n\
             matchesType,\n\
             validateContract,\n\
           });\n\
           Agy.typedApi = typedApi;\n\
         })();\n",
    );
    out
}

fn render_types_dts(specs: &BTreeMap<&'static str, BTreeMap<&'static str, FieldSpec>>) -> String {
    let mut out = String::new();
    out.push_str(
        "// TypeScript declarations — AUTO-GENERATED from src/contracts.rs.\n\
         // DO NOT EDIT BY HAND. Run: make gen-contracts\n\
         // Enforced byte-for-byte by tests/test_contracts.rs.\n\n",
    );
    for (name, fields) in specs {
        out.push_str(&format!("export interface {name} {{\n"));
        for (field, spec) in fields {
            let opt = if spec.required { "" } else { "?" };
            let null_union = if !spec.required { " | null" } else { "" };
            out.push_str(&format!(
                "  {field}{opt}: {}{null_union};\n",
                ts_type(spec.ty)
            ));
        }
        out.push_str("}\n\n");
    }
    out
}

#[test]
fn test_all_contracts_structs_accounted_for() {
    let src = std::fs::read_to_string("src/contracts.rs").expect("read src/contracts.rs");
    let specs = contract_specs();
    let allow: BTreeSet<&str> = FLATTEN_OR_META_STRUCTS.iter().copied().collect();
    let mut missing = Vec::new();
    for line in src.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("pub struct ") {
            let name = rest
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .next()
                .unwrap_or("");
            if !name.is_empty() && !specs.contains_key(name) && !allow.contains(name) {
                missing.push(name.to_string());
            }
        }
    }
    assert!(
        missing.is_empty(),
        "public structs in src/contracts.rs missing from contract_specs() or FLATTEN_OR_META_STRUCTS: {missing:?}"
    );
}

#[test]
fn test_zero_untyped_json_value_extractors_in_server() {
    let mut files = Vec::new();
    walk_rs_files(Path::new("src/server"), &mut files);
    assert!(!files.is_empty(), "expected handler files under src/server");

    let mut offenders = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).expect("read rs file");
        for (idx, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            let has_json_val =
                trimmed.contains("Json<Value>") || trimmed.contains("Json<serde_json::Value>");
            if !has_json_val {
                continue;
            }
            let is_response_type = trimmed.contains("-> Result<Json<Value>")
                || trimmed.contains("-> Json<Value>")
                || trimmed.starts_with("pub(super) type ApiErr =")
                || trimmed.starts_with("pub type ApiErr =")
                || trimmed.starts_with("type ApiErr =");
            if !is_response_type {
                offenders.push(format!("{}:{}: {}", file.display(), idx + 1, trimmed));
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "found untyped Json<Value> request extractors in src/server/:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn test_generated_contracts_js_and_dts_are_up_to_date() {
    let specs = contract_specs();
    let expected_js = render_contracts_js(&specs);
    let expected_dts = render_types_dts(&specs);

    if std::env::var("UPDATE_CONTRACTS").as_deref() == Ok("1") {
        std::fs::write("app/static/js/contracts.js", &expected_js).expect("write contracts.js");
        std::fs::write("app/static/js/types.d.ts", &expected_dts).expect("write types.d.ts");
    }

    let actual_js =
        std::fs::read_to_string("app/static/js/contracts.js").expect("read contracts.js");
    let actual_dts = std::fs::read_to_string("app/static/js/types.d.ts").expect("read types.d.ts");
    assert_eq!(
        actual_js, expected_js,
        "app/static/js/contracts.js drifted from src/contracts.rs — run: UPDATE_CONTRACTS=1 cargo test --locked --test test_contracts"
    );
    assert_eq!(
        actual_dts, expected_dts,
        "app/static/js/types.d.ts drifted from src/contracts.rs — run: UPDATE_CONTRACTS=1 cargo test --locked --test test_contracts"
    );

    // Also prove the generated JS evaluates cleanly in Node and exports identical specs.
    let output = Command::new("node")
        .arg("-e")
        .arg(
            "const fs=require('fs'); \
             globalThis.window=globalThis; \
             eval(fs.readFileSync('app/static/js/contracts.js','utf8')); \
             process.stdout.write(JSON.stringify(globalThis.Agy.Contracts.SPECS));",
        )
        .output()
        .expect("run node to inspect app/static/js/contracts.js");
    assert!(
        output.status.success(),
        "node failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let js_specs: BTreeMap<String, BTreeMap<String, FieldSpecOwned>> =
        serde_json::from_slice(&output.stdout).expect("parse JS CONTRACT_SPECS");
    assert_eq!(js_specs.len(), specs.len());
    for (name, r_fields) in specs {
        let j_fields = js_specs.get(name).expect("js contract exists");
        let r_norm: BTreeMap<String, FieldSpecOwned> = r_fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.into()))
            .collect();
        assert_eq!(&r_norm, j_fields, "field spec mismatch for '{name}'");
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
struct FieldSpecOwned {
    ty: String,
    required: bool,
}

impl From<FieldSpec> for FieldSpecOwned {
    fn from(s: FieldSpec) -> Self {
        Self {
            ty: s.ty.to_string(),
            required: s.required,
        }
    }
}

fn pg_columns(url: &str, schema: &str, table: &str) -> BTreeSet<String> {
    let url = url.to_string();
    let schema = schema.to_string();
    let table = table.to_string();
    std::thread::spawn(move || {
        let mut client = postgres::Client::connect(&url, postgres::NoTls).expect("connect pg");
        let rows = client
            .query(
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_schema = $1 AND table_name = $2",
                &[&schema, &table],
            )
            .expect("query information_schema.columns");
        rows.into_iter()
            .map(|r| r.get::<_, String>(0))
            .collect::<BTreeSet<_>>()
    })
    .join()
    .expect("pg column query thread")
}

#[test]
fn test_db_row_dtos_match_live_postgres_columns_and_round_trip() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let env = common::TestEnv::new();
    let pg_url = common::test_pg_url();
    let schema = std::env::var("AGY_PG_SCHEMA").expect("AGY_PG_SCHEMA set by TestEnv");
    let specs = contract_specs();

    struct DtoTableCase<'a> {
        dto: &'a str,
        table: &'a str,
        renames: &'a [(&'a str, &'a str)],
        extras: &'a [&'a str],
    }

    let cases = [
        DtoTableCase {
            dto: "ModelReasoningCapsRow",
            table: "model_reasoning_caps",
            renames: &[
                ("reasoning_levels_json", "reasoning_levels"),
                (
                    "reasoning_effort_rejected_json",
                    "reasoning_effort_rejected",
                ),
                ("capabilities_json", "capabilities"),
            ],
            extras: &[],
        },
        DtoTableCase {
            dto: "ConversationRow",
            table: "conversations",
            renames: &[("mcp_servers_json", "mcp_servers")],
            extras: &[],
        },
        DtoTableCase {
            dto: "MessageRow",
            table: "messages",
            renames: &[
                ("tools_json", "tools"),
                ("usage_json", "usage"),
                ("segments_json", "segments"),
            ],
            extras: &[],
        },
        DtoTableCase {
            dto: "ScheduleRow",
            table: "schedules",
            renames: &[],
            extras: &["steps"],
        },
    ];

    for case in &cases {
        let mut cols = pg_columns(&pg_url, &schema, case.table);
        assert!(
            !cols.is_empty(),
            "expected Postgres columns for {schema}.{}",
            case.table
        );
        for &(db_col, dto_field) in case.renames {
            assert!(
                cols.remove(db_col),
                "expected column '{db_col}' on table '{}'",
                case.table
            );
            cols.insert(dto_field.to_string());
        }
        for &extra in case.extras {
            cols.insert(extra.to_string());
        }
        let dto_fields: BTreeSet<String> = specs
            .get(case.dto)
            .expect("dto spec exists")
            .keys()
            .map(|k| k.to_string())
            .collect();
        assert_eq!(
            cols, dto_fields,
            "Postgres table '{}' columns drifted from DTO '{}'",
            case.table, case.dto
        );
    }

    // Round-trip real DB rows through typed DTOs.
    let conv_val = env
        .db
        .create_conversation(
            "DTO Roundtrip",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "m",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .expect("create_conversation");
    let conv_dto = ConversationRow::try_from_value(&conv_val).expect("ConversationRow round-trip");
    assert_eq!(conv_dto.title, "DTO Roundtrip");

    let msg_val = env
        .db
        .add_message(
            &conv_dto.id,
            "user",
            "hello",
            "",
            &json!([]),
            &json!({}),
            &json!([]),
            "done",
        )
        .expect("add_message");
    let msg_dto = MessageRow::try_from_value(&msg_val).expect("MessageRow round-trip");
    assert_eq!(msg_dto.content, "hello");

    let sched_val = env
        .db
        .create_schedule(
            "DTO Sched",
            "0 * * * *",
            "ping",
            "",
            "auto",
            "",
            true,
            None,
            &[],
        )
        .expect("create_schedule");
    let sched_dto = ScheduleRow::try_from_value(&sched_val).expect("ScheduleRow round-trip");
    assert_eq!(sched_dto.name, "DTO Sched");
}

#[tokio::test]
async fn test_typed_handlers_reject_wrong_types_and_unknown_keys_with_422() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let (st_login, _, _) = env
        .request(
            Method::POST,
            "/api/auth/login",
            Some(json!({"username": env.username, "password": env.password})),
            false,
        )
        .await;
    assert_eq!(st_login, StatusCode::OK);

    let (st_conv, conv_body, _) = env
        .request(
            Method::POST,
            "/api/conversations",
            Some(json!({"title": "Contract Test"})),
            true,
        )
        .await;
    assert_eq!(st_conv, StatusCode::OK);
    let cid = conv_body["conversation"]["id"]
        .as_str()
        .expect("conversation id")
        .to_string();

    // Empty body on OptionalJson<CreateConversationReq> still creates a default conversation.
    let (st_empty, empty_body, _) = env
        .request(Method::POST, "/api/conversations", None, true)
        .await;
    assert_eq!(st_empty, StatusCode::OK);
    assert!(empty_body["conversation"]["id"].as_str().is_some());

    let bad_cases: &[(Method, String, Value)] = &[
        (
            Method::POST,
            "/api/schedules".to_string(),
            json!({"enabled": "yes"}),
        ),
        (
            Method::POST,
            "/api/schedules".to_string(),
            json!({"enabld": true}),
        ),
        (
            Method::PUT,
            "/api/subagents/settings".to_string(),
            json!({"max_parallel": "many"}),
        ),
        (
            Method::PUT,
            format!("/api/conversations/{cid}/resume-note"),
            json!({"note": 123}),
        ),
        (
            Method::PUT,
            "/api/files/write".to_string(),
            json!({"path": "a.txt", "content": 42}),
        ),
        (
            Method::PATCH,
            format!("/api/conversations/{cid}"),
            json!({"pinned": "true"}),
        ),
        (
            Method::POST,
            "/api/conversations".to_string(),
            json!({"lightweight": "nope"}),
        ),
        (
            Method::POST,
            format!("/api/conversations/{cid}/fork"),
            json!({"up_to_message_id": "m1"}),
        ),
    ];

    for (method, path, payload) in bad_cases {
        let (st, _, body) = env
            .request(method.clone(), path, Some(payload.clone()), true)
            .await;
        assert_eq!(
            st,
            StatusCode::UNPROCESSABLE_ENTITY,
            "expected 422 for {method} {path} with {payload}, got {st}: {body}"
        );
    }
}
