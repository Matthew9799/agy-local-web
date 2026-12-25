//! v5.3.0: persisted plan-steps framework — DB round-trip, index-based CRUD
//! operation semantics, and the `get_steps` status formatter.

mod common;

use agy_local_web::db::Database;
use agy_local_web::tools::{
    apply_step_operations, auto_start_next_pending_step, format_plan_status,
    format_plan_sync_reminder, parse_step_operations, reconcile_plan, StepOp, StepOpKind,
};

use serde_json::{json, Value};

fn open_db() -> (tempfile::TempDir, std::sync::Arc<Database>) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let pg_url = common::test_pg_url();
    let sc = common::new_test_schema_name("plan");
    let db = std::sync::Arc::new(
        Database::open_pg(&pg_url, Some(&sc), &dir.path().join("plan")).expect("open db"),
    );
    (dir, db)
}

fn conv_id(db: &Database) -> String {
    let conv = db
        .create_conversation(
            "Plan framework",
            "/tmp",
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
        .expect("create conversation");
    conv["id"].as_str().unwrap().to_string()
}

#[test]
fn test_plan_steps_persist_round_trip() {
    let (_dir, db) = open_db();
    let cid = conv_id(&db);

    // Empty by default
    assert!(db.plan_steps_get(&cid).is_empty());
    assert!(!db.plan_steps_has_open(&cid));

    let plan = vec![
        json!({"title": "Inspect Repositories", "status": "done"}),
        json!({"title": "Persist Plan Steps", "status": "in_progress"}),
        json!({"title": "Add Framework Tests", "status": "pending"}),
    ];
    db.plan_steps_set(&cid, &plan).unwrap();

    let got = db.plan_steps_get(&cid);
    assert_eq!(got, plan, "persisted plan must round-trip exactly");
    assert!(db.plan_steps_has_open(&cid), "open rows must be detected");

    // Overwrite keeps one row per conversation (upsert, never duplicates)
    let plan2 = vec![json!({"title": "Inspect Repositories", "status": "done"})];
    db.plan_steps_set(&cid, &plan2).unwrap();
    assert_eq!(db.plan_steps_get(&cid), plan2);
    assert!(
        !db.plan_steps_has_open(&cid),
        "fully-completed plan has no open rows"
    );

    // Delete removes the row
    assert!(db.plan_steps_delete(&cid));
    assert!(db.plan_steps_get(&cid).is_empty());
    assert!(!db.plan_steps_delete(&cid), "second delete is a no-op");
}

#[test]
fn test_plan_steps_survive_database_reopen() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("reopen");
    let pg_url = common::test_pg_url();
    let sc = common::new_test_schema_name("plan_reopen");
    let cid;
    {
        let db = Database::open_pg(&pg_url, Some(&sc), &path).unwrap();
        cid = conv_id(&db);
        db.plan_steps_set(
            &cid,
            &[
                json!({"title": "Stage One", "status": "done"}),
                json!({"title": "Stage Two", "status": "in_progress"}),
                json!({"title": "Stage Three", "status": "pending"}),
            ],
        )
        .unwrap();
    }
    // Fresh handle = process restart against the same Postgres schema.
    let db = Database::open_pg(&pg_url, Some(&sc), &path).unwrap();
    let got = db.plan_steps_get(&cid);
    assert_eq!(got.len(), 3);
    assert_eq!(got[1]["title"], json!("Stage Two"));
    assert_eq!(got[1]["status"], json!("in_progress"));
    assert!(db.plan_steps_has_open(&cid));
}

#[test]
fn test_plan_steps_cascade_with_conversation_delete() {
    let (_dir, db) = open_db();
    let cid = conv_id(&db);
    db.plan_steps_set(&cid, &[json!({"title": "Only Step", "status": "pending"})])
        .unwrap();
    assert!(!db.plan_steps_get(&cid).is_empty());
    assert!(db.delete_conversation(&cid));
    assert!(
        db.plan_steps_get(&cid).is_empty(),
        "plan row must be removed with its conversation"
    );
}

