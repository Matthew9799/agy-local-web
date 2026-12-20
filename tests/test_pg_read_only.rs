use agy_local_web::db::pg_migrate::migrate_sqlite_to_pg;
use agy_local_web::db::Database;

#[test]
fn pg_read_serves_personas_from_pg_only() {
    let Ok(url) = std::env::var("AGY_PG_TEST_URL") else {
        eprintln!("skipping: AGY_PG_TEST_URL not set");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("src.db");
    {
        let db = Database::open(&db_path).unwrap();
        db.create_persona("PG Only Probe", "served from postgres")
            .unwrap();
    }
    migrate_sqlite_to_pg(&db_path, &url).expect("replica sync");
    // Delete the SQLite file: any successful persona read must come
    // from Postgres, not from a SQLite fallback.
    std::fs::remove_file(&db_path).unwrap();

    std::env::set_var("AGY_PG_URL", &url);
    std::env::set_var("AGY_PG_READ", "1");
    let db = Database::open(&db_path).unwrap();
    assert!(db.pg_read_enabled());
    let personas = db.list_personas();
    assert!(
        personas
            .iter()
            .any(|p| p["name"].as_str() == Some("PG Only Probe")),
        "persona not served from PG: {personas:?}"
    );
}
