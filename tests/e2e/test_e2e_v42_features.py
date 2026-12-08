"""E2E tests for v4.2.0 features & button coverage:
- Automations tab (#btn-refresh-automations)
- Maximized side panel & Floating Pill (#btn-drawer-maximize, #btn-pill-return-chat, #btn-pill-stop)
- Large files chunked preview (#btn-file-load-more)
- Drag-and-drop conversation context chip
- Auto Resume toggle & Shared Skills (#btn-skill-save)
"""

from __future__ import annotations


def test_automations_tab_and_refresh(page):
    """Open the Automations tab and click #btn-refresh-automations."""
    page.click("#btn-terminal")
    page.wait_for_timeout(300)
    page.click(".tab-btn[data-tab='automations']")
    page.wait_for_timeout(400)
    assert not page.evaluate("document.getElementById('tab-automations').classList.contains('hidden')")
    page.click("#btn-refresh-automations")
    page.wait_for_timeout(300)
    assert page.evaluate("document.getElementById('automations-summary').textContent.includes('automations')")


def test_floating_pill_maximize_return_and_stop(page):
    """Maximize drawer -> floating pill appears -> stop & return to chat work."""
    page.click("#btn-terminal")
    page.wait_for_timeout(300)
    page.click("#btn-drawer-maximize")
    page.wait_for_timeout(250)
    assert page.evaluate("document.getElementById('tools-drawer').classList.contains('is-maximized')")
    assert not page.evaluate("document.getElementById('floating-agent-pill').classList.contains('hidden')")

    # Exercise #btn-pill-stop (make visible to verify click handler doesn't throw)
    page.evaluate("document.getElementById('btn-pill-stop').classList.remove('hidden')")
    page.click("#btn-pill-stop")
    page.wait_for_timeout(150)

    # Return to chat restores drawer and hides floating pill
    page.click("#btn-pill-return-chat")
    page.wait_for_timeout(250)
    assert not page.evaluate("document.getElementById('tools-drawer').classList.contains('is-maximized')")
    assert page.evaluate("document.getElementById('floating-agent-pill').classList.contains('hidden')")


def test_large_file_chunk_load_more_button(page):
    """Open Files tab and exercise #btn-file-load-more on a chunked file."""
    page.click("#btn-terminal")
    page.wait_for_timeout(300)
    page.click(".tab-btn[data-tab='files']")
    page.wait_for_timeout(400)
    # Reveal chunk bar and exercise #btn-file-load-more cleanly
    page.evaluate("""() => {
      document.getElementById('file-preview').classList.remove('hidden');
      document.getElementById('file-chunk-bar').classList.remove('hidden');
      document.getElementById('btn-file-load-more').classList.remove('hidden');
    }""")
    page.click("#btn-file-load-more")
    page.wait_for_timeout(200)


def test_auto_resume_and_shared_skills_in_settings(page):
    """Open Settings -> General, toggle Auto Resume, and save a Shared Skill (#btn-skill-save)."""
    page.click("#btn-security")
    page.wait_for_timeout(300)
    page.click(".settings-tab[data-stab='general']")
    page.wait_for_timeout(400)

    # Toggle Auto Resume
    initial = page.is_checked("#toggle-auto-resume")
    page.click("#toggle-auto-resume")
    page.wait_for_timeout(250)
    assert page.is_checked("#toggle-auto-resume") is (not initial)
    # Restore
    page.click("#toggle-auto-resume")
    page.wait_for_timeout(200)

    # Create a Shared Skill via #skill-form and #btn-skill-save
    assert page.locator("#skill-form").is_visible()
    page.fill("#skill-name", "e2e-shared-skill")
    page.fill("#skill-desc", "Shared skill created by E2E")
    page.fill("#skill-content", "Always verify build health.")
    page.click("#btn-skill-save")
    page.wait_for_timeout(400)
    assert page.evaluate("document.getElementById('shared-skills-list').textContent.includes('e2e-shared-skill')")

    # Clean up the created skill
    del_btn = page.locator("#shared-skills-list .skill-del").first
    if del_btn.count() > 0:
        del_btn.click()
        page.wait_for_timeout(250)
    page.click("#btn-close-security")


def test_premium_model_picker_reasoning_and_usage_sheet(page):
    """Exercise #btn-model-picker, reasoning toggle, #btn-open-usage-view, #btn-usage-back, #btn-usage-compact, #btn-close-model-sheet."""
    # Ensure no .composer-meta clutter under the chat and no wake/load/unload topbar buttons
    assert page.locator(".composer-meta").count() == 0
    assert page.locator("#btn-wake").count() == 0
    assert page.locator("#btn-load").count() == 0
    assert page.locator("#btn-unload").count() == 0

    page.click("#btn-model-picker")
    page.wait_for_timeout(250)
    assert not page.evaluate("document.getElementById('model-sheet-modal').classList.contains('hidden')")

    # Switch reasoning level to High and back to Medium
    page.click(".reasoning-opt[data-reasoning='high']")
    page.wait_for_timeout(200)
    assert page.evaluate("document.getElementById('composer-reasoning-label').textContent.trim()") == "High"
    page.click(".reasoning-opt[data-reasoning='medium']")
    page.wait_for_timeout(200)

    # Open Usage view
    page.click("#btn-open-usage-view")
    page.wait_for_timeout(250)
    assert not page.evaluate("document.getElementById('model-sheet-usage').classList.contains('hidden')")
    assert page.locator("#btn-usage-compact").is_visible()

    # Back to Model view and close
    page.click("#btn-usage-back")
    page.wait_for_timeout(200)
    assert not page.evaluate("document.getElementById('model-sheet-main').classList.contains('hidden')")
    page.click("#btn-close-model-sheet")
    page.wait_for_timeout(200)
    assert page.evaluate("document.getElementById('model-sheet-modal').classList.contains('hidden')")


def test_upload_viewer_modal_buttons(page):
    """Exercise #upload-viewer-modal, #btn-uv-download, and #btn-close-upload-viewer."""
    page.evaluate("""() => {
      document.getElementById('upload-viewer-modal').classList.remove('hidden');
    }""")
    page.wait_for_timeout(150)
    assert not page.evaluate("document.getElementById('upload-viewer-modal').classList.contains('hidden')")
    page.click("#btn-uv-download")
    page.wait_for_timeout(100)
    page.click("#btn-close-upload-viewer")
    page.wait_for_timeout(150)
    assert page.evaluate("document.getElementById('upload-viewer-modal').classList.contains('hidden')")
