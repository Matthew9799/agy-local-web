"""Regression tests for compaction context drop, cold /compact digest, and ETA accuracy."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from app import agent_manager, db


def test_regression_compaction_anchor_drops_prior_history():
    """Continuing after compaction must resume from compaction_anchor, dropping pre-anchor bloat."""
    c = db.create_conversation(title="Long Conv")
    cid = c["id"]

    # Add 4 pairs of large messages prior to compaction
    for i in range(4):
        db.add_message(cid, role="user", content=f"Old question {i} " + ("X" * 500))
        db.add_message(cid, role="assistant", content=f"Old answer {i} " + ("Y" * 500))

    anchor_msg = db.add_message(cid, role="assistant", content="Pre-compaction message")
    db.add_message(cid, role="user", content="Post-compaction question")

    db.set_setting(
        f"compaction_anchor:{cid}",
        {"after_msg_id": anchor_msg["id"], "summary": "Key facts preserved."},
    )

    block, count, _ = agent_manager._build_resume_history(cid, token_budget=80000)
    assert "[COMPACTED STATE SNAPSHOT]" in block
    assert "Key facts preserved." in block
    assert "Post-compaction question" in block
    assert "Old question 0" not in block
    assert count == 2


def test_regression_cold_compact_digest_caps_tool_output():
    """Cold /compact uses compact_digest=True so giant tool outputs are summarized to 1-line records."""
    c = db.create_conversation(title="Tool Heavy")
    cid = c["id"]
    giant_output = "Z" * 10000
    db.add_message(
        cid,
        role="assistant",
        content="Ran command",
        tools=[{"id": "t1", "name": "run_command", "args": {"cmd": "ls"}, "result": giant_output}],
    )

    block, _, _ = agent_manager._build_resume_history(cid, token_budget=12000, compact_digest=True)
    assert "[Tool `run_command`" in block
    assert "-> ok]" in block
    assert "Z" * 500 not in block


def test_regression_prefill_eta_scales_with_tokens(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    usage = tmp_path / "usage.jsonl"
    usage.write_text(json.dumps({"prompt_n": 5000, "prompt_ms": 5000.0}) + "\n")
    monkeypatch.setattr(agent_manager, "USAGE_LOG_PATH", usage)

    small_eta, _ = agent_manager._estimate_prefill_eta(1000, is_cold_resume=True)
    large_eta, _ = agent_manager._estimate_prefill_eta(60000, is_cold_resume=True)
    assert large_eta > small_eta
