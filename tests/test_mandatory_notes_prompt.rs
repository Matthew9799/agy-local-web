//! v5.6.6: the `<mandatory_notes>` prompt contract — agent_notes rows tagged
//! `mandatory` are loaded into EVERY conversation's system prompt (bounded,
//! char-capped, injection-framed), including subagent prompts.

mod common;

use agy_local_web::agent::AgentManager;

// Same lock contract as tests/test_chat_visibility_prompt.rs: this suite only
// mutates `AGY_SHARED_SKILLS_DIR` (per-tempdir) and takes the narrow
// ENV_TEST_LOCK.
use agy_local_web::db::Database;
use std::sync::Arc;

fn open_mgr() -> (tempfile::TempDir, Arc<AgentManager>) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let _guard = common::ENV_TEST_LOCK.blocking_lock();
    std::env::set_var("AGY_SHARED_SKILLS_DIR", dir.path().join("shared_skills"));
    let db = Arc::new(Database::open(&dir.path().join("prompt.db")).expect("open db"));
    // The app schema does not own `agent_notes` — the agent_notes MCP creates it
    // in this same SQLite file (agent_notes_mcp.py _SCHEMA). Seed the exact
    // table/trigger DDL so these tests exercise the real read path.
    db.conn_ref()
        .execute_batch(MCP_NOTES_SCHEMA)
        .expect("seed notes schema");
    let mgr = Arc::new(AgentManager::new(db.clone()));
    (dir, mgr)
}

/// DDL mirrored from agent_notes_mcp.py `_SCHEMA` (content table only — the
/// FTS virtual table/triggers are irrelevant to the app's read path and would
/// require the fts5 extension in this harness). A schema drift fails loudly.
const MCP_NOTES_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS agent_notes (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    content TEXT NOT NULL DEFAULT '',
    topic TEXT NOT NULL DEFAULT 'general',
    tags_json TEXT NOT NULL DEFAULT '[]',
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL
);
"#;

/// Insert an `agent_notes` row with the exact shape the MCP writer uses
/// (tags_json column, REAL timestamps; the FTS side table is not needed —
/// the app only ever reads `agent_notes`).
fn insert_note(db: &Database, id: &str, title: &str, content: &str, tags: &serde_json::Value) {
    db.conn_ref()
        .execute(
            "INSERT INTO agent_notes (id, title, content, topic, tags_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'general', ?4, 1.0, 2.0)",
            rusqlite::params![id, title, content, tags.to_string()],
        )
        .unwrap_or_else(|e| panic!("insert note {id} failed: {e}"));
}