// ---------- v5.3.0: index-based CRUD operation semantics ----------
//
// The old `reconcile_plan` guardrails (bulk-close-out rejection, monotonic
// terminal status, row-set freeze, fuzzy fold) are GONE. `update_steps` now
// applies explicit index-based CRUD operations and never blocks a legitimate
// write — the exact class of deadlock that stranded a card in an out-of-order
// state no legal call could repair.

#[test]
fn test_full_card_set_replaces_the_whole_plan() {
    // The legacy `steps` array (index-less updates) replaces the entire card.
    let existing = vec![
        json!({"title": "Old Survey", "status": "done"}),
        json!({"title": "Old Apply", "status": "in_progress"}),
    ];
    let incoming = vec![
        json!({"title": "New Survey", "status": "done"}),
        json!({"title": "New Apply", "status": "in_progress"}),
        json!({"title": "New Verify", "status": "pending"}),
    ];
    let (rows, note) = reconcile_plan(&existing, &incoming);
    assert_eq!(
        rows, incoming,
        "full-card payload replaces the plan verbatim"
    );
    assert!(note.is_some(), "a full-card replacement is reported");
}

#[test]
fn test_bulk_close_out_is_now_allowed() {
    // The old guard rejected closing 2+ open rows in one call. CRUD allows it:
    // two index-based updates close both rows in a single call.
    let existing = vec![
        json!({"title": "Survey Changes", "status": "done"}),
        json!({"title": "Apply Fixes", "status": "in_progress"}),
        json!({"title": "Run Test Suites", "status": "pending"}),
        json!({"title": "Ship Release Notes", "status": "pending"}),
    ];
    let ops = parse_step_operations(&json!({"operations": [
        {"op": "update", "index": 2, "status": "done"},
        {"op": "update", "index": 3, "status": "done"},
    ]}));
    let (rows, note) = apply_step_operations(&existing, &ops);
    assert_eq!(rows[1]["status"], json!("done"), "row 2 closes");
    assert_eq!(rows[2]["status"], json!("done"), "row 3 closes");
    assert!(
        note.is_none(),
        "a legitimate bulk close-out is not flagged: {note:?}"
    );
}

#[test]
fn test_terminal_status_is_no_longer_monotonic() {
    // An explicit update may now move a row back to pending — the model owns
    // the card. This is the deliberate reversal of the v5.2.3 rule.
    let existing = vec![json!({"title": "Survey Changes", "status": "done"})];
    let ops = parse_step_operations(&json!({"operations": [
        {"op": "update", "index": 1, "status": "pending"},
    ]}));
    let (rows, _note) = apply_step_operations(&existing, &ops);
    assert_eq!(
        rows[0]["status"],
        json!("pending"),
        "an explicit update may demote a done row"
    );
}

#[test]
fn test_add_operation_appends_and_inserts() {
    let existing = vec![
        json!({"title": "Survey Changes", "status": "done"}),
        json!({"title": "Ship Release", "status": "pending"}),
    ];
    // Append at the end (no index) and insert at position 2 (1-based).
    let ops = parse_step_operations(&json!({"operations": [
        {"op": "add", "title": "Append Stage", "status": "pending"},
        {"op": "add", "index": 2, "title": "Inserted Stage", "status": "pending"},
    ]}));
    let (rows, _note) = apply_step_operations(&existing, &ops);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["title"], json!("Survey Changes"));
    assert_eq!(
        rows[1]["title"],
        json!("Inserted Stage"),
        "insert at 1-based index 2"
    );
    assert_eq!(rows[2]["title"], json!("Ship Release"));
    assert_eq!(
        rows[3]["title"],
        json!("Append Stage"),
        "append lands at the end"
    );
}

