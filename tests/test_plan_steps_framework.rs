//! v5.2.0: persisted plan-steps framework — DB round-trip, freeze/reconcile
//! semantics, and the `get_steps` status formatter.

mod common;

use agy_local_web::db::Database;
use agy_local_web::tools::{format_plan_status, reconcile_plan};
use serde_json::json;

fn open_db() -> (tempfile::TempDir, std::sync::Arc<Database>) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let db = std::sync::Arc::new(Database::open(&dir.path().join("plan.db")).expect("open db"));
    (dir, db)
}

fn conv_id(db: &Database) -> String {
    let conv = db
        .create_conversation("Plan framework", "/tmp", "auto", "auto", "m", "", false, true, false, false, &[], "medium")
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
    assert!(!db.plan_steps_has_open(&cid), "fully-completed plan has no open rows");

    // Delete removes the row
    assert!(db.plan_steps_delete(&cid));
    assert!(db.plan_steps_get(&cid).is_empty());
    assert!(!db.plan_steps_delete(&cid), "second delete is a no-op");
}

#[test]
fn test_plan_steps_survive_database_reopen() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("reopen.db");
    let cid;
    {
        let db = Database::open(&path).unwrap();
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
    // Fresh handle = process restart
    let db = Database::open(&path).unwrap();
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
    db.plan_steps_set(&cid, &[json!({"title": "Only Step", "status": "pending"})]).unwrap();
    assert!(!db.plan_steps_get(&cid).is_empty());
    assert!(db.delete_conversation(&cid));
    assert!(
        db.plan_steps_get(&cid).is_empty(),
        "plan row must be removed with its conversation"
    );
}

#[test]
fn test_reconcile_plan_first_call_fixes_the_plan() {
    let incoming = vec![
        json!({"title": "Survey Changes", "status": "in_progress"}),
        json!({"title": "Apply Fixes", "status": "pending"}),
    ];
    let (rows, note) = reconcile_plan(&[], &incoming);
    assert_eq!(rows, incoming, "first call declares the plan verbatim");
    assert!(note.is_none(), "first call carries no violation note");
}

#[test]
fn test_reconcile_plan_partial_payload_never_drops_rows() {
    let existing = vec![
        json!({"title": "Survey Changes", "status": "done"}),
        json!({"title": "Apply Fixes", "status": "in_progress"}),
        json!({"title": "Run Test Suites", "status": "pending"}),
    ];
    // Model only mentions the row it is thinking about
    let (rows, _note) = reconcile_plan(&existing, &[json!({"title": "Apply Fixes", "status": "done"})]);
    assert_eq!(rows.len(), 3, "unmentioned rows must survive a partial payload");
    assert_eq!(rows[1]["status"], json!("done"));
    assert_eq!(rows[2]["status"], json!("pending"));
}

#[test]
fn test_reconcile_plan_locks_row_set_against_growth() {
    let existing = vec![
        json!({"title": "Survey Changes", "status": "done"}),
        json!({"title": "Apply Fixes", "status": "in_progress"}),
        json!({"title": "Run Test Suites", "status": "pending"}),
    ];
    // Model tries to append a brand-new, vocabulary-unrelated row
    let (rows, note) = reconcile_plan(
        &existing,
        &[
            json!({"title": "Apply Fixes", "status": "done"}),
            json!({"title": "Zebra Quantum Flurb", "status": "pending"}),
        ],
    );
    assert_eq!(rows.len(), 3, "the card must never grow beyond its declared rows");
    assert_eq!(rows[1]["status"], json!("done"));
    let note = note.expect("growth attempt must be reported");
    assert!(note.contains("locked"), "note must explain the freeze: {note}");
    assert!(note.contains("Zebra Quantum Flurb"), "note must name the folded row: {note}");
}

