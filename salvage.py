#!/usr/bin/env python3
"""Salvage a corrupt WAL-mode SQLite DB into a fresh, clean file.

Strategy:
- Caller must stop the app first and make a byte-copy of the db+wal+shm
  (this script never touches a live DB; a copy taken while the app runs
  may miss WAL frames and read torn state).
- Read only via URI mode=ro with immutable=1 (no WAL replay, no writes).
- Recreate schema from sqlite_master DDL (tables, then indexes/triggers),
  skipping FTS5 shadow tables which are rebuilt from agent_notes.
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
import sqlite3
import sys
import os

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


def _is_corrupt(exc: Exception) -> bool:
    return "malformed" in str(exc).lower() or "disk image" in str(exc).lower()


def _table_columns(src: sqlite3.Connection, table: str):
    """Column names via PRAGMA (does not scan the table body)."""
    try:
        rows = src.execute(f"PRAGMA table_info({table})").fetchall()
    except Exception:
        return None
    if not rows:
        return None
    return [r[1] for r in rows]


def _fetch_rows(src, table, cols, pk):
    """Return (rows, lost_count, method). Tries PK enumeration first
    (single-key lookups survive btree corruption that breaks full
    scans), then falls back to a full scan in batches."""
    # Method 1: enumerate PKs, fetch one row at a time.
    try:
        ids = [r[0] for r in src.execute(f"SELECT {pk} FROM {table}")]
    except Exception:
        ids = None
    if ids is not None:
        rows, lost = [], 0
        for i in ids:
            try:
                row = src.execute(
                    f"SELECT * FROM {table} WHERE {pk} = ?", (i,)
                ).fetchone()
                if row is not None:
                    rows.append(row)
            except Exception:
                lost += 1
        return rows, lost, "pk-lookup"
    # Method 2: full scan (may raise mid-scan on corrupt pages).
    try:
        rows = src.execute(f"SELECT * FROM {table}").fetchall()
        return rows, 0, "full-scan"
    except Exception as exc:
        if _is_corrupt(exc):
            # Last resort: fetch with LIMIT/OFFSET windows so good pages
            # before the corrupt region are still recovered.
            rows, lost = [], 0
            offset = 0
            while True:
                try:
                    batch = src.execute(
                        f"SELECT * FROM {table} LIMIT 50 OFFSET ?", (offset,)
                    ).fetchall()
                except Exception:
                    lost += 1
                    offset += 50
                    if offset > 100000:
                        break
                    continue
                if not batch:
                    break
                rows.extend(batch)
                offset += len(batch)
            return rows, lost, "windowed-scan"
        raise


def salvage(src_path: str, dest_path: str, report_path: str | None = None) -> dict:
    src = sqlite3.connect(f"file:{src_path}?mode=ro&immutable=1", uri=True)
    tmp_path = dest_path + ".tmp"
    if os.path.exists(tmp_path):
        os.unlink(tmp_path)
    dst = sqlite3.connect(tmp_path)
    report = {"source": src_path, "dest": dest_path, "tables": {}}
    try:
        dst.execute("PRAGMA journal_mode=DELETE")
        dst.execute("PRAGMA synchronous=FULL")
        objects = src.execute(
            "SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL "
            "ORDER BY CASE type WHEN 'table' THEN 1 WHEN 'index' THEN 2 ELSE 3 END, name"
        ).fetchall()
        fts_exists = any(name == "agent_notes_fts" for _, name, _ in objects)
        # Tables first (skip FTS shadow tables; create the virtual table
        # itself so its shadow tables exist before triggers fire).
        for typ, name, sql in objects:
            if typ == "table" and name not in FTS_SHADOWS:
                try:
                    dst.execute(sql)
                except Exception as e:
                    print(f"  schema {name}: FAILED {e}")
        dst.commit()
        for typ, name, sql in objects:
            if typ in ("index", "trigger"):
                try:
                    dst.execute(sql)
                except Exception as e:
                    print(f"  schema {name}: FAILED {e}")
        dst.commit()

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
                continue
            ph = ",".join("?" * len(cols))
            inserted = 0
            try:
                dst.executemany(
                    f"INSERT INTO {t} ({', '.join(chr(34) + c + chr(34) for c in cols)}) VALUES ({ph})",
                    rows,
                )
                inserted = len(rows)
            except Exception as e:
                print(f"{t}: INSERT FAILED {e}")
            dst.commit()
            report["tables"][t] = {
                "method": method, "salvaged": inserted, "lost": lost,
                "total_seen": len(rows) + lost,
            }
            print(f"  {t}: {inserted} salvaged, {lost} lost ({method})")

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
        )
        if not ok:
            dst.close()
            if os.path.exists(tmp_path):
                os.unlink(tmp_path)
            raise RuntimeError(f"salvage verification failed: {report}")
        dst.close()
        os.replace(tmp_path, dest_path)
        report["status"] = "ok"
        return report
    finally:
        try:
            dst.close()
        except Exception:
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
