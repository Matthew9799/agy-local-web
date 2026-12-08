"""Backend tests for v4.2.0 features:
1. Automations hub (schedule_runs + /api/automations)
2. Auto Resume (recover_orphaned_state + /api/settings/auto-resume + auto_resume_interrupted)
3. Large Files (windowed /api/files/read + streaming /api/uploads + read_file streaming)
4. Drag-and-Drop Conversations (/api/conversations/{cid}/context-snippet + context_conversation_ids)
5. Shared Skills (CRUD /api/skills + prompt injection + workspace-independent read access)
"""

from __future__ import annotations

import asyncio
from pathlib import Path
from types import SimpleNamespace

from fastapi.testclient import TestClient

from app import agent_manager, db, main, skills


def _authed_client() -> TestClient:
    client = TestClient(main.app)
    r = client.post("/api/auth/login", json={"username": "testadmin", "password": "TestPassword123!"})
    assert r.status_code == 200
    return client


def test_automations_hub_and_run_history():
    client = _authed_client()
    r = client.post(
        "/api/schedules",
        json={"name": "Nightly Audit", "cron_expr": "0 3 * * *", "prompt": "Audit logs"},
    )
    assert r.status_code == 200
    sched = r.json()["schedule"]
    sid = sched["id"]

    conv = db.create_conversation(title="[Scheduled] Nightly Audit", workspace="/tmp")
    run1 = db.create_schedule_run(
        schedule_id=sid,
        schedule_name="Nightly Audit",
        conversation_id=conv["id"],
        status="running",
    )
    db.update_schedule_run(run1["id"], status="done", finished_at=run1["started_at"] + 12.5, summary="All green", output="Checked 5 services")

    res = client.get("/api/automations")
    assert res.status_code == 200
    data = res.json()
    assert data["summary"]["total_schedules"] >= 1
    assert data["summary"]["total_runs"] >= 1
    found = next((s for s in data["schedules"] if s["id"] == sid), None)
    assert found is not None
    assert found["run_count"] == 1
    assert found["runs"][0]["status"] == "done"
    assert found["runs"][0]["summary"] == "All green"
    assert found["runs"][0]["conversation_id"] == conv["id"]

    runs_only = client.get(f"/api/automations/runs?schedule_id={sid}")
    assert runs_only.status_code == 200
    assert len(runs_only.json()["runs"]) == 1

    # Deleting schedule cascades to schedule_runs
    assert client.delete(f"/api/schedules/{sid}").status_code == 200
    assert client.get(f"/api/automations/runs?schedule_id={sid}").json()["runs"] == []


def test_auto_resume_recovery_and_settings(monkeypatch):
    client = _authed_client()
    # Settings toggle
    r_get = client.get("/api/settings/auto-resume")
    assert r_get.status_code == 200
    assert r_get.json()["enabled"] is True

    r_off = client.patch("/api/settings/auto-resume", json={"enabled": False})
    assert r_off.status_code == 200
    assert r_off.json()["enabled"] is False
    assert client.get("/api/settings/auto-resume").json()["enabled"] is False

    r_on = client.patch("/api/settings/auto-resume", json={"enabled": True})
    assert r_on.status_code == 200
    assert r_on.json()["enabled"] is True

    # Simulate an unclean crash mid-turn
    conv = db.create_conversation(title="Interrupted Task", workspace="/tmp")
    db.add_message(conv["id"], role="user", content="Refactor the billing service")
    db.add_message(conv["id"], role="assistant", content="Step 1 complete, starting step 2...", status="streaming")

    rec = db.recover_orphaned_state()
    assert rec["messages"] >= 1
    interrupted = rec["interrupted_conversations"]
    assert any(x["conversation_id"] == conv["id"] for x in interrupted)
    item = next(x for x in interrupted if x["conversation_id"] == conv["id"])
    assert "Refactor the billing service" in item["user_prompt"]
    assert "Step 1 complete" in item["partial_content"]
    note = db.agent_note_get(conv["id"])
    assert "[Auto-Resume Checkpoint]" in (note.get("note") if isinstance(note, dict) else str(note))

    # Verify manager.auto_resume_interrupted queues continuation prompt
    started: list[tuple[str, str]] = []
    monkeypatch.setattr(
        main.manager,
        "start_or_queue",
        lambda cid, prompt, **kw: (started.append((cid, prompt)) or SimpleNamespace(task=None), False),
    )
    count = asyncio.run(main.manager.auto_resume_interrupted(interrupted))
    assert count >= 1
    assert any(cid == conv["id"] and "[Auto-Resume]" in p for cid, p in started)


