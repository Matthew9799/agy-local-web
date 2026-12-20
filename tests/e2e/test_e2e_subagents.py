"""E2E UX tests for Autonomous Subagents Settings & Live Agent Inspector Drawer."""

from __future__ import annotations


def test_autonomous_subagent_settings_and_inspector_ux(page, client):
    """Enable autonomous subagents in Settings and verify live agent chip + Inspector Drawer."""
    orig = client.get("/api/subagents/settings").json()
    try:
        # 1. Open Settings -> Subagents tab and enable automatic model-spawned subagents
        page.click("#btn-security")
        page.wait_for_selector("#security-modal:not(.hidden)", timeout=5000)
        page.click('.settings-tab[data-stab="subagents"]')
        page.wait_for_selector("#stab-subagents:not(.hidden)", timeout=5000)

        page.check("#subagents-native")
        page.check("#subagents-orchestrator-only")
        page.check("#subagents-enabled")
        page.fill("#subagents-max-parallel", "4")
        page.click("#btn-subagents-save")
        page.wait_for_timeout(175)
        page.click("#btn-subagents-refresh")
        page.wait_for_timeout(100)
        page.click("#btn-close-security")

        # 2. Verify no persistent board above composer; open Agents tab in Tools Drawer
        assert page.query_selector("#orch-board") is None
        assert page.query_selector("#btn-live-agents") is not None

        page.click("#btn-terminal")
        page.wait_for_selector("#tools-drawer:not(.hidden)", timeout=5000)
        page.click('.tab-btn[data-tab="subagents"]')
        page.wait_for_selector("#tab-subagents:not(.hidden)", timeout=5000)

        for sel in (
            "#sub-insp-steer-form",
            "#sub-insp-steer-input",
            "#btn-sub-insp-open",
            "#btn-sub-insp-synth",
            "#btn-sub-insp-retry",
            "#btn-sub-insp-cancel",
            "#btn-back-to-parent",
        ):
            assert page.query_selector(sel) is not None, f"Missing expected agent inspector control: {sel}"
    finally:
        client.put("/api/subagents/settings", json=orig)
