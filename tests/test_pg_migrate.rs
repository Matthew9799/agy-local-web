use agy_local_web::db::pg_migrate::{migrate_sqlite_to_pg, pg_schema_ddl};
use agy_local_web::db::Database;

#[test]
fn pg_schema_ddl_is_idempotent_and_complete() {
    let ddl = pg_schema_ddl();
    for table in [
        "conversations",
        "messages",
        "settings",
        "sessions",
        "personas",
        "templates",
        "artifacts",
        "passkeys",
        "schedules",
        "agent_resume_notes",
        "plan_steps",
        "workflows",
        "workflow_steps",
        "workflow_templates",
        "schedule_runs",
        "subagent_runs",
    ] {
        assert!(
            ddl.contains(&format!("CREATE TABLE IF NOT EXISTS {table}")),
            "{table}"
        );
    }
    assert!(ddl.contains("ON DELETE CASCADE"));
    assert!(ddl.contains("UNIQUE(workflow_id, step_no)"));
}

#[test]
fn pg_migrate_copies_sqlite_to_postgres_and_verifies() {
    let Ok(url) = std::env::var("AGY_PG_TEST_URL") else {
        eprintln!("skipping: AGY_PG_TEST_URL not set");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("src.db");
    let db = Database::open(&db_path).unwrap();
    let conv = db
        .create_conversation(
            "PG Migration Probe",
            "/tmp",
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
    db.add_message(
        &cid,
        "user",
        "hello postgres",
        "",
        &serde_json::json!([]),
        &serde_json::json!({}),
        &serde_json::json!([]),
        "done",
    )
    .unwrap();
    db.set_setting("pg_probe", &serde_json::json!("yes"))
        .unwrap();
    drop(db);

    let report = migrate_sqlite_to_pg(&db_path, &url).expect("migration should succeed");
    assert!(report.total_rows > 0);
    assert!(report
        .tables
        .iter()
        .any(|(t, n)| t == "conversations" && *n >= 1));
    assert!(report
        .tables
        .iter()
        .any(|(t, n)| t == "messages" && *n >= 1));

    // Idempotent: second run must not error or change counts.
    let again = migrate_sqlite_to_pg(&db_path, &url).expect("second run should succeed");
    assert_eq!(again.total_rows, report.total_rows);
}