#[test]
fn test_delete_operation_removes_row() {
    let existing = vec![
        json!({"title": "Survey Changes", "status": "done"}),
        json!({"title": "Apply Fixes", "status": "in_progress"}),
        json!({"title": "Run Test Suites", "status": "pending"}),
    ];
    let ops = parse_step_operations(&json!({"operations": [
        {"op": "delete", "index": 2},
    ]}));
    let (rows, _note) = apply_step_operations(&existing, &ops);
    assert_eq!(rows.len(), 2, "delete removes exactly one row");
    assert_eq!(rows[0]["title"], json!("Survey Changes"));
    assert_eq!(
        rows[1]["title"],
        json!("Run Test Suites"),
        "the middle row is gone"
    );
}

#[test]
fn test_update_can_rename_and_restatus_by_index() {
    let existing = vec![
        json!({"title": "Survey Changes", "status": "done"}),
        json!({"title": "Apply Fixes", "status": "in_progress"}),
    ];
    let ops = parse_step_operations(&json!({"operations": [
        {"op": "update", "index": 2, "title": "Apply And Verify", "status": "done"},
    ]}));
    let (rows, _note) = apply_step_operations(&existing, &ops);
    assert_eq!(
        rows[1]["title"],
        json!("Apply And Verify"),
        "title is editable now"
    );
    assert_eq!(rows[1]["status"], json!("done"));
}

#[test]
fn test_out_of_range_and_malformed_ops_are_reported_not_fatal() {
    let existing = vec![json!({"title": "Only Step", "status": "pending"})];
    let ops = parse_step_operations(&json!({"operations": [
        {"op": "update", "index": 9, "status": "done"},   // out of range
        {"op": "delete", "index": 5},                     // out of range
        {"op": "update", "index": 1},                     // no title/status
    ]}));
    let (rows, note) = apply_step_operations(&existing, &ops);
    assert_eq!(rows.len(), 1, "invalid ops leave the card intact");
    let note = note.expect("invalid ops must be reported");
    assert!(note.contains("out of range"), "{note}");
    assert!(note.contains("carried no title or status"), "{note}");
}

#[test]
fn test_at_most_one_row_stays_in_progress() {
    // Two rows declared in_progress in one call: the LAST wins, earlier becomes done.
    let existing: Vec<Value> = Vec::new();
    let ops = parse_step_operations(&json!({"operations": [
        {"op": "add", "title": "First Stage", "status": "in_progress"},
        {"op": "add", "title": "Second Stage", "status": "in_progress"},
    ]}));
    let (rows, _note) = apply_step_operations(&existing, &ops);
    let active: Vec<_> = rows
        .iter()
        .filter(|s| s["status"] == json!("in_progress"))
        .collect();
    assert_eq!(
        active.len(),
        1,
        "the UI invariant keeps exactly one active row"
    );
    assert_eq!(
        rows[1]["status"],
        json!("in_progress"),
        "the last declared row stays active"
    );
    assert_eq!(
        rows[0]["status"],
        json!("done"),
        "the earlier active row settles to done"
    );
}

#[test]
fn test_status_aliases_are_normalized() {
    let ops = parse_step_operations(&json!({"operations": [
        {"op": "update", "index": 1, "status": "completed"},
        {"op": "update", "index": 2, "status": "running"},
        {"op": "update", "index": 3, "status": "skip"},
    ]}));
    let existing = vec![
        json!({"title": "A", "status": "pending"}),
        json!({"title": "B", "status": "pending"}),
        json!({"title": "C", "status": "pending"}),
    ];
    let (rows, _note) = apply_step_operations(&existing, &ops);
    assert_eq!(rows[0]["status"], json!("done"), "completed -> done");
    assert_eq!(
        rows[1]["status"],
        json!("in_progress"),
        "running -> in_progress"
    );
    assert_eq!(rows[2]["status"], json!("skipped"), "skip -> skipped");
}