def test_large_files_windowed_read_and_streaming_read_file(tmp_path: Path):
    client = _authed_client()
    big_file = tmp_path / "large_log.txt"
    big_file.write_text("\n".join(f"line-{i}: payload data" for i in range(1, 1001)) + "\n", encoding="utf-8")

    # First window (1..200)
    r1 = client.get(f"/api/files/read?path={big_file}&offset_line=1&limit_lines=200")
    assert r1.status_code == 200
    d1 = r1.json()
    assert d1["offset_line"] == 1
    assert d1["end_line"] == 200
    assert d1["total_lines"] == 1000
    assert d1["has_more"] is True
    assert d1["is_chunked"] is True
    assert "line-1: payload data" in d1["content"]
    assert "line-200: payload data" in d1["content"]
    assert "line-201: payload data" not in d1["content"]

    # Last window (801..1000)
    r2 = client.get(f"/api/files/read?path={big_file}&offset_line=801&limit_lines=400")
    assert r2.status_code == 200
    d2 = r2.json()
    assert d2["offset_line"] == 801
    assert d2["end_line"] == 1000
    assert d2["has_more"] is False
    assert "line-1000: payload data" in d2["content"]

    # Streaming read_file tool alias
    rf = agent_manager._make_read_file_tool(str(tmp_path), allow_outside_reads=False)
    out = rf(path="large_log.txt", start_line=500, end_line=505)
    assert "Showing lines 500-505 of 1000" in out
    assert "500: line-500: payload data" in out
    assert "505: line-505: payload data" in out


def test_drag_and_drop_conversation_context(monkeypatch):
    client = _authed_client()
    old_conv = db.create_conversation(title="Auth Migration Plan", workspace="/tmp")
    db.add_message(old_conv["id"], role="user", content="How should we migrate sessions?")
    db.add_message(old_conv["id"], role="assistant", content="Use rotating refresh tokens in SQLite.")

    new_conv = db.create_conversation(title="Implement Auth", workspace="/tmp")

    # Snippet endpoint
    snip_res = client.get(f"/api/conversations/{old_conv['id']}/context-snippet")
    assert snip_res.status_code == 200
    snip = snip_res.json()
    assert snip["title"] == "Auth Migration Plan"
    assert "rotating refresh tokens" in snip["snippet"]

    # Chat endpoint injects referenced conversation context
    seen_prompts: list[str] = []

    def fake_start_or_queue(cid: str, prompt: str, **kw):
        seen_prompts.append(prompt)
        return SimpleNamespace(task=None), True

    monkeypatch.setattr(main.manager, "start_or_queue", fake_start_or_queue)
    monkeypatch.setattr(main.manager, "get_queue", lambda cid: [])
    monkeypatch.setattr(main.manager, "get_turn_gen", lambda cid: 1)

    chat_res = client.post(
        f"/api/conversations/{new_conv['id']}/chat",
        json={"prompt": "Start implementing phase 1", "context_conversation_ids": [old_conv["id"]]},
    )
    assert chat_res.status_code == 200
    assert len(seen_prompts) == 1
    assert "[REFERENCED CONVERSATION: Auth Migration Plan]" in seen_prompts[0]
    assert "rotating refresh tokens" in seen_prompts[0]
    assert "Start implementing phase 1" in seen_prompts[0]


def test_shared_skills_crud_prompt_and_read_access(tmp_path: Path):
    client = _authed_client()
    # Create a shared skill
    r_create = client.post(
        "/api/skills",
        json={
            "name": "python-testing",
            "description": "Always run pytest with -q",
            "content": "Run `.venv/bin/pytest -q` after every Python edit.",
            "enabled": True,
        },
    )
    assert r_create.status_code == 200
    sk = r_create.json()["skill"]
    assert sk["name"] == "python-testing"
    assert sk["enabled"] is True

    # List skills
    r_list = client.get("/api/skills")
    assert r_list.status_code == 200
    assert any(s["name"] == "python-testing" for s in r_list.json()["skills"])

    # Prompt block includes enabled skill
    block = skills.build_skills_prompt_block()
    assert "<shared_skills>" in block
    assert "python-testing" in block
    assert "Run `.venv/bin/pytest -q`" in block

    # read_file allows reading shared skill even when allow_outside_reads=False
    other_ws = tmp_path / "other_project"
    other_ws.mkdir()
    rf = agent_manager._make_read_file_tool(str(other_ws), allow_outside_reads=False)
    read_out = rf(path=sk["path"])
    assert "Run `.venv/bin/pytest -q`" in read_out

    # Disable skill removes it from prompt block
    r_off = client.patch("/api/skills/python-testing", json={"enabled": False})
    assert r_off.status_code == 200
    assert r_off.json()["skill"]["enabled"] is False
    assert "python-testing" not in skills.build_skills_prompt_block()

    # Delete skill
    r_del = client.delete("/api/skills/python-testing")
    assert r_del.status_code == 200
    assert client.delete("/api/skills/python-testing").status_code == 404


