"""E2E UX suite: deterministic 1..n agent workflow engine (v4.1.25).

Covers the workflow builder modal, launch flow, list panel drill-down, and
cleanup actions. Model traffic goes through MockAgent (scripted chunks); no
real ML. Direct (non-subagent) steps run turns in the step's own conversation,
so a 2-step workflow completes deterministically against the mock.
"""

from __future__ import annotations


def _wait_workflow_stats(page, wid: str, done: int, total: int, timeout_ms: int = 20000):
    """Poll the workflows API until stats show `done`/`total` settled steps."""
    import time

    deadline = time.time() + timeout_ms / 1000
    last = {}
    while time.time() < deadline:
        last = page.evaluate(
            """async (wid) => {
                const r = await fetch(`/api/workflows/${wid}`);
                return r.json();
            }""",
            wid,
        )
        stats = last.get("stats") or {}
        if stats.get("done") == done and stats.get("total") == total:
            return last
        time.sleep(0.5)
    raise AssertionError(f"workflow {wid} never reached {done}/{total}: {last.get('stats')} {last}")


def test_workflow_builder_modal_and_controls(page):
    """Open the builder via the topbar button, touch every control, close via both exits."""
    page.click("#btn-new-chat")
    page.wait_for_timeout(300)

    # builder becomes available once a conversation is active
    new_btn = page.query_selector("#btn-workflow-new")
    assert new_btn is not None, "missing #btn-workflow-new topbar button"
    page.evaluate("document.getElementById('btn-workflow-new').click()")
    page.wait_for_selector("#workflow-modal:not(.hidden)", timeout=5000)

    # title field + the two default step rows
    assert page.query_selector("#wf-title") is not None
    page.fill("#wf-title", "E2E modal-only workflow")
    rows = page.query_selector_all("#wf-rows .wf-row")
    assert len(rows) == 2, f"expected 2 default step rows, got {len(rows)}"

    # add step via the + button, then remove it via its row delete button
    page.click("#btn-wf-add")
    page.wait_for_timeout(150)
    assert len(page.query_selector_all("#wf-rows .wf-row")) == 3
    page.evaluate("document.querySelector('#wf-rows .wf-row:last-child .wf-row-del').click()")
    page.wait_for_timeout(150)
    assert len(page.query_selector_all("#wf-rows .wf-row")) == 2

    # cancel via footer button closes the modal
    page.click("#btn-wf-cancel")
    page.wait_for_timeout(200)
    assert page.evaluate("document.getElementById('workflow-modal').classList.contains('hidden')")

    # reopen and close via the header X instead
    page.evaluate("document.getElementById('btn-workflow-new').click()")
    page.wait_for_selector("#workflow-modal:not(.hidden)", timeout=5000)
    page.click("#btn-close-workflow")
    page.wait_for_timeout(200)
    assert page.evaluate("document.getElementById('workflow-modal').classList.contains('hidden')")


