//! Manual / one-off SQLite → Postgres sync CLI (v5.11.0).
//!
//! Usage: `agy-pg-migrate <sqlite-path> <postgres-url>`
//! Exits non-zero (with the error on stderr) if the copy or its
//! verification fails — never report success on a partial copy.

use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let src: PathBuf = args
        .next()
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("usage: agy-pg-migrate <sqlite-path> <postgres-url>"))?;
    let pg_url: String = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("usage: agy-pg-migrate <sqlite-path> <postgres-url>"))?;
    let report = agy_local_web::db::pg_migrate::migrate_sqlite_to_pg(&src, &pg_url)?;
    println!(
        "migrated {} rows across {} tables in {}ms",
        report.total_rows,
        report.tables.len(),
        report.duration_ms
    );
    for (table, n) in &report.tables {
        println!("  {table}: {n}");
    }
    Ok(())
}