#[test]
fn test_reconcile_plan_renames_keep_locked_title() {
    let existing = vec![
        json!({"title": "Survey Changes", "status": "done"}),
        json!({"title": "Apply Fixes", "status": "in_progress"}),
    ];
    // Reworded label resolves to the same row; the locked title is kept
    let (rows, _note) = reconcile_plan(
        &existing,
        &[json!({"title": "apply the fixes now", "status": "done"})],
    );
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["title"], json!("Apply Fixes"), "locked title must win");
    assert_eq!(rows[1]["status"], json!("done"));
}

#[test]
fn test_reconcile_plan_rejects_bulk_close_out() {
    let existing = vec![
        json!({"title": "Survey Changes", "status": "done"}),
        json!({"title": "Apply Fixes", "status": "in_progress"}),
        json!({"title": "Run Test Suites", "status": "pending"}),
        json!({"title": "Ship Release Notes", "status": "pending"}),
    ];
    // The "forgot to update all session, then marked everything done" pattern
    let (rows, note) = reconcile_plan(
        &existing,
        &[
            json!({"title": "Apply Fixes", "status": "done"}),
            json!({"title": "Run Test Suites", "status": "done"}),
        ],
    );
    assert_eq!(rows, existing, "bulk close-out must be rejected outright");
    let note = note.expect("rejection must be explained");
    assert!(note.contains("Bulk close-out rejected"), "{note}");
}

#[test]
fn test_reconcile_plan_allows_legitimate_single_flip() {
    let existing = vec![
        json!({"title": "Survey Changes", "status": "done"}),
        json!({"title": "Apply Fixes", "status": "in_progress"}),
        json!({"title": "Run Test Suites", "status": "pending"}),
    ];
    // One row done + next in_progress in the same call is the normal cadence
    let (rows, note) = reconcile_plan(
        &existing,
        &[
            json!({"title": "Apply Fixes", "status": "done"}),
            json!({"title": "Run Test Suites", "status": "in_progress"}),
        ],
    );
    assert!(note.is_none(), "normal one-row-per-stage cadence must not be flagged: {note:?}");
    assert_eq!(rows[1]["status"], json!("done"));
    assert_eq!(rows[2]["status"], json!("in_progress"));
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
    assert!(out.contains("persisted and locked"), "{out}");
}

// ---------- v5.2.3 regression: the card-oscillation bug ----------
//
// The old overlap rule counted stopwords/generic words, so two DIFFERENT
// locked rows matched ("Implement Web Detection And Restart" vs "Add Web
// Banner And Hidden Restart" shared and/web/restart -> >=50%). A full-card
// payload then folded row N+1 into row N and clobbered its status, so the
// visible table oscillated done -> in_progress -> pending across turns and
// the guard rejected legitimate writes against the corrupted state.

#[test]
fn test_reconcile_similar_but_distinct_rows_never_cross_write() {
    let existing = vec![
        json!({"title": "Map Streaming And Banner Architecture", "status": "done"}),
        json!({"title": "Implement Web Detection And Restart", "status": "in_progress"}),
        json!({"title": "Add Web Banner And Hidden Restart", "status": "pending"}),
        json!({"title": "Port Feature To Windows Repo", "status": "pending"}),
    ];
    // Full-card payload flipping row 2 done and row 3 in_progress (the exact
    // cadence that used to clobber row 2 back to in_progress).
    let incoming = vec![
        json!({"title": "Map Streaming And Banner Architecture", "status": "done"}),
        json!({"title": "Implement Web Detection And Restart", "status": "done"}),
        json!({"title": "Add Web Banner And Hidden Restart", "status": "in_progress"}),
        json!({"title": "Port Feature To Windows Repo", "status": "pending"}),
    ];
    let (rows, note) = reconcile_plan(&existing, &incoming);
    assert_eq!(rows[1]["status"], json!("done"), "row 2 flip must stick");
    assert_eq!(rows[2]["status"], json!("in_progress"), "row 3 flip must stick");
    let active: Vec<_> = rows.iter().filter(|s| s["status"] == json!("in_progress")).collect();
    assert_eq!(active.len(), 1, "exactly one active row after the flip");
    assert!(note.is_none(), "legitimate cadence must not be flagged: {note:?}");
}

