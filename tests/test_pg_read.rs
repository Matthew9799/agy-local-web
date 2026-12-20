use agy_local_web::db::pg_migrate::migrate_sqlite_to_pg;
use agy_local_web::db::pg_read::pg_translate;
use agy_local_web::db::Database;

#[test]
fn pg_translate_renumbers_placeholders_and_rowid() {
    assert_eq!(
        pg_translate("SELECT * FROM messages WHERE conversation_id = ?1 AND rowid > ?2"),
        "SELECT * FROM messages WHERE conversation_id = $1 AND seq > $2"
    );
    assert_eq!(
        pg_translate("SELECT '?' AS q, ? FROM t"),
        "SELECT '?' AS q, $1 FROM t"
    );
    assert_eq!(
        pg_translate("SELECT * FROM t WHERE a = ? AND b = ?"),
        "SELECT * FROM t WHERE a = $1 AND b = $2"
    );
    assert_eq!(
        pg_translate("UPDATE passkeys SET sign_count = ?1 WHERE id = ?2 AND sign_count < ?1"),
        "UPDATE passkeys SET sign_count = $1 WHERE id = $2 AND sign_count < $1"
    );
}

#[test]
fn pg_read_serves_personas_templates_artifacts() {
    let Ok(url) = std::env::var("AGY_PG_TEST_URL") else {
        eprintln!("skipping: AGY_PG_TEST_URL not set");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("src.db");
    {
        let db = Database::open(&db_path).unwrap();
        db.create_persona("PG Read Probe", "instructions for pg read")
            .unwrap();
        db.create_template("PG Read Template", "prompt body")
            .unwrap();
        let conv = db
            .create_conversation(
                "PG Read Probe",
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
        db.create_artifact(&cid, "PG Artifact", "body", "markdown")
            .unwrap();
    }
    migrate_sqlite_to_pg(&db_path, &url).expect("replica sync");

    std::env::set_var("AGY_PG_URL", &url);
    std::env::set_var("AGY_PG_READ", "1");
    let db = Database::open(&db_path).unwrap();
    assert!(db.pg_read_enabled(), "PG read pool should be live");

    let personas = db.list_personas();
    assert!(
        personas
            .iter()
            .any(|p| p["name"].as_str() == Some("PG Read Probe")),
        "persona missing from PG read: {personas:?}"
    );
    let templates = db.list_templates();
    assert!(
        templates
            .iter()
            .any(|t| t["name"].as_str() == Some("PG Read Template")),
        "template missing from PG read: {templates:?}"
    );
    let artifacts = db.list_artifacts(None);
    assert!(
        artifacts
            .iter()
            .any(|a| a["title"].as_str() == Some("PG Artifact")),
        "artifact missing from PG read: {artifacts:?}"
    );

    // get_persona must return the PG row.
    let pid = personas
        .iter()
        .find(|p| p["name"].as_str() == Some("PG Read Probe"))
        .and_then(|p| p["id"].as_str())
        .unwrap()
        .to_string();
    let got = db.get_persona(&pid).expect("persona from PG");
    assert_eq!(
        got["instructions"].as_str(),
        Some("instructions for pg read")
    );
}

#[test]
fn pg_read_falls_back_when_url_unreachable() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("src.db");
    {
        let db = Database::open(&db_path).unwrap();
        db.create_persona("SQLite Fallback", "only in sqlite")
            .unwrap();
    }
    // Unreachable PG: pool connect must fail, reads fall back to SQLite.
    std::env::set_var("AGY_PG_URL", "postgres://agy:agytest@127.0.0.1:59999/agy");
    std::env::set_var("AGY_PG_READ", "1");
    let db = Database::open(&db_path).unwrap();
    assert!(!db.pg_read_enabled());
    assert!(db
        .list_personas()
        .iter()
        .any(|p| p["name"].as_str() == Some("SQLite Fallback")));
}

#[test]
fn pg_read_disabled_by_default() {
    std::env::remove_var("AGY_PG_READ");
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("src.db");
    let db = Database::open(&db_path).unwrap();
    assert!(!db.pg_read_enabled());
}

#[tokio::test]
async fn pg_read_and_write_through_safe_inside_tokio_runtime() {
    let Ok(url) = std::env::var("AGY_PG_TEST_URL") else {
        eprintln!("skipping: AGY_PG_TEST_URL not set");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("async_pg.db");
    std::env::set_var("AGY_PG_URL", &url);
    std::env::set_var("AGY_PG_READ", "1");
    let db = Database::open(&db_path).expect("Database::open must not panic inside Tokio");
    assert!(db.pg_read_enabled());
    let created = db
        .create_persona("Async Tokio Probe", "write-through inside runtime")
        .expect("create_persona must not panic inside Tokio");
    let pid = created["id"].as_str().unwrap().to_string();
    assert!(db.get_persona(&pid).is_some());
    assert!(db.delete_persona(&pid));
    let st = db.db_status();
    assert_eq!(st["pg_read_enabled"], serde_json::json!(true));
    assert_eq!(st["pg_reachable"], serde_json::json!(true));
}