#[test]
fn test_format_plan_status_reports_authoritative_state() {
    let empty = format_plan_status(&[]);
    assert!(empty.contains("No plan has been declared"), "{empty}");

    let steps = vec![
        json!({"title": "Survey Changes", "status": "done"}),
        json!({"title": "Apply Fixes", "status": "in_progress"}),
        json!({"title": "Run Test Suites", "status": "pending"}),
        json!({"title": "Ship Release Notes", "status": "skipped"}),
    ];
    let out = format_plan_status(&steps);
    assert!(out.contains("1/4 steps done"), "{out}");
    assert!(out.contains("2 still open"), "{out}");
    assert!(out.contains("1. Survey Changes [x] done"), "{out}");
    assert!(out.contains("2. Apply Fixes [>] in_progress"), "{out}");
    assert!(out.contains("4. Ship Release Notes [-] skipped"), "{out}");
    // v5.3.0: the card is editable, no longer "locked".
    assert!(out.contains("fully editable"), "{out}");
    assert!(
        !out.contains("locked"),
        "the locked language must be gone: {out}"
    );
}

// ---------- v5.3.2: recovery settles frozen plan cards ----------

#[test]
fn test_recovery_settles_frozen_plan_card_v5_3_2() {
    // A turn killed mid-flight by a server restart leaves its message in
    // 'streaming' status and its plan card frozen with open rows. Recovery
    // must settle BOTH: the persisted plan table AND the steps segment
    // baked into the interrupted message — open rows become `failed` so the
    // frozen card never renders as if work were still live.
    let (_dir, db) = open_db();
    let cid = conv_id(&db);

    // Simulate the interrupted turn: a streaming assistant message carrying a
    // steps segment, plus the persisted plan with open rows.
    let msg = db
        .add_message(
            &cid,
            "assistant",
            "partial output",
            "",
            &json!([]),
            &json!({}),
            &json!([{"type": "steps", "steps": [
                {"title": "Stage One", "status": "done"},
                {"title": "Stage Two", "status": "in_progress"},
                {"title": "Stage Three", "status": "pending"},
            ]}]),
            "streaming",
        )
        .expect("add message");
    let mid = msg["id"].as_str().unwrap().to_string();
    db.plan_steps_set(
        &cid,
        &[
            json!({"title": "Stage One", "status": "done"}),
            json!({"title": "Stage Two", "status": "in_progress"}),
            json!({"title": "Stage Three", "status": "pending"}),
        ],
    )
    .unwrap();

    let report = db.recover_orphaned_state();
    assert!(
        report["settled_plans"]
            .as_array()
            .map(|a| a.contains(&json!(cid)))
            .unwrap_or(false),
        "the interrupted conversation must be reported as settled: {report}"
    );

    // Persisted plan: open rows settled to failed, completed rows untouched.
    let rows = db.plan_steps_get(&cid);
    assert_eq!(
        rows[0]["status"],
        json!("done"),
        "a done row is never touched"
    );
    assert_eq!(
        rows[1]["status"],
        json!("failed"),
        "a frozen in_progress row is settled"
    );
    assert_eq!(
        rows[2]["status"],
        json!("failed"),
        "a frozen pending row is settled"
    );
    assert!(
        !db.plan_steps_has_open(&cid),
        "no open rows remain after recovery"
    );

    // The interrupted message's steps segment is settled too, so the chat
    // history render of the frozen card is honest.
    let msgs = db.get_messages(&cid);
    let frozen = msgs
        .iter()
        .find(|m| m["id"].as_str() == Some(mid.as_str()))
        .expect("message exists");
    let segs = frozen["segments"].as_array().cloned().unwrap_or_default();
    let steps_seg = segs
        .iter()
        .find(|s| s["type"].as_str() == Some("steps"))
        .expect("steps segment survives");
    let frozen_rows = steps_seg["steps"].as_array().cloned().unwrap_or_default();
    assert_eq!(
        frozen_rows[1]["status"],
        json!("failed"),
        "frozen card row 1 settled"
    );
    assert_eq!(
        frozen_rows[2]["status"],
        json!("failed"),
        "frozen card row 2 settled"
    );
    assert_eq!(
        frozen_rows[0]["status"],
        json!("done"),
        "completed row untouched"
    );

    // The message itself is no longer 'streaming'.
    assert_eq!(
        frozen["status"].as_str().unwrap_or(""),
        "error",
        "interrupted message marked errored"
    );

    // The resume note tells the next turn to verify and repair the card.
    let note = db
        .agent_note_get(&cid)
        .and_then(|v| v["note"].as_str().map(String::from))
        .unwrap_or_default();
    assert!(
        note.contains("auto-settled"),
        "resume note must mention the auto-settled card: {note}"
    );
    assert!(
        note.contains("update_steps"),
        "resume note must direct the model to repair via update_steps"
    );
}