#[test]
fn test_reconcile_first_claim_wins_on_duplicate_resolution() {
    // Two incoming rows that both resolve to the same locked row: only the
    // first may write it, so the second cannot clobber the first's status.
    let existing = vec![
        json!({"title": "Run Test Suites", "status": "pending"}),
        json!({"title": "Ship Release Notes", "status": "pending"}),
    ];
    let incoming = vec![
        json!({"title": "Run Test Suites", "status": "done"}),
        json!({"title": "run tests suite", "status": "pending"}), // same row, stale status
    ];
    let (rows, _note) = reconcile_plan(&existing, &incoming);
    assert_eq!(rows[0]["status"], json!("done"), "first claim must win");
}

#[test]
fn test_reconcile_terminal_status_is_monotonic() {
    // v5.2.3: a stale full-card payload must never demote a finished row.
    // The model resends the whole plan from memory and can carry an outdated
    // status for an already-done row; writing it back is what made the card
    // oscillate done -> pending -> done across turns.
    let existing = vec![
        json!({"title": "Survey Changes", "status": "done"}),
        json!({"title": "Apply Fixes", "status": "done"}),
        json!({"title": "Run Test Suites", "status": "in_progress"}),
        json!({"title": "Ship Release Notes", "status": "pending"}),
    ];
    // Stale full card: rows 0-1 forgotten back to pending, row 2 active.
    let incoming = vec![
        json!({"title": "Survey Changes", "status": "pending"}),
        json!({"title": "Apply Fixes", "status": "pending"}),
        json!({"title": "Run Test Suites", "status": "in_progress"}),
        json!({"title": "Ship Release Notes", "status": "pending"}),
    ];
    let (rows, _note) = reconcile_plan(&existing, &incoming);
    assert_eq!(rows[0]["status"], json!("done"), "done must never regress to pending");
    assert_eq!(rows[1]["status"], json!("done"), "done must never regress to pending");
    // skipped -> done is the one permitted promotion.
    let existing2 = vec![json!({"title": "Optional Stage", "status": "skipped"})];
    let incoming2 = vec![json!({"title": "Optional Stage", "status": "done"})];
    let (rows2, _note) = reconcile_plan(&existing2, &incoming2);
    assert_eq!(rows2[0]["status"], json!("done"), "skipped may promote to done");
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
        .create_conversation("New Chat", env.dir.path().to_str().unwrap(), "auto", "auto", "mock-model", "", false, true, false, false, &[], "medium")
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_q, handle) = env.manager.start_or_queue(&cid, "do the two-stage task");
    if let Some(h) = handle {
        h.await.unwrap();
    }

    // The turn declared -> read -> flipped the plan; every write persisted.
    let persisted = env.db.plan_steps_get(&cid);
    assert_eq!(persisted.len(), 2, "plan must be persisted after the turn: {persisted:?}");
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

    // Restart simulation: reopen the SAME database file with a fresh handle.
    let db2 = Database::open(env.db.db_path()).unwrap();
    let rehydrated = db2.plan_steps_get(&cid);
    assert_eq!(rehydrated.len(), 2, "plan must survive a database reopen: {rehydrated:?}");
    assert_eq!(rehydrated[0]["title"], json!("First Stage"));
    // The turn ended with row 2 still open, so finalize settles it to done;
    // either way the row set and titles must be intact.
    assert!(rehydrated.iter().all(|s| s["title"].is_string()));
}

// ---------- v5.2.3 end-to-end: the oscillating-card scenario through a real turn ----------
//
// Reproduces the exact production failure: a 3-row plan whose titles share
// filler words ("...And Restart" twice). The model resends the FULL card each
// time it flips a row. Before the fix, the old overlap matcher folded row N+1
// into row N, so the row just marked done was clobbered back to in_progress
// and the persisted card oscillated across turns. After the fix every flip
// sticks and exactly one row is active at a time.

