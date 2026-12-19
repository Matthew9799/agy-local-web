//! Regression tests for the corrupt-database save failure.
//!
//! The production DB (57 MB, WAL) accumulated btree corruption
//! (duplicate page references, bad page headers) so `PRAGMA
//! integrity_check` reported errors and every write failed with
//! "database disk image is malformed" — while the process still
//! reported healthy and point reads still succeeded. The fix makes
//! `Database::open` fail fast via `PRAGMA quick_check` before
//! `init_schema`, and `set_setting` verifies its write by reading
//! the row back. These tests pin both behaviors.

mod common;

use agy_local_web::db::Database;
use serde_json::json;

#[test]
fn test_database_open_rejects_corrupt_db() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("corrupt.db");
    let db = Database::open(&path).expect("fresh db opens");
    // Seed a row so the file is a real database, then corrupt a page
    // header byte in the middle of the file (not the header itself,
    // which SQLite would refuse differently). quick_check must catch
    // the damage on the next open.
    db.set_setting("seed", &json!("value")).expect("seed write");
    drop(db);

    let mut bytes = std::fs::read(&path).expect("read db file");
    // Corrupt a byte in a data page well past the 100-byte header.
    let offset = 8192usize.min(bytes.len().saturating_sub(1));
    bytes[offset] ^= 0xFF;
    std::fs::write(&path, &bytes).expect("write corrupted db");

    let result = Database::open(&path);
    assert!(
        result.is_err(),
        "Database::open must refuse a corrupt DB instead of starting and failing every save"
    );
    let err = result.err().expect("open must fail").to_string();
    assert!(
        err.contains("integrity") || err.contains("corrupt") || err.contains("malformed"),
        "error should name the integrity failure, got: {err}"
    );
}

#[test]
fn test_set_setting_read_back_roundtrip() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let db = Database::open(&dir.path().join("ok.db")).expect("open db");
    db.set_setting(
        "llm_connection",
        &json!({"type": "llama_cpp", "base_url": "http://127.0.0.1:8080/v1"}),
    )
    .expect("llm_connection save");
    let got = db.get_setting("llm_connection").expect("read back");
    assert_eq!(
        got["base_url"].as_str(),
        Some("http://127.0.0.1:8080/v1"),
        "saved connection must be readable after set_setting"
    );
}

#[test]
fn test_fresh_database_opens_and_is_integrity_ok() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("fresh.db");
    let db = Database::open(&path).expect("fresh db opens");
    db.set_setting("probe", &json!(42)).expect("probe write");
    assert_eq!(db.get_setting("probe"), Some(json!(42)));
}
