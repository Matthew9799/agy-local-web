"""E2E UX tests for Parallel Subagents & Orchestrator UI (Settings, Spawn Modal, Batch, Inspector)."""

from __future__ import annotations

import pytest


def test_subagent_settings_spawn_batch_and_inspector_ux(authed_page):
    """Enable subagents in Settings, open Spawn Modal & Batch composer, inspect & navigate."""
    page = authed_page

    # 1. Open Settings -> Subagents tab and enable parallel + native subagents
    page.click("#btn-security")
    page.wait_for_selector("#security-modal:not(.hidden)", timeout=5000)
    page.click('.settings-tab[data-stab="subagents"]')
    page.wait_for_selector("#stab-subagents:not(.hidden)", timeout=5000)

    page.check("#subagents-enabled")
    page.fill("#subagents-max-parallel", "4")
    page.check("#subagents-native")
    page.click("#btn-subagents-save")
    page.wait_for_timeout(400)
    page.click("#btn-subagents-refresh")
    page.wait_for_timeout(200)
    page.click("#btn-close-security")

    # 2. Topbar launch button opens the structured Subagent Spawn Modal
    page.wait_for_selector("#btn-subagents-launch:not(.hidden)", timeout=5000)
    page.click("#btn-subagents-launch")
    page.wait_for_selector("#subagent-spawn-modal:not(.hidden)", timeout=5000)

    page.fill("#sub-spawn-title", "E2E Research Worker")
    page.select_option("#sub-spawn-role", "researcher")
    assert page.is_checked("#sub-spawn-readonly")
    page.fill("#sub-spawn-model", "")
    page.fill("#sub-spawn-workspace", "")
    page.uncheck("#sub-spawn-notify")
    page.fill("#sub-spawn-prompt", "Summarize the workspace layout.")

    # Cancel/close buttons exist and work cleanly; re-open and submit
    page.click("#btn-sub-spawn-cancel")
    page.wait_for_selector("#subagent-spawn-modal.hidden", timeout=5000)

    page.click("#btn-subagents-launch")
    page.wait_for_selector("#subagent-spawn-modal:not(.hidden)", timeout=5000)
    page.click("#btn-sub-spawn-close")
    page.wait_for_selector("#subagent-spawn-modal.hidden", timeout=5000)

    page.click("#btn-subagents-launch")
    page.wait_for_selector("#subagent-spawn-form", timeout=5000)
    page.click("#btn-sub-spawn-submit")
    page.wait_for_selector("#subagent-spawn-modal.hidden", timeout=8000)

    # 3. Orchestrator board appears with controls (toggle, spawn, batch)
    page.wait_for_selector("#orch-board:not(.hidden)", timeout=8000)
    page.click("#btn-orch-toggle")
    page.click("#btn-orch-toggle")
    assert page.query_selector("#btn-orch-spawn") is not None

    # 4. Fan-out batch popover: add row, close, re-open
    page.click("#btn-orch-new")
    page.wait_for_selector("#orch-batch-pop:not(.hidden)", timeout=5000)
    page.click("#btn-orch-batch-add")
    assert page.query_selector("#btn-orch-batch-launch") is not None
    page.click("#btn-orch-batch-close")
    page.wait_for_selector("#orch-batch-pop.hidden", timeout=5000)

    # 5. Subagent Inspector drawer tab & steering / action controls present
    page.wait_for_selector("#tab-subagents:not(.hidden)", timeout=8000)
    for sel in (
        "#sub-insp-steer-form",
        "#sub-insp-steer-input",
        "#btn-sub-insp-open",
        "#btn-sub-insp-synth",
        "#btn-sub-insp-retry",
        "#btn-sub-insp-cancel",
        "#btn-back-to-parent",
    ):
        assert page.query_selector(sel) is not None, f"Missing expected subagent control: {sel}"
