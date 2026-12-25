//! Hard cross-layer contract enforcement tests:
//! 1. Zero untyped `Json<Value>` / `Option<Json<Value>>` request extractors in `src/server/`.
//! 2. Exact 1:1 parity between `src/contracts.rs::contract_specs()` and `app/static/js/contracts.js`.
//! 3. Exact 1:1 parity between `ConversationRow`/`MessageRow`/`ScheduleRow` DTOs and live
//!    Postgres `information_schema.columns`.
//! 4. Typed Axum handlers reject wrong-typed JSON payloads loudly with HTTP `422`.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use agy_local_web::contracts::{contract_specs, FieldSpec};
use axum::http::{Method, StatusCode};
use serde_json::{json, Value};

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
            // Allow response return types and the ApiErr alias.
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
fn test_rust_and_js_contract_specs_match_exactly() {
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
    let rust_specs = contract_specs();

    let rust_names: BTreeSet<String> = rust_specs.keys().map(|k| k.to_string()).collect();
    let js_names: BTreeSet<String> = js_specs.keys().cloned().collect();
    assert_eq!(
        rust_names, js_names,
        "contract name mismatch between src/contracts.rs and app/static/js/contracts.js"
    );

    for (name, r_fields) in rust_specs {
        let j_fields = js_specs.get(name).expect("js contract exists");
        let r_norm: BTreeMap<String, FieldSpecOwned> = r_fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.into()))
            .collect();
        assert_eq!(
            &r_norm, j_fields,
            "field spec mismatch for contract '{name}'"
        );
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
fn test_db_row_dtos_match_live_postgres_columns() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let _env = common::TestEnv::new();
    let pg_url = common::test_pg_url();
    let schema = std::env::var("AGY_PG_SCHEMA").expect("AGY_PG_SCHEMA set by TestEnv");
    let specs = contract_specs();

    struct DtoTableCase<'a> {
        dto: &'a str,
        table: &'a str,
        renames: &'a [(&'a str, &'a str)],
    }

    // Exact mapping from JSON-stored DB columns (`*_json`) to API DTO field names.
    let cases = [
        DtoTableCase {
            dto: "ConversationRow",
            table: "conversations",
            renames: &[("mcp_servers_json", "mcp_servers")],
        },
        DtoTableCase {
            dto: "MessageRow",
            table: "messages",
            renames: &[
                ("tools_json", "tools"),
                ("usage_json", "usage"),
                ("segments_json", "segments"),
            ],
        },
        DtoTableCase {
            dto: "ScheduleRow",
            table: "schedules",
            renames: &[("steps_json", "steps")],
        },
    ];

    for case in &cases {
        let dto_name = case.dto;
        let table_name = case.table;
        let renames = case.renames;
        let mut cols = pg_columns(&pg_url, &schema, table_name);
        assert!(
            !cols.is_empty(),
            "expected Postgres columns for {schema}.{table_name}"
        );
        for &(db_col, dto_field) in renames {
            assert!(
                cols.remove(db_col),
                "expected column '{db_col}' on table '{table_name}'"
            );
            cols.insert(dto_field.to_string());
        }
        let dto_fields: BTreeSet<String> = specs
            .get(dto_name)
            .expect("dto spec exists")
            .keys()
            .map(|k| k.to_string())
            .collect();
        assert_eq!(
            cols, dto_fields,
            "Postgres table '{table_name}' columns drifted from DTO '{dto_name}'"
        );
    }
}

#[tokio::test]
async fn test_typed_handlers_reject_wrong_json_types_with_422() {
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

    // Create a valid conversation first so path params resolve.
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

    let bad_cases: &[(Method, String, Value)] = &[
        (
            Method::POST,
            "/api/schedules".to_string(),
            json!({"enabled": "yes"}),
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
    ];

    // Empty body on OptionalJson<CreateConversationReq> still creates a default conversation.
    let (st_empty, empty_body, _) = env
        .request(Method::POST, "/api/conversations", None, true)
        .await;
    assert_eq!(st_empty, StatusCode::OK);
    assert!(empty_body["conversation"]["id"].as_str().is_some());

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
