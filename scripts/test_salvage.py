#!/usr/bin/env python3
"""Test salvage.py against a synthetic corrupt DB built locally.

Builds a small DB with the same schema shape as agy_local.db, corrupts
a data page, then verifies salvage.py recovers the good rows into a
clean destination that passes integrity_check. No live data touched.
"""
import json
import os
import sqlite3
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
SALVAGE = os.path.join(HERE, "..", "salvage.py")


def build_source(path):
    con = sqlite3.connect(path)
    con.executescript("""
        CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE conversations (id TEXT PRIMARY KEY, title TEXT NOT NULL,
            workspace TEXT NOT NULL, created_at REAL NOT NULL);
        CREATE TABLE messages (id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL,
            role TEXT NOT NULL, content TEXT NOT NULL DEFAULT '', created_at REAL NOT NULL);
        CREATE TABLE agent_notes (id TEXT PRIMARY KEY, title TEXT NOT NULL,
            content TEXT NOT NULL DEFAULT '', topic TEXT NOT NULL DEFAULT 'general',
            tags_json TEXT NOT NULL DEFAULT '[]', created_at REAL NOT NULL, updated_at REAL NOT NULL);
        CREATE VIRTUAL TABLE agent_notes_fts USING fts5(
            title, content, topic, tags_json,
            content='agent_notes', content_rowid='rowid',
            tokenize='porter unicode61');
        CREATE TRIGGER agent_notes_ai AFTER INSERT ON agent_notes BEGIN
            INSERT INTO agent_notes_fts(rowid, title, content, topic, tags_json)
            VALUES (new.rowid, new.title, new.content, new.topic, new.tags_json);
        END;
        CREATE TRIGGER agent_notes_au AFTER UPDATE ON agent_notes BEGIN
            INSERT INTO agent_notes_fts(agent_notes_fts, rowid, title, content, topic, tags_json)
            VALUES ('delete', old.rowid, old.title, old.content, old.topic, old.tags_json);
            INSERT INTO agent_notes_fts(rowid, title, content, topic, tags_json)
            VALUES (new.rowid, new.title, new.content, new.topic, new.tags_json);
        END;
        CREATE TRIGGER agent_notes_ad AFTER DELETE ON agent_notes BEGIN
            INSERT INTO agent_notes_fts(agent_notes_fts, rowid, title, content, topic, tags_json)
            VALUES ('delete', old.rowid, old.title, old.content, old.topic, old.tags_json);
        END;
    """)
    con.execute("INSERT INTO settings VALUES ('llm_connection', ?)", (json.dumps({"type": "llama_cpp", "base_url": "http://127.0.0.1:8080/v1"}),))
    con.execute("INSERT INTO settings VALUES ('password_hash', 'pbkdf2_sha256:test')")
    con.execute("INSERT INTO conversations VALUES ('c1', 'Test Chat', '/home/matt', 1.0)")
    for i in range(20):
        con.execute(
            "INSERT INTO messages VALUES (?, 'c1', 'user', ?, 1.0)",
            (f"m{i}", f"message {i} " + "x" * 200),
        )
    for i in range(5):
        con.execute(
            "INSERT INTO agent_notes VALUES (?, ?, ?, 'general', '[]', 1.0, 1.0)",
            (f"n{i}", f"Note {i}", f"content {i}"),
        )
    con.commit()
    con.close()


def corrupt(path):
    with open(path, "r+b") as f:
        data = bytearray(f.read())
        # Flip a byte in a data page past the 100-byte header.
        off = min(8192, len(data) - 1)
        data[off] ^= 0xFF
        f.seek(0)
        f.write(data)


def main():
    with tempfile.TemporaryDirectory() as td:
        src = os.path.join(td, "source.db")
        dest = os.path.join(td, "dest.db")
        report = os.path.join(td, "report.json")
        build_source(src)
        corrupt(src)
        # Sanity: the corrupt source must fail integrity_check.
        con = sqlite3.connect(f"file:{src}?mode=ro&immutable=1", uri=True)
        qc = con.execute("PRAGMA quick_check").fetchone()[0]
        con.close()
        print(f"source quick_check after corruption: {qc[:120]!r}")
        assert qc != "ok", "corruption did not break quick_check"
        r = subprocess.run(
            [sys.executable, SALVAGE, src, dest, "--report", report],
            capture_output=True, text=True,
        )
        print(r.stdout)
        print(r.stderr, file=sys.stderr)
        assert r.returncode == 0, f"salvage.py failed with exit {r.returncode}"
        assert os.path.exists(dest), "destination not created"
        con = sqlite3.connect(dest)
        assert con.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
        assert con.execute("PRAGMA quick_check").fetchone()[0] == "ok"
        n_settings = con.execute("SELECT COUNT(*) FROM settings").fetchone()[0]
        n_msgs = con.execute("SELECT COUNT(*) FROM messages").fetchone()[0]
        n_notes = con.execute("SELECT COUNT(*) FROM agent_notes").fetchone()[0]
        assert n_settings >= 1, f"expected settings, got {n_settings}"
        assert n_msgs >= 1, f"expected messages, got {n_msgs}"
        assert n_notes >= 1, f"expected notes, got {n_notes}"
        # Write round-trip on the salvaged file (the failing operation).
        con.execute("INSERT INTO settings VALUES ('probe', '1')")
        con.commit()
        assert con.execute("SELECT value FROM settings WHERE key='probe'").fetchone()[0] == "1"
        print(f"PASS: settings={n_settings} messages={n_msgs} notes={n_notes}")
        return 0


if __name__ == "__main__":
    sys.exit(main())