#[test]
fn test_recovery_leaves_fully_complete_plan_untouched_v5_3_2() {
    // A fully-completed plan must NOT be touched by recovery — only genuinely
    // open rows are settled.
    let (_dir, db) = open_db();
    let cid = conv_id(&db);
    db.plan_steps_set(
        &cid,
        &[
            json!({"title": "Stage One", "status": "done"}),
            json!({"title": "Stage Two", "status": "skipped"}),
        ],
    )
    .unwrap();
    let report = db.recover_orphaned_state();
    let settled = report["settled_plans"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !settled.contains(&json!(cid)),
        "a complete plan is not 'settled': {report}"
    );
    let rows = db.plan_steps_get(&cid);
    assert_eq!(rows[0]["status"], json!("done"));
    assert_eq!(rows[1]["status"], json!("skipped"));
}

// The StepOp/StepOpKind types are part of the public surface; keep them exercised
// so a refactor can't silently drop them.
#[test]
fn test_step_op_kinds_are_distinct() {
    assert_ne!(StepOpKind::Add, StepOpKind::Update);
    assert_ne!(StepOpKind::Update, StepOpKind::Delete);
    let op = StepOp {
        kind: StepOpKind::Add,
        index: Some(0),
        title: Some("X".into()),
        status: Some("pending".into()),
    };
    assert_eq!(op.kind, StepOpKind::Add);
}
// ---------- End-to-end: a declared plan persists through a real turn ----------