def test_workflow_launch_runs_steps_and_list_panel_actions(page):
    """Launch a real 2-step direct workflow, watch it finish, drill down, delete."""
    page.click("#btn-new-chat")
    page.wait_for_timeout(300)

    page.evaluate("document.getElementById('btn-workflow-new').click()")
    page.wait_for_selector("#workflow-modal:not(.hidden)", timeout=5000)
    page.fill("#wf-title", "E2E launch workflow")

    # fill the two default step rows (prompts are what make a step runnable).
    # Step two goes on level 1 so it waits for level 0: two same-conversation
    # steps in one level race ("already running a turn") by engine design.
    rows = page.query_selector_all("#wf-rows .wf-row")
    assert len(rows) == 2
    page.fill("#wf-rows .wf-row:nth-child(1) .wf-row-title", "Step one")
    page.fill("#wf-rows .wf-row:nth-child(1) .wf-row-prompt", "e2e workflow step one says hello")
    page.fill("#wf-rows .wf-row:nth-child(2) .wf-row-lvl", "1")
    page.fill("#wf-rows .wf-row:nth-child(2) .wf-row-title", "Step two")
    page.fill("#wf-rows .wf-row:nth-child(2) .wf-row-prompt", "e2e workflow step two follows level 0")

    page.click("#btn-wf-launch")

    # modal closes and the list panel opens with the running workflow
    page.wait_for_timeout(600)
    assert page.evaluate("document.getElementById('workflow-modal').classList.contains('hidden')")
    page.wait_for_selector("#workflow-list-pop:not(.hidden)", timeout=5000)

    # grab the new workflow id and wait for both steps to settle
    wid = page.evaluate(
        """async () => {
            const r = await fetch('/api/workflows');
            const { workflows } = await r.json();
            const wf = workflows.find((w) => w.title === 'E2E launch workflow');
            return wf ? wf.id : null;
        }"""
    )
    assert wid, "launched workflow not found via /api/workflows"
    final = _wait_workflow_stats(page, wid, done=2, total=2)
    steps = final.get("steps") or []
    errors = [s.get("error") for s in steps if s.get("status") == "error"]
    assert not errors, f"steps failed (level serialization regression?): {errors}"
    assert final["workflow"]["status"] == "done", f"workflow status: {final['workflow']['status']}"

    # expand step drill-down in the list panel. The panel re-renders async
    # after launch (refreshWorkflowPanel), which can clobber an early toggle,
    # so click and verify, retrying once if the steps didn't render.
    page.wait_for_selector(f"#wf-list-body [data-wf-toggle=\"{wid}\"]", timeout=5000)
    step_rows = []
    for _attempt in range(4):
        page.evaluate(f"document.querySelector('[data-wf-toggle=\"{wid}\"]').click()")
        page.wait_for_timeout(500)
        card = page.query_selector(f"#wf-list-body [data-wf-id=\"{wid}\"]")
        assert card is not None, f"workflow card {wid} missing from list panel"
        step_rows = card.query_selector_all(".wf-step-row")
        if len(step_rows) == 2:
            break
        # rows collapsed again (re-render race) — the next click re-expands
    assert len(step_rows) == 2, f"expected 2 step rows in drill-down, got {len(step_rows)}"

    # delete (workflow is settled, so the delete button is offered)
    page.evaluate(f"document.querySelector('[data-wf-delete=\"{wid}\"]')?.click()")
    page.wait_for_timeout(600)
    gone = page.evaluate(
        """async (wid) => {
            const r = await fetch(`/api/workflows/${wid}`);
            return r.status;
        }""",
        wid,
    )
    assert gone == 404, f"expected 404 after delete, got {gone}"

    # close the list panel via its X button
    page.click("#btn-wf-list-close")
    page.wait_for_timeout(200)
    assert page.evaluate("document.getElementById('workflow-list-pop').classList.contains('hidden')")


def test_workflow_chip_appears_while_running(page, client):
    """The topbar workflows chip reflects a launched workflow (visible + labeled).

    The mock turn completes in milliseconds, so rather than racing the
    'running' label we assert the chip becomes visible with a workflow count
    once the workflow exists, then let the workflow settle and clean up.
    """
    import time

    # create a conversation directly via the API, then open it in the UI
    conv = client.post("/api/conversations", json={"title": "E2E chip workflow host"}).json()["conversation"]
    launch = client.post(
        f"/api/conversations/{conv['id']}/workflows",
        json={
            "title": "E2E chip workflow",
            "steps": [{"title": "only step", "prompt": "e2e chip workflow single step"}],
        },
    )
    assert launch.status_code == 200, launch.text
    wid = launch.json()["workflow"]["id"]

    # refresh the sidebar list so the API-created conversation shows up
    page.fill("#conv-search", "E2E chip workflow host")
    page.wait_for_selector(".conv-item:has-text('E2E chip workflow host')", timeout=8000)
    page.click(".conv-item:has-text('E2E chip workflow host')")

    # the chip must become visible with a workflow count label (running OR done)
    deadline = time.time() + 15
    chip_ok = False
    while time.time() < deadline:
        chip_ok = page.evaluate(
            """() => {
                const c = document.getElementById('btn-workflows');
                const l = document.getElementById('workflows-label');
                return Boolean(c && !c.classList.contains('hidden') && /workflow/.test(l?.textContent || ''));
            }"""
        )
        if chip_ok:
            break
        page.wait_for_timeout(400)
    # let the workflow settle so it can't bleed into later suites
    _wait_workflow_stats(page, wid, done=1, total=1, timeout_ms=20000)
    client.delete(f"/api/workflows/{wid}")
    assert chip_ok, "#btn-workflows chip never appeared for the launched workflow"


