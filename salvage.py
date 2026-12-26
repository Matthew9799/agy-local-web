#!/usr/bin/env python3
"""Salvage a corrupt WAL-mode SQLite DB into a fresh, clean file.

Strategy:
- Caller must stop the app and checkpoint any WAL first (if possible), then
  make a byte-copy of the db file (this script opens with `mode=ro&immutable=1`,
  so uncheckpointed `-wal` frames are NOT replayed).
- Read only via URI mode=ro with immutable=1 (no WAL replay, no writes).
- Recreate schema from sqlite_master DDL (tables first, copy rows,
  then indexes/triggers), skipping FTS5 shadow tables which are rebuilt
  from agent_notes.
- Copy rows per-table in bounded batches, skipping rows that raise
  "database disk image is malformed" (logged, not fatal). PK lookups are
  attempted first; full scans are the fallback.
- Rebuild FTS5, VACUUM, verify with PRAGMA integrity_check AND quick_check
  plus a write/read round-trip on a scratch key (deleted afterwards).

Usage:
    python3 salvage.py <src.db> <dest.db> [--report report.json]

Exit 0 only when the destination passes integrity_check and quick_check
and the write/read round-trip succeeds. The destination is written to
<dest>.tmp first and atomically renamed on success, so a failed run never
leaves a half-built file at the requested path.
"""
import argparse
import json
import os
import sqlite3
import sys
import tempfile
import urllib.parse

TABLES = [
    "settings", "conversations", "messages", "sessions", "personas",
    "templates", "artifacts", "passkeys", "schedules",
    "agent_resume_notes", "plan_steps", "workflows", "workflow_steps",
    "workflow_templates", "schedule_runs", "subagent_runs",
    "agent_notes", "agent_secrets",
]
# FTS5 shadow tables: created implicitly by the agent_notes_fts virtual
# table DDL, so their own sqlite_master rows must be skipped. The virtual
# table itself (agent_notes_fts) MUST be created, or inserts into
# agent_notes fire triggers referencing a missing FTS table.
FTS_SHADOWS = {"agent_notes_fts_config", "agent_notes_fts_data",
               "agent_notes_fts_docsize", "agent_notes_fts_idx"}


def _q(ident: str) -> str:
    """Double-quote a SQLite identifier safely."""
    return '"' + ident.replace('"', '""') + '"'


def _is_corrupt(exc: Exception) -> bool:
    return "malformed" in str(exc).lower() or "disk image" in str(exc).lower()


def _table_columns(src: sqlite3.Connection, table: str):
    """Column names via PRAGMA (does not scan the table body)."""
    try:
        rows = src.execute(f"PRAGMA table_info({_q(table)})").fetchall()
    except Exception:
        return None
    if not rows:
        return None
    return [r[1] for r in rows]


def _fetch_rows(src, table, cols, pk):
    """Return (rows, lost_count, method). Tries PK enumeration first
    (single-key lookups survive btree corruption that breaks full
    scans), then falls back to a full scan in batches."""
    q_table = _q(table)
    q_pk = _q(pk)
    # Method 1: enumerate PKs, fetch one row at a time.
    try:
        ids = [r[0] for r in src.execute(f"SELECT {q_pk} FROM {q_table}")]
    except Exception:
        ids = None
    if ids is not None:
        rows, lost = [], 0
        for i in ids:
            try:
                row = src.execute(
                    f"SELECT * FROM {q_table} WHERE {q_pk} = ?", (i,)
                ).fetchone()
                if row is not None:
                    rows.append(row)
            except Exception:
                lost += 1
        return rows, lost, "pk-lookup"
    # Method 2: full scan (may raise mid-scan on corrupt pages).
    try:
        rows = src.execute(f"SELECT * FROM {q_table}").fetchall()
        return rows, 0, "full-scan"
    except Exception as exc:
        if _is_corrupt(exc):
            # Last resort: fetch with LIMIT/OFFSET windows so good pages
            # before/after the corrupt region are still recovered.
            window_size = 50
            max_consecutive_failures = 20
            max_rowid = None
            try:
                res = src.execute(f"SELECT MAX(rowid) FROM {q_table}").fetchone()
                if res and isinstance(res[0], int) and res[0] >= 0:
                    max_rowid = res[0]
            except Exception:
                max_rowid = None
            rows, lost = [], 0
            offset = 0
            consecutive_failures = 0
            while True:
                if max_rowid is not None and offset > max_rowid:
                    break
                try:
                    batch = src.execute(
                        f"SELECT * FROM {q_table} LIMIT ? OFFSET ?",
                        (window_size, offset),
                    ).fetchall()
                except Exception:
                    lost += window_size
                    offset += window_size
                    consecutive_failures += 1
                    if consecutive_failures >= max_consecutive_failures:
                        break
                    continue
                consecutive_failures = 0
                if not batch:
                    break
                rows.extend(batch)
                offset += len(batch)
            return rows, lost, "windowed-scan"
        raise