#[tokio::test]
async fn test_plan_persists_through_turn_and_survives_restart() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let step_no = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sn = step_no.clone();

    let mock_llm = common::start_mock_http(move |path, _body| {
        if path.ends_with("/chat/completions") {
            let n = sn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                // Declare a 2-step plan, first row in progress
                let c = json!({
                    "choices": [{"index": 0, "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_plan",
                            "type": "function",
                            "function": {
                                "name": "update_steps",
                                "arguments": "{\"steps\":[{\"title\":\"First Stage\",\"status\":\"in_progress\"},{\"title\":\"Second Stage\",\"status\":\"pending\"}]}"
                            }
                        }]
                    }}]
                }).to_string();
                (200, "text/event-stream", format!("data: {c}\n\ndata: [DONE]\n\n"))
            } else if n == 1 {
                // Read the plan back with get_steps
                let c = json!({
                    "choices": [{"index": 0, "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_get",
                            "type": "function",
                            "function": {"name": "get_steps", "arguments": "{}"}
                        }]
                    }}]
                }).to_string();
                (200, "text/event-stream", format!("data: {c}\n\ndata: [DONE]\n\n"))
            } else if n == 2 {
                // Flip first row done, second in_progress
                let c = json!({
                    "choices": [{"index": 0, "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_flip",
                            "type": "function",
                            "function": {
                                "name": "update_steps",
                                "arguments": "{\"steps\":[{\"title\":\"First Stage\",\"status\":\"done\"},{\"title\":\"Second Stage\",\"status\":\"in_progress\"}]}"
                            }
                        }]
                    }}]
                }).to_string();
                (200, "text/event-stream", format!("data: {c}\n\ndata: [DONE]\n\n"))
            } else {
                let c = json!({"choices": [{"index": 0, "delta": {"content": "Turn one complete."}}]}).to_string();
                (200, "text/event-stream", format!("data: {c}\n\ndata: [DONE]\n\n"))
            }
        } else {
            (200, "application/json", json!({"choices": [{"message": {"content": "TITLE: Plan Framework"}}]}).to_string())
        }
    })
    .await;

    env.db
        .set_setting(
            "llm_connection",
            &json!({"type": "llama_cpp", "base_url": format!("{mock_llm}/v1"), "model": "mock-model"}),
        )
        .unwrap();
    agy_local_web::config::invalidate_config_cache();

    let conv = env
        .db
        .create_conversation(
            "New Chat",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_q, handle) = env.manager.start_or_queue(&cid, "do the two-stage task");
    if let Some(h) = handle {
        h.await.unwrap();
    }

    // The turn declared -> read -> flipped the plan; every write persisted.
    let persisted = env.db.plan_steps_get(&cid);
    assert_eq!(
        persisted.len(),
        2,
        "plan must be persisted after the turn: {persisted:?}"
    );
    assert_eq!(persisted[0]["title"], json!("First Stage"));
    assert_eq!(persisted[1]["title"], json!("Second Stage"));

    // The get_steps tool result must have carried the authoritative plan text
    // back into the model's context (visible in the persisted tool log).
    let msgs = env.db.get_messages(&cid);
    let tools_blob = serde_json::to_string(&msgs).unwrap_or_default();
    assert!(
        tools_blob.contains("Persisted plan for this conversation"),
        "get_steps result must render the persisted plan into the transcript"
    );
    assert!(
        tools_blob.contains("First Stage"),
        "get_steps result must name the plan rows: {tools_blob}"
    );

    // Restart simulation: reopen the SAME Postgres schema with a fresh handle.
    let pg_url = common::test_pg_url();
    let sc = env.db.db_schema().to_string();
    let db2 = Database::open_pg(&pg_url, Some(&sc), env.db.db_path()).unwrap();
    let rehydrated = db2.plan_steps_get(&cid);
    assert_eq!(
        rehydrated.len(),
        2,
        "plan must survive a database reopen: {rehydrated:?}"
    );
    assert_eq!(rehydrated[0]["title"], json!("First Stage"));
    // The turn ended with row 2 still open, so finalize settles it to done;
    // either way the row set and titles must be intact.
    assert!(rehydrated.iter().all(|s| s["title"].is_string()));
}

// ---------- v5.3.0 end-to-end: index-based CRUD through a real turn ----------
//
// The v5.2.3 "oscillation" scenario (the model resends the FULL card each time
// it flips a row, and two titles cross-match under a filler-counting overlap
// rule) is a NON-ISSUE under the new design: the model owns the card and an
// index-less `steps` payload is an authoritative full-card replacement, so a
// deliberate re-declaration can never silently clobber a sibling row.
//
// This test exercises the real dispatch path instead — `update_steps`
// operations keyed off 1-based indexes (`add` / `update` / `delete`) driving a
// 4-row card down to 3, then a final full-card flip — and asserts the EXACT
// persisted card after the turn settles. It is the guarantee that replaces the
// old oscillation regression: index operations land on exactly the rows they
// name, through a live turn, and survive into the database.