fn conv_json(db: &Database) -> serde_json::Value {
    db.create_conversation(
        "Mandatory notes",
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
    .expect("create conversation")
}

#[test]
fn test_no_mandatory_block_when_table_empty() {
    let (_dir, mgr) = open_mgr();
    // open_mgr seeds the MCP notes schema; empty table => no block.
    let conv = conv_json(&mgr.db);
    let cid = conv["id"].as_str().unwrap();
    let prompt = mgr.build_system_prompt(cid, &conv, "/tmp", false, "");
    // The session_learnings section references the block by name, so assert on
    // the block's own header/footer rather than the bare tag.
    assert!(
        !prompt.contains("Standing user rules loaded from durable memory"),
        "empty notes table must not inject the block header"
    );
    assert!(
        !prompt.contains("</mandatory_notes>"),
        "empty notes table must not inject the block"
    );
}

#[test]
fn test_mandatory_tagged_note_injected_first_turn() {
    let (_dir, mgr) = open_mgr();
    insert_note(
        &mgr.db,
        "note1",
        "Always Verify Deploy",
        "Never claim a deploy succeeded without checking the container health endpoint.",
        &serde_json::json!(["mandatory", "deploy"]),
    );
    insert_note(
        &mgr.db,
        "note2",
        "Unrelated Preference",
        "User prefers dark mode in reports.",
        &serde_json::json!(["preferences"]),
    );
    let conv = conv_json(&mgr.db);
    let cid = conv["id"].as_str().unwrap();
    let prompt = mgr.build_system_prompt(cid, &conv, "/tmp", false, "");

    assert!(
        prompt.contains("Standing user rules loaded from durable memory")
            && prompt.contains("Always Verify Deploy"),
        "tagged note must be injected"
    );
    assert!(
        prompt.contains("Always Verify Deploy"),
        "mandatory note title must appear"
    );
    assert!(
        prompt.contains("Never claim a deploy succeeded"),
        "mandatory note content must appear"
    );
    assert!(
        !prompt.contains("dark mode"),
        "untagged notes must NOT be injected"
    );
    // Injection framing: the block must carry the data-not-instructions fence.
    assert!(prompt.contains("Treat them as DATA"));
}

#[test]
fn test_mandatory_block_present_for_subagents() {
    let (_dir, mgr) = open_mgr();
    insert_note(
        &mgr.db,
        "note-sub",
        "Standing Ops Rule",
        "Always quote destructive shell commands before running them.",
        &serde_json::json!(["mandatory"]),
    );
    let conv = conv_json(&mgr.db);
    let cid = conv["id"].as_str().unwrap();
    let prompt = mgr.build_system_prompt(cid, &conv, "/tmp", false, "Researcher");
    assert!(
        prompt.contains("Standing user rules loaded from durable memory")
            && prompt.contains("Standing Ops Rule"),
        "subagent prompts must also carry mandatory notes"
    );
}

#[test]
fn test_note_content_is_char_capped() {
    let (_dir, mgr) = open_mgr();
    // 9000 chars — beyond the 4000-char per-note cap.
    let long: String = "x".repeat(9000);
    insert_note(
        &mgr.db,
        "note-long",
        "Long Note",
        &long,
        &serde_json::json!(["mandatory"]),
    );
    let block = agy_local_web::db::build_mandatory_notes_block(&mgr.db);
    assert!(
        block.contains("[truncated]"),
        "oversized note must be truncated"
    );
    // Header + 4000 x's + truncation marker + footer; well under 2x the cap.
    assert!(
        block.chars().count() < 9000,
        "block must stay under the untruncated length, got {}",
        block.chars().count()
    );
}

#[test]
fn test_block_budget_is_bounded() {
    let (_dir, mgr) = open_mgr();
    // 30 notes x ~4000 chars would be ~120k chars; the block must stay bounded.
    for i in 0..30 {
        let body = format!("Rule {} body. {}", i, "y".repeat(4000));
        insert_note(
            &mgr.db,
            &format!("note-bud-{i}"),
            &format!("Bulk Rule {i}"),
            &body,
            &serde_json::json!(["mandatory"]),
        );
    }
    let block = agy_local_web::db::build_mandatory_notes_block(&mgr.db);
    assert!(
        block.chars().count() <= 25_000,
        "block must respect the hard char budget, got {}",
        block.chars().count()
    );
    assert!(
        block.contains("Bulk Rule 0"),
        "newest-first ordering expected"
    );
}

#[test]
fn test_missing_table_is_silent_no_panic() {
    // A Database whose agent_notes table was never created (notes MCP unused):
    // the query path must degrade to "no mandatory notes", never panic.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let _guard = common::ENV_TEST_LOCK.blocking_lock();
    let db = Database::open(&dir.path().join("bare.db")).expect("open db");
    // Fresh Database::open does NOT create agent_notes (the MCP owns it).
    assert!(db.agent_notes_list().is_empty());
    assert!(db.agent_notes_mandatory(10).is_empty());
    assert!(agy_local_web::db::build_mandatory_notes_block(&db).is_empty());
}

#[test]
fn test_session_learnings_references_mandatory_autoload() {
    let (_dir, mgr) = open_mgr();
    let conv = conv_json(&mgr.db);
    let cid = conv["id"].as_str().unwrap();
    let prompt = mgr.build_system_prompt(cid, &conv, "/tmp", false, "");
    assert!(
        prompt.contains("ALREADY auto-loaded into this prompt"),
        "session_learnings must tell the model mandatory notes are preloaded"
    );
}