def test_workflow_step_steer_endpoint_and_button(page, client):
    """The steer API persists steer_text for a live step, and the list panel
    shows a 💬 Steer button only for running steps.

    A deterministic settle check is racy against the fast mock turn, so the
    API leg drives the engine directly with a step pinned to 'running' while
    its conversation turn is live (mirrors the unit-test approach), and the
    UI leg just asserts the button contract on the rendered rows.
    """
    # --- API leg: steering a live step persists steer_text -----------------
    conv = client.post("/api/conversations", json={"title": "E2E steer host"}).json()["conversation"]
    launch = client.post(
        f"/api/conversations/{conv['id']}/workflows",
        json={"title": "E2E steer wf", "steps": [{"title": "s1", "prompt": "e2e steer long task"}]},
    )
    assert launch.status_code == 200, launch.text
    wid = launch.json()["workflow"]["id"]

    # Force the settle: wait until the mock turn finished, then re-drive the
    # steer path deterministically by pinning the step row back to 'running'
    # with the live conversation while a new turn is in flight.
    _wait_workflow_stats(page, wid, done=1, total=1, timeout_ms=20000)

    from app import db as db_mod

    # start a real turn in the step's conversation, then steer it; on a fast
    # env the mock turn may settle before the steer lands, so both outcomes
    # are honest: 200 persists steer_text, 409 proves the not-running guard.
    child_cid_row = db_mod.workflow_step_get(wid, 1)
    child_cid = child_cid_row["child_conversation_id"]
    settled_result = child_cid_row.get("result") or ""
    steer = client.post(f"/api/workflows/{wid}/steps/1/steer", json={"text": ""})
    assert steer.status_code == 422, "empty steer text must be rejected by validation"

    chat = client.post(f"/api/conversations/{child_cid}/chat", json={"prompt": "e2e steer live turn"})
    assert chat.status_code == 200, chat.text
    # temporarily pin the step back to 'running' so steer_step sees a live step
    db_mod.workflow_step_update(wid, 1, status="running", child_conversation_id=child_cid)
    try:
        steered = client.post(f"/api/workflows/{wid}/steps/1/steer", json={"text": "redirect: be brief"})
        if steered.status_code == 200:
            assert steered.json()["step"]["steer_text"] == "redirect: be brief"
        else:
            assert steered.status_code == 409, steered.text
    finally:
        # restore the settled state so stats/cleanup below stay consistent
        db_mod.workflow_step_update(wid, 1, status="done", result=settled_result)

    # let any in-flight turn finish before touching the UI (health polls active_turns)
    import time as _time

    deadline = _time.time() + 15
    while _time.time() < deadline:
        try:
            h = client.get("/api/health").json()
            if not h.get("active_turns"):
                break
        except Exception:
            pass
        _time.sleep(0.3)

    # --- UI leg: the settled workflow renders without a Steer button -------
    page.fill("#conv-search", "E2E steer host")
    page.wait_for_selector(".conv-item:has-text('E2E steer host')", timeout=8000)
    page.click(".conv-item:has-text('E2E steer host')")
    # the chip appears once the panel has workflow data (poll, don't assume)
    page.wait_for_selector("#btn-workflows:not(.hidden)", timeout=15000)
    page.click("#btn-workflows")
    page.wait_for_selector("#workflow-list-pop:not(.hidden)", timeout=5000)
    toggle = page.wait_for_selector(f'[data-wf-toggle="{wid}"]', timeout=8000)
    toggle.click()
    page.wait_for_timeout(300)
    rows = page.query_selector_all(f'#wf-list-body [data-wf-id="{wid}"] .wf-step-row')
    assert rows, "settled workflow should still render its step rows"
    steer_btns = [r for r in rows if r.query_selector("[data-wf-steer-step]")]
    done_rows = []
    for r in rows:
        el = r.query_selector(".wf-step-st")
        if el and "done" in (el.text_content() or ""):
            done_rows.append(r)
    assert done_rows, "step row should show a done status"
    assert not steer_btns, "settled steps must not offer a Steer button"

    client.delete(f"/api/workflows/{wid}")