#[tokio::test]
async fn test_index_crud_operations_stick_through_real_turn_v5_3_0() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let step_no = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sn = step_no.clone();

    // A full-card (index-less `steps`) write — the legacy cadence.
    let full_card_payload = |steps: Vec<Value>| -> String {
        let c = json!({
            "choices": [{"index": 0, "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call_full",
                    "type": "function",
                    "function": {
                        "name": "update_steps",
                        "arguments": serde_json::to_string(&json!({"steps": steps})).unwrap()
                    }
                }]
            }}]
        })
        .to_string();
        format!("data: {c}\n\ndata: [DONE]\n\n")
    };

    // An index-based CRUD operations write.
    let crud_payload = |ops: Vec<Value>| -> String {
        let c = json!({
            "choices": [{"index": 0, "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call_crud",
                    "type": "function",
                    "function": {
                        "name": "update_steps",
                        "arguments": serde_json::to_string(&json!({"operations": ops})).unwrap()
                    }
                }]
            }}]
        })
        .to_string();
        format!("data: {c}\n\ndata: [DONE]\n\n")
    };

    let mock_llm = common::start_mock_http(move |path, _body| {
        if path.ends_with("/chat/completions") {
            let n = sn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                // Declare a 4-row plan; the first two titles are the REAL
                // production pair that cross-matched under the old overlap rule.
                (200, "text/event-stream", full_card_payload(vec![
                    json!({"title": "Implement Web Detection And Restart", "status": "in_progress"}),
                    json!({"title": "Add Web Banner And Hidden Restart", "status": "pending"}),
                    json!({"title": "Port Feature To Windows Repo", "status": "pending"}),
                    json!({"title": "Ship Release Notes", "status": "pending"}),
                ]))
            } else if n == 1 {
                // Index CRUD against the CURRENT plan: close row 1, insert a new
                // row before row 3, delete row 4. One call, three index ops.
                (200, "text/event-stream", crud_payload(vec![
                    json!({"op": "update", "index": 1, "status": "done"}),
                    json!({"op": "add", "index": 2, "title": "Verify Detection Works", "status": "done"}),
                    json!({"op": "delete", "index": 4}),
                ]))
            } else if n == 2 {
                // Final full-card flip: row 1 now active, the rest closed.
                (200, "text/event-stream", full_card_payload(vec![
                    json!({"title": "Implement Web Detection And Restart", "status": "done"}),
                    json!({"title": "Verify Detection Works", "status": "in_progress"}),
                    json!({"title": "Add Web Banner And Hidden Restart", "status": "done"}),
                    json!({"title": "Port Feature To Windows Repo", "status": "done"}),
                ]))
            } else {
                let c = json!({"choices": [{"index": 0, "delta": {"content": "All stages complete."}}]}).to_string();
                (200, "text/event-stream", format!("data: {c}\n\ndata: [DONE]\n\n"))
            }
        } else {
            (200, "application/json", json!({"choices": [{"message": {"content": "TITLE: Index CRUD Regression"}}]}).to_string())
        }
    })
    .await;

    env.db
        .set_setting(
            "llm_connection",
            &json!({"type": "llama_cpp", "base_url": format!("{mock_llm}/v1"), "model": "mock-model"}),
        )
        .unwrap();
    agy_local_web::config::invalidate_config_cache();

    let conv = env
        .db
        .create_conversation(
            "New Chat",
            env.dir.path().to_str().unwrap(),
            "auto",
            "auto",
            "mock-model",
            "",
            false,
            true,
            false,
            false,
            &[],
            "medium",
        )
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_q, handle) = env.manager.start_or_queue(&cid, "run the CRUD task");
    if let Some(h) = handle {
        h.await.unwrap();
    }

    // Exact persisted card: index ops landed on the rows they named and the
    // full-card flip stuck. `finalize_steps` settles the active row to done at
    // turn end (status "done"), so every row is `done` and the order is intact.
    let persisted = env.db.plan_steps_get(&cid);
    let expected = vec![
        json!({"title": "Implement Web Detection And Restart", "status": "done"}),
        json!({"title": "Verify Detection Works", "status": "done"}),
        json!({"title": "Add Web Banner And Hidden Restart", "status": "done"}),
        json!({"title": "Port Feature To Windows Repo", "status": "done"}),
    ];
    assert_eq!(
        persisted, expected,
        "index CRUD + full-card flip must persist exactly"
    );
    assert_eq!(
        persisted.len(),
        4,
        "add(+1) and delete(-1) net to the original row count"
    );
    assert!(
        !env.db.plan_steps_has_open(&cid),
        "a fully-completed plan must report no open rows"
    );
    let active: Vec<_> = persisted
        .iter()
        .filter(|s| s["status"] == json!("in_progress"))
        .collect();
    assert!(
        active.is_empty(),
        "turn settles with every row closed: {persisted:?}"
    );
}

