//! Upgrade-path Postgres migration test:
//! Seeds a frozen legacy schema snapshot missing newer columns and tables,
//! runs `Database::open_pg` (`init_schema()`), verifies row preservation,
//! new defaults, and idempotency on a second run.

mod common;

use agy_local_web::db::Database;
use tempfile::TempDir;

#[test]
fn test_upgrade_from_legacy_schema_preserves_rows_and_is_idempotent() {
    let _guard = common::ENV_LOCK.blocking_lock();
    let pg_url = common::test_pg_url();
    let schema = common::new_test_schema_name("mig");
    let tmp = TempDir::new().expect("tempdir");
    let dummy_path = tmp.path().join("unused.db");

    // Create a minimal legacy schema snapshot missing newer columns
    // (reasoning_level, context_used, owner_username, hidden, seq, workflow_id, steps_json)
    // and newer tables (agent_notes, file_owners, llama_kv_snapshots).
    let setup_url = pg_url.clone();
    let setup_schema = schema.clone();
    std::thread::spawn(move || {
        let mut client = postgres::Client::connect(&setup_url, postgres::NoTls).expect("connect pg");
        client
            .batch_execute(&format!(
                r#"
                CREATE SCHEMA "{setup_schema}";
                SET search_path TO "{setup_schema}";
                CREATE TABLE conversations (
                    id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    workspace TEXT NOT NULL DEFAULT '',
                    proxy_mode TEXT NOT NULL DEFAULT 'lms2-proxy',
                    backend TEXT NOT NULL DEFAULT 'strata',
                    model TEXT NOT NULL DEFAULT 'auto',
                    persona_id TEXT NOT NULL DEFAULT 'default',
                    lightweight BIGINT NOT NULL DEFAULT 1,
                    allow_all_tools BIGINT NOT NULL DEFAULT 1,
                    mcp_servers_json TEXT NOT NULL DEFAULT '[]',
                    sdk_conversation_id TEXT,
                    created_at DOUBLE PRECISION NOT NULL DEFAULT 0,
                    updated_at DOUBLE PRECISION NOT NULL DEFAULT 0,
                    pinned BIGINT NOT NULL DEFAULT 0,
                    allow_outside_reads BIGINT NOT NULL DEFAULT 1,
                    review_file_edits BIGINT NOT NULL DEFAULT 1,
                    summary TEXT NOT NULL DEFAULT '',
                    summary_updated_at DOUBLE PRECISION NOT NULL DEFAULT 0
                );
                CREATE TABLE messages (
                    id TEXT PRIMARY KEY,
                    conversation_id TEXT NOT NULL REFERENCES conversations(id),
                    role TEXT NOT NULL DEFAULT '',
                    content TEXT NOT NULL DEFAULT '',
                    thoughts TEXT NOT NULL DEFAULT '',
                    tools_json TEXT NOT NULL DEFAULT '[]',
                    usage_json TEXT NOT NULL DEFAULT '{{}}',
                    status TEXT NOT NULL DEFAULT 'done',
                    created_at DOUBLE PRECISION NOT NULL DEFAULT 0,
                    segments_json TEXT NOT NULL DEFAULT '[]'
                );
                CREATE TABLE schedules (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL DEFAULT '',
                    cron_expr TEXT NOT NULL DEFAULT '',
                    prompt TEXT NOT NULL DEFAULT '',
                    workspace TEXT NOT NULL DEFAULT '',
                    backend TEXT NOT NULL DEFAULT 'strata',
                    persona_id TEXT NOT NULL DEFAULT 'homelab-ops',
                    enabled BIGINT NOT NULL DEFAULT 1,
                    last_run_at DOUBLE PRECISION,
                    last_status TEXT NOT NULL DEFAULT '',
                    last_output TEXT NOT NULL DEFAULT '',
                    last_conversation_id TEXT,
                    next_run_at DOUBLE PRECISION,
                    created_at DOUBLE PRECISION NOT NULL DEFAULT 0
                );
                INSERT INTO conversations (id, title, workspace, created_at, updated_at, allow_all_tools)
                VALUES ('c-legacy', 'Legacy Chat', '/ws', 100.0, 100.0, 1);
                INSERT INTO messages (id, conversation_id, role, content, created_at)
                VALUES ('m-legacy', 'c-legacy', 'user', 'preserve me', 101.0);
                INSERT INTO schedules (id, name, cron_expr, prompt, workspace, enabled, created_at)
                VALUES ('s-legacy', 'Legacy Job', '0 8 * * *', 'ping', '/home/olduser/proj', 1, 102.0);
                "#
            ))
            .expect("seed legacy schema");
    })
    .join()
    .expect("setup thread");

    // First upgrade run.
    let db1 = Database::open_pg(&pg_url, Some(&schema), &dummy_path).expect("upgrade open_pg #1");
    let conv = db1
        .get_conversation("c-legacy")
        .expect("legacy conversation preserved");
    assert_eq!(conv["title"].as_str(), Some("Legacy Chat"));
    assert_eq!(conv["reasoning_level"].as_str(), Some("medium"));
    assert_eq!(conv["context_used"].as_i64(), Some(0));
    assert_eq!(conv["owner_username"].as_str(), Some(""));
    // One-time data migration resets legacy allow_all_tools default from 1 -> 0.
    assert_eq!(conv["allow_all_tools"].as_bool(), Some(false));

    let msgs = db1
        .try_get_messages("c-legacy")
        .expect("legacy messages preserved");
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["content"].as_str(), Some("preserve me"));
    assert_eq!(msgs[0]["hidden"].as_bool(), Some(false));
    assert!(msgs[0]["seq"].is_i64());

    let scheds = db1
        .try_list_schedules()
        .expect("legacy schedules preserved");
    assert_eq!(scheds.len(), 1);
    assert_eq!(scheds[0]["name"].as_str(), Some("Legacy Job"));
    // One-time data migration clears legacy /home/% workspace path.
    assert_eq!(scheds[0]["workspace"].as_str(), Some(""));
    assert_eq!(scheds[0]["workflow_id"].as_str(), Some(""));
    assert_eq!(scheds[0]["steps"], serde_json::json!([]));

    // Second run must be completely idempotent.
    let db2 = Database::open_pg(&pg_url, Some(&schema), &dummy_path).expect("upgrade open_pg #2");
    assert_eq!(db2.try_get_messages("c-legacy").unwrap().len(), 1);
    assert_eq!(db2.try_list_schedules().unwrap().len(), 1);

    // Confirm new tables exist in the upgraded schema.
    let check_url = pg_url.clone();
    let check_schema = schema.clone();
    let tables: Vec<String> = std::thread::spawn(move || {
        let mut client =
            postgres::Client::connect(&check_url, postgres::NoTls).expect("connect pg");
        client
            .query(
                "SELECT table_name FROM information_schema.tables WHERE table_schema = $1",
                &[&check_schema],
            )
            .expect("query tables")
            .into_iter()
            .map(|r| r.get::<_, String>(0))
            .collect()
    })
    .join()
    .expect("check thread");
    for expected in [
        "agent_notes",
        "file_owners",
        "llama_kv_snapshots",
        "_schema_migrations",
    ] {
        assert!(
            tables.iter().any(|t| t == expected),
            "expected upgraded table '{expected}' in {tables:?}"
        );
    }

    drop(db2);
    drop(db1);
    let _ = common::drop_pg_schema(&pg_url, &schema);
}