#[tokio::test]
async fn test_plan_card_flips_stick_through_real_turn_v5_2_3() {
    let _guard = common::ENV_LOCK.lock().await;
    let env = common::TestEnv::new();

    let step_no = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sn = step_no.clone();

    let flip_payload = |from: usize, to: usize| -> String {
        let titles = [
            "Implement Web Detection And Restart",
            "Add Web Banner And Hidden Restart",
            "Port Feature To Windows Repo",
        ];
        let mut steps = vec![];
        for (i, title) in titles.iter().enumerate() {
            let st = if i == from { "done" } else if i == to { "in_progress" } else { "pending" };
            steps.push(json!({"title": title, "status": st}));
        }
        let c = json!({
            "choices": [{"index": 0, "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": format!("call_flip_{from}_{to}"),
                    "type": "function",
                    "function": {
                        "name": "update_steps",
                        "arguments": serde_json::to_string(&json!({"steps": steps})).unwrap()
                    }
                }]
            }}]
        }).to_string();
        format!("data: {c}\n\ndata: [DONE]\n\n")
    };

    let mock_llm = common::start_mock_http(move |path, _body| {
        if path.ends_with("/chat/completions") {
            let n = sn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                // Declare the 3-row plan, row 0 active. The first two titles
                // are the REAL production pair that cross-matched under the
                // old filler-counting overlap rule.
                let titles = [
                    "Implement Web Detection And Restart",
                    "Add Web Banner And Hidden Restart",
                    "Port Feature To Windows Repo",
                ];
                let steps: Vec<_> = titles
                    .iter()
                    .enumerate()
                    .map(|(i, t)| json!({"title": t, "status": if i == 0 { "in_progress" } else { "pending" }}))
                    .collect();
                let c = json!({
                    "choices": [{"index": 0, "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_declare",
                            "type": "function",
                            "function": {
                                "name": "update_steps",
                                "arguments": serde_json::to_string(&json!({"steps": steps})).unwrap()
                            }
                        }]
                    }}]
                }).to_string();
                (200, "text/event-stream", format!("data: {c}\n\ndata: [DONE]\n\n"))
            } else if n == 1 {
                (200, "text/event-stream", flip_payload(0, 1))
            } else if n == 2 {
                (200, "text/event-stream", flip_payload(1, 2))
            } else {
                let c = json!({"choices": [{"index": 0, "delta": {"content": "All stages complete."}}]}).to_string();
                (200, "text/event-stream", format!("data: {c}\n\ndata: [DONE]\n\n"))
            }
        } else {
            (200, "application/json", json!({"choices": [{"message": {"content": "TITLE: Oscillation Regression"}}]}).to_string())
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
        .create_conversation("New Chat", env.dir.path().to_str().unwrap(), "auto", "auto", "mock-model", "", false, true, false, false, &[], "medium")
        .unwrap();
    let cid = conv["id"].as_str().unwrap().to_string();

    let (_q, handle) = env.manager.start_or_queue(&cid, "run the three-stage task");
    if let Some(h) = handle {
        h.await.unwrap();
    }

    let persisted = env.db.plan_steps_get(&cid);
    assert_eq!(persisted.len(), 3, "plan must keep its declared rows: {persisted:?}");
    // Every flip in the sequence must have stuck: rows 0 and 1 done, row 2
    // settled by finalize. Before the fix row 1 was clobbered back to
    // in_progress/pending by row 2's fold and the card never settled.
    assert_eq!(persisted[0]["status"], json!("done"), "row 0 flip must persist");
    assert_eq!(persisted[1]["status"], json!("done"), "row 1 flip must persist (the oscillation victim)");
    assert!(
        matches!(persisted[2]["status"].as_str(), Some("done") | Some("in_progress")),
        "row 2 must be active or settled, not clobbered: {persisted:?}"
    );
    let active: Vec<_> = persisted.iter().filter(|s| s["status"] == json!("in_progress")).collect();
    assert!(active.len() <= 1, "at most one active row at settle: {persisted:?}");
}
