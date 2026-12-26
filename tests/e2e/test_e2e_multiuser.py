"""E2E tests for multi-user login registration and root Users settings tab."""

from __future__ import annotations


def test_root_users_tab_and_registration_flow(page, e2e_env):
    """Root enables registration, creates a user from Settings -> Users,
    and a second browser context registers via the login screen."""
    # Open Settings -> Users tab (visible for root).
    page.click("#btn-security")
    page.wait_for_selector("#security-modal:not(.hidden)", timeout=5000)
    page.wait_for_selector("#stab-btn-users:not(.hidden)", timeout=5000)
    page.click("#stab-btn-users")
    page.wait_for_selector("#stab-users:not(.hidden)", timeout=5000)

    # Verify DB status block & user creation controls exist.
    for sel in (
        "#toggle-allow-registration",
        "#admin-user-form",
        "#admin-new-username",
        "#admin-new-display",
        "#admin-new-password",
        "#admin-new-role",
        "#btn-admin-create-user",
        "#btn-admin-refresh-users",
        "#admin-users-list",
    ):
        assert page.query_selector(sel) is not None, f"missing {sel}"

    # Create a user from the root Settings -> Users tab.
    page.fill("#admin-new-username", "e2ebob")
    page.fill("#admin-new-display", "Bob E2E")
    page.fill("#admin-new-password", "BobPass-12345!")
    page.select_option("#admin-new-role", "user")
    page.click("#btn-admin-create-user")
    page.wait_for_function(
        "() => (document.getElementById('admin-users-list')?.textContent || '').includes('e2ebob')",
        timeout=8000,
    )

    # Enable self-registration from Settings -> Users tab.
    page.evaluate(
        "if (!document.getElementById('toggle-allow-registration').checked) document.getElementById('toggle-allow-registration').click()"
    )
    page.wait_for_function(
        "() => (document.getElementById('registration-status-badge')?.textContent || '').includes('Enabled')",
        timeout=5000,
    )
    page.click("#btn-admin-refresh-users")
    page.wait_for_timeout(150)

    # Use a fresh unauthenticated context sharing the same Playwright browser.
    try:
        reg_ctx = page.context.browser.new_context()
        try:
            reg_page = reg_ctx.new_page()
            from tests.e2e.conftest import _start_page_logging

            _start_page_logging(reg_page)
            reg_page.goto(e2e_env["base_url"])
            reg_page.wait_for_selector("#login-view:not(.hidden)", timeout=10000)
            reg_page.wait_for_selector("#login-mode-toggle-wrap:not(.hidden)", timeout=5000)
            reg_page.click("#btn-toggle-register")
            reg_page.wait_for_selector("#register-form:not(.hidden)", timeout=5000)

            for sel in ("#reg-user", "#reg-display", "#reg-pass", "#reg-pass-confirm", "#btn-reg-submit"):
                assert reg_page.query_selector(sel) is not None, f"missing {sel}"

            reg_page.fill("#reg-user", "e2ealice")
            reg_page.fill("#reg-display", "Alice E2E")
            reg_page.fill("#reg-pass", "AlicePass-12345!")
            reg_page.fill("#reg-pass-confirm", "AlicePass-12345!")
            reg_page.click("#btn-reg-submit")
            reg_page.wait_for_function(
                "() => !document.getElementById('app-view').classList.contains('hidden')",
                timeout=10000,
            )
            assert reg_page.text_content("#user-label").strip() == "e2ealice"

            # Non-root user must NOT see the Users tab in Settings.
            reg_page.click("#btn-security")
            reg_page.wait_for_selector("#security-modal:not(.hidden)", timeout=5000)
            assert reg_page.evaluate(
                "document.getElementById('stab-btn-users').classList.contains('hidden')"
            )
            reg_page.click("#btn-close-security")
        finally:
            reg_ctx.close()
    finally:
        # Restore registration toggle to disabled so sibling tests start clean.
        page.evaluate(
            "if (document.getElementById('toggle-allow-registration').checked) document.getElementById('toggle-allow-registration').click()"
        )
        page.wait_for_function(
            "() => (document.getElementById('registration-status-badge')?.textContent || '').includes('Disabled')",
            timeout=5000,
        )
        page.click("#btn-close-security")