#[test]
fn test_backward_activation_keeps_requested_step_and_reverts_later_v5_4_1() {
    let existing = vec![
        json!({"title": "Inspect Code", "status": "pending"}),
        json!({"title": "Edit Files", "status": "pending"}),
        json!({"title": "Run Tests", "status": "in_progress"}),
    ];
    let ops = parse_step_operations(&json!({"operations": [
        {"op": "update", "index": 1, "status": "in_progress"},
    ]}));
    let (rows, _) = apply_step_operations(&existing, &ops);
    assert_eq!(
        rows[0]["status"],
        json!("in_progress"),
        "requested earlier step must stay active"
    );
    assert_eq!(
        rows[2]["status"],
        json!("pending"),
        "previously active later step reverts to pending"
    );
}

#[test]
fn test_title_match_fallback_and_one_based_error_indexes_v5_4_1() {
    let existing = vec![
        json!({"title": "Inspect Code", "status": "in_progress"}),
        json!({"title": "Run Tests", "status": "pending"}),
    ];
    let ops = parse_step_operations(&json!({"operations": [
        {"op": "update", "title": "run tests", "status": "done"},
        {"op": "update", "index": 9, "status": "done"},
    ]}));
    let (rows, note) = apply_step_operations(&existing, &ops);
    assert_eq!(
        rows[1]["status"],
        json!("done"),
        "title fallback should match case-insensitively"
    );
    let note = note.expect("out-of-range note expected");
    assert!(
        note.contains("index 9 out of range"),
        "must report 1-based index, got: {note}"
    );
}

#[test]
fn test_auto_start_next_pending_step_reports_real_index_v5_4_1() {
    let rows = vec![
        json!({"title": "First", "status": "done"}),
        json!({"title": "Second", "status": "pending"}),
        json!({"title": "Third", "status": "pending"}),
    ];
    let (next, started) = auto_start_next_pending_step(&rows);
    assert_eq!(next[1]["status"], json!("in_progress"));
    assert_eq!(
        started,
        Some((2, "Second".to_string())),
        "must report 1-based step 2, not hardcoded step 1"
    );
}

#[test]
fn test_format_plan_sync_reminder_triggers_after_two_stale_turns_v5_5_2() {
    let open = vec![
        json!({"title": "Inspect Code", "status": "done"}),
        json!({"title": "Apply Fixes", "status": "in_progress"}),
        json!({"title": "Verify Tests", "status": "pending"}),
    ];
    assert!(format_plan_sync_reminder(&open, 0).is_none());
    assert!(format_plan_sync_reminder(&open, 1).is_none());
    let msg =
        format_plan_sync_reminder(&open, 2).expect("reminder expected at 2 stale turns (v5.5.2)");
    assert!(msg.contains("Step 2/3"), "{msg}");
    assert!(msg.contains("Apply Fixes"), "{msg}");
    assert!(msg.contains("update_steps"), "{msg}");
    // Reminder names the active step, asks to finish or transition before pending work, and embeds the card.
    assert!(msg.contains("in_progress for 2 tool steps"), "{msg}");
    assert!(msg.contains("before starting pending work"), "{msg}");
    assert!(
        msg.contains("Persisted plan for this conversation"),
        "{msg}"
    );

    let closed = vec![
        json!({"title": "Inspect Code", "status": "done"}),
        json!({"title": "Apply Fixes", "status": "done"}),
    ];
    assert!(format_plan_sync_reminder(&closed, 5).is_none());
}