def test_reasoning_level_persistence_and_model_brand_assets():
    from app import strata

    # Dynamic probing of Qwen4 chat_template
    qwen4_tmpl = (
        "{%- if reasoning_effort is not none and reasoning_effort not in ('xhigh', 'high', 'low', 'off') -%}"
        "{%- set effort = reasoning_effort if reasoning_effort is not none else 'high' -%}"
    )
    levels, default_lvl = strata.parse_reasoning_levels_from_template(qwen4_tmpl)
    assert levels == ["off", "low", "high", "xhigh"]
    assert default_lvl == "high"

    client = _authed_client()
    r = client.post("/api/conversations", json={"title": "Reasoning Test", "workspace": "/tmp", "reasoning_level": "xhigh"})
    assert r.status_code == 200
    conv = r.json()["conversation"]
    assert conv["reasoning_level"] == "xhigh"

    r_patch = client.patch(f"/api/conversations/{conv['id']}", json={"reasoning_level": "off"})
    assert r_patch.status_code == 200
    assert r_patch.json()["conversation"]["reasoning_level"] == "off"

    # Malformed value falls back safely to medium
    r_bad = client.patch(f"/api/conversations/{conv['id']}", json={"reasoning_level": "bad value!@#"})
    assert r_bad.status_code == 200
    assert r_bad.json()["conversation"]["reasoning_level"] == "medium"

    # Brand SVG icons are stored and served
    for brand in ("gemini", "claude", "openai", "qwen", "llama", "deepseek", "mistral", "gemma", "glm", "kimi", "grok", "default"):
        res = client.get(f"/static/models/{brand}.svg")
        assert res.status_code == 200, f"missing brand svg: {brand}"
        assert "<svg" in res.text


def test_spurious_sdk_context_canceled_chunk_is_filtered():
    assert agent_manager._is_spurious_sdk_cancel_chunk("context canceled") is True
    assert agent_manager._is_spurious_sdk_cancel_chunk("  Context Cancelled. \n") is True
    assert agent_manager._is_spurious_sdk_cancel_chunk("The user asked about context canceled errors.") is False
    assert agent_manager._is_spurious_sdk_cancel_chunk("") is False


def test_upload_office_and_pdf_extraction_and_preview():
    import io
    import zipfile

    client = _authed_client()

    # 1. Minimal DOCX upload + text extraction + preview endpoint
    docx_buf = io.BytesIO()
    with zipfile.ZipFile(docx_buf, "w") as zf:
        zf.writestr(
            "word/document.xml",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
            '<w:body><w:p><w:r><w:t>Hello from Word document</w:t></w:r></w:p></w:body></w:document>',
        )
    r_doc = client.post(
        "/api/uploads",
        files={"file": ("Spec.docx", docx_buf.getvalue(), "application/vnd.openxmlformats-officedocument.wordprocessingml.document")},
    )
    assert r_doc.status_code == 200
    d_doc = r_doc.json()
    assert d_doc["is_office"] is True
    assert d_doc["ext"] == "docx"
    assert "Hello from Word document" in d_doc["text"]
    r_prev = client.get(f"/api/uploads/{d_doc['stored_name']}/preview")
    assert r_prev.status_code == 200
    assert "Hello from Word document" in r_prev.json()["content"]

    # 2. Minimal XLSX upload + text extraction
    xlsx_buf = io.BytesIO()
    with zipfile.ZipFile(xlsx_buf, "w") as zf:
        zf.writestr(
            "xl/sharedStrings.xml",
            '<?xml version="1.0"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
            '<si><t>Budget</t></si></sst>',
        )
        zf.writestr(
            "xl/worksheets/sheet1.xml",
            '<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
            '<sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><v>8699.25</v></c></row></sheetData></worksheet>',
        )
    r_xls = client.post(
        "/api/uploads",
        files={"file": ("Estimate.xlsx", xlsx_buf.getvalue(), "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")},
    )
    assert r_xls.status_code == 200
    assert "Budget" in r_xls.json()["text"]
    assert "8699.25" in r_xls.json()["text"]

    # 3. PDF upload serves inline with SAMEORIGIN framing header
    pdf_bytes = b"%PDF-1.4\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n"
    r_pdf = client.post("/api/uploads", files={"file": ("Estimate_1284.pdf", pdf_bytes, "application/pdf")})
    assert r_pdf.status_code == 200
    d_pdf = r_pdf.json()
    assert d_pdf["is_pdf"] is True
    assert d_pdf["url"].startswith("/api/uploads/")
    r_serve = client.get(d_pdf["url"])
    assert r_serve.status_code == 200
    assert r_serve.headers.get("x-frame-options") == "SAMEORIGIN"
    assert "inline" in (r_serve.headers.get("content-disposition") or "")