def salvage(src_path: str, dest_path: str, report_path: str | None = None) -> dict:
    src_uri = f"file:{urllib.parse.quote(os.path.abspath(src_path), safe='/:')}?mode=ro&immutable=1"
    src = sqlite3.connect(src_uri, uri=True)
    tmp_path = None
    dst = None
    renamed = False
    report = {"source": src_path, "dest": dest_path, "tables": {}}
    failed_tables = []
    try:
        dest_dir = os.path.dirname(os.path.abspath(dest_path)) or "."
        fd, tmp_path = tempfile.mkstemp(prefix=".salvage-", suffix=".tmp", dir=dest_dir)
        os.close(fd)
        os.chmod(tmp_path, 0o600)
        dst = sqlite3.connect(tmp_path)
        dst.execute("PRAGMA journal_mode=DELETE")
        dst.execute("PRAGMA synchronous=FULL")
        objects = src.execute(
            "SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL "
            "ORDER BY CASE type WHEN 'table' THEN 1 WHEN 'index' THEN 2 ELSE 3 END, name"
        ).fetchall()
        fts_exists = any(name == "agent_notes_fts" for _, name, _ in objects)
        # Tables first (skip FTS shadow tables; create the virtual table
        # itself so its shadow tables exist before FTS rebuild/triggers).
        for typ, name, sql in objects:
            if typ == "table" and name not in FTS_SHADOWS:
                try:
                    dst.execute(sql)
                except Exception as e:
                    print(f"  schema {name}: FAILED {e}")
        dst.commit()

        # Copy all table data before creating indexes and triggers.
        for t in TABLES:
            cols = _table_columns(src, t)
            if cols is None:
                print(f"{t}: no such table, skipped")
                report["tables"][t] = {"status": "missing"}
                continue
            pk = cols[0]
            try:
                rows, lost, method = _fetch_rows(src, t, cols, pk)
            except Exception as e:
                print(f"{t}: READ FAILED {e}")
                report["tables"][t] = {"status": "read-failed", "error": str(e)}
                failed_tables.append(t)
                continue
            ph = ",".join("?" * len(cols))
            col_list = ", ".join(_q(c) for c in cols)
            insert_sql = f"INSERT INTO {_q(t)} ({col_list}) VALUES ({ph})"
            inserted = 0
            insert_errors = []
            unexpected_insert_error = False
            if rows:
                try:
                    dst.executemany(insert_sql, rows)
                    inserted = len(rows)
                except Exception as e:
                    print(f"{t}: batch INSERT FAILED ({e}), falling back to row-by-row")
                    dst.rollback()
                    for row in rows:
                        try:
                            dst.execute(insert_sql, row)
                            inserted += 1
                        except sqlite3.IntegrityError as row_exc:
                            lost += 1
                            if len(insert_errors) < 20:
                                insert_errors.append(str(row_exc))
                        except Exception as row_exc:
                            lost += 1
                            unexpected_insert_error = True
                            if len(insert_errors) < 20:
                                insert_errors.append(str(row_exc))
            dst.commit()
            entry = {
                "method": method, "salvaged": inserted, "lost": lost,
                "total_seen": inserted + lost,
            }
            if insert_errors:
                entry["insert_errors"] = insert_errors
            if unexpected_insert_error:
                entry["unexpected_insert_error"] = True
            if (len(rows) > 0 and inserted == 0) or unexpected_insert_error:
                failed_tables.append(t)
            report["tables"][t] = entry
            print(f"  {t}: {inserted} salvaged, {lost} lost ({method})")

        # Create indexes and triggers AFTER copying all table data.
        for typ, name, sql in objects:
            if typ in ("index", "trigger"):
                try:
                    dst.execute(sql)
                except Exception as e:
                    print(f"  schema {name}: FAILED {e}")
        dst.commit()

        # Rebuild FTS5 from salvaged agent_notes. Fatal when the FTS
        # table exists in the source schema — a broken FTS index would
        # silently break mandatory-notes search.
        if fts_exists:
            try:
                dst.execute("INSERT INTO agent_notes_fts(agent_notes_fts) VALUES('rebuild')")
                dst.commit()
                print("  FTS rebuild: OK")
            except Exception as e:
                raise RuntimeError(f"FTS rebuild failed: {e}") from e

        # Compact and verify.
        dst.execute("VACUUM")
        dst.commit()
        integrity = dst.execute("PRAGMA integrity_check").fetchone()[0]
        quick = dst.execute("PRAGMA quick_check").fetchone()[0]
        report["integrity"] = integrity
        report["quick_check"] = quick
        if failed_tables:
            report["failed_tables"] = failed_tables
        print("integrity:", integrity)
        print("quick_check:", quick)

        # Write/read round-trip: proves the new file accepts writes
        # (the exact operation that failed on the corrupt DB).
        try:
            dst.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)",
                ("__salvage_probe__", json.dumps({"ok": True})),
            )
            dst.commit()
            got = dst.execute(
                "SELECT value FROM settings WHERE key = ?", ("__salvage_probe__",)
            ).fetchone()
            dst.execute("DELETE FROM settings WHERE key = ?", ("__salvage_probe__",))
            dst.commit()
            report["write_roundtrip"] = bool(got and json.loads(got[0]) == {"ok": True})
        except Exception as e:
            report["write_roundtrip"] = False
            report["write_roundtrip_error"] = str(e)

        ok = (
            integrity == "ok"
            and quick == "ok"
            and report.get("write_roundtrip") is True
            and not failed_tables
        )
        if not ok:
            dst.close()
            if os.path.exists(tmp_path):
                os.unlink(tmp_path)
            raise RuntimeError(f"salvage verification failed: {report}")
        dst.close()
        os.replace(tmp_path, dest_path)
        renamed = True
        report["status"] = "ok"
        return report
    finally:
        if dst is not None:
            try:
                dst.close()
            except Exception:
                pass
        if not renamed and tmp_path and os.path.exists(tmp_path):
            try:
                os.unlink(tmp_path)
            except OSError:
                pass
        src.close()


def main(argv=None) -> int:
    p = argparse.ArgumentParser(description="Salvage a corrupt SQLite DB into a clean file.")
    p.add_argument("src", help="Source .db (byte-copy taken with the app stopped)")
    p.add_argument("dest", help="Destination .db path (atomic rename on success)")
    p.add_argument("--report", default=None, help="Write JSON report to this path")
    args = p.parse_args(argv)
    try:
        result = salvage(args.src, args.dest, args.report)
    except Exception as e:
        print(f"SALVAGE FAILED: {e}", file=sys.stderr)
        return 1
    if args.report:
        with open(args.report, "w") as f:
            json.dump(result, f, indent=2, default=str)
    print(json.dumps(result, indent=2, default=str))
    return 0 if result.get("status") == "ok" else 1


if __name__ == "__main__":
    sys.exit(main())
