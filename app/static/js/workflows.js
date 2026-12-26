/* Deterministic multi-step workflows, templates & workflow live polling */
(() => {
  "use strict";
  const Agy = window.Agy;
  const {
    state,
    $,
    api,
    iconSvg,
    escapeHtml,
    showToast,
    formatCompactToks,
    getSelectedWorkspace,
  } = Agy;

  let _wfPollTimer = null;
  let _wfPollInFlight = false;
  let _wfCache = [];
  let _wfOpenWid = null;
  let _wfTplCache = [];

  function wfStatusBadge(status) {
    const map = { running: "badge-indigo", done: "badge-green", error: "badge", cancelled: "badge", pending: "badge" };
    return `<span class="badge ${map[status] || "badge"}">${escapeHtml(status)}</span>`;
  }

  function renderWorkflowChip() {
    const chip = $("btn-workflows");
    const lbl = $("workflows-label");
    if (!chip || !lbl) return;
    const running = _wfCache.filter((w) => (w.workflow?.status || w.status) === "running").length;
    chip.classList.toggle("hidden", running === 0 && _wfCache.length === 0);
    if (running > 0) lbl.textContent = `${running} workflow${running === 1 ? "" : "s"} running`;
    else if (_wfCache.length) lbl.textContent = `${_wfCache.length} workflow${_wfCache.length === 1 ? "" : "s"}`;
  }

  function renderWorkflowList() {
    const body = $("wf-list-body");
    if (!body) return;
    if (!_wfCache.length) {
      body.innerHTML = `<div class="muted small">No workflows yet. Use <b>⧉ Workflow</b> above the composer to build one.</div>`;
      return;
    }
    body.innerHTML = _wfCache.map(({ workflow: wf, steps, stats }) => {
      const expanded = _wfOpenWid === wf.id;
      const st = stats || {};
      const stepRows = expanded
        ? (steps || []).map((s) => `
            <div class="wf-step-row is-${escapeHtml(s.status)}">
              <span>${Number(s.step_no) || 0}. ${escapeHtml(s.title || "Step")}</span>
              ${s.use_subagent ? `<span class="badge badge-indigo" title="Runs as subagent when enabled">${iconSvg("bolt", "agy-ic-xs")}</span>` : ""}
              <span class="wf-step-st">${escapeHtml(s.status)}${s.error ? ` — ${escapeHtml(String(s.error).slice(0, 60))}` : ""}</span>
              ${s.steer_text ? `<span class="wf-step-steered" title="Steering sent: ${escapeHtml(String(s.steer_text).slice(0, 120))}">${iconSvg("message", "agy-ic-xs agy-ic-accent")}</span>` : ""}
              ${s.status === "running" ? `<button type="button" class="btn btn-ghost btn-xs" data-wf-steer-step="1" data-wf-id="${escapeHtml(wf.id)}" data-step-no="${Number(s.step_no) || 0}" title="Steer this running step" aria-label="Steer step ${Number(s.step_no) || 0}">${iconSvg("message", "agy-ic-xs")}Steer</button>` : ""}
              ${s.status === "error" || s.status === "cancelled" ? `<button type="button" class="btn btn-ghost btn-xs" data-wf-retry-step="1" data-wf-id="${escapeHtml(wf.id)}" data-step-no="${Number(s.step_no) || 0}" title="Retry step ${Number(s.step_no) || 0}" aria-label="Retry step ${Number(s.step_no) || 0}">↻</button>` : ""}
            </div>`).join("")
        : "";
      return `
        <div class="wf-card" data-wf-id="${escapeHtml(wf.id)}">
          <div class="wf-card-head">
            <span class="wf-card-title">${escapeHtml(wf.title || wf.id)}</span>
            ${wfStatusBadge(wf.status)}
          </div>
          <div class="wf-card-meta">
            <span>${Number(st.done || 0)}/${Number(st.total ?? (steps || []).length)} steps</span>
            ${Number(st.running || 0) ? `<span>${Number(st.running)} running</span>` : ""}
            ${Number(st.failed || 0) ? `<span>${Number(st.failed)} failed</span>` : ""}
            ${st.tokens ? `<span>${escapeHtml(formatCompactToks(st.tokens))}</span>` : ""}
          </div>
          ${stepRows}
          <div class="wf-card-actions">
            <button type="button" class="btn btn-ghost btn-xs" data-wf-toggle="${escapeHtml(wf.id)}">${expanded ? "▾ Hide steps" : "▸ Steps"}</button>
            ${wf.status === "running" ? `<button type="button" class="btn btn-ghost btn-xs" data-wf-cancel="${escapeHtml(wf.id)}">✕ Cancel</button>` : ""}
            ${wf.status !== "running" ? `<button type="button" class="btn btn-ghost btn-xs" data-wf-delete="${escapeHtml(wf.id)}">${iconSvg("trash", "agy-ic-xs")}Delete</button>` : ""}
          </div>
        </div>`;
    }).join("");
  }

  function upsertWorkflowCache(workflow) {
    if (!workflow) return;
    const idx = _wfCache.findIndex((w) => w.workflow?.id === workflow.id);
    const entry = { workflow, steps: idx >= 0 ? _wfCache[idx].steps : [], stats: idx >= 0 ? _wfCache[idx].stats : {} };
    if (idx >= 0) _wfCache[idx] = entry;
    else _wfCache.unshift(entry);
    renderWorkflowChip();
    if (!$("workflow-list-pop")?.classList.contains("hidden")) renderWorkflowList();
  }

  async function refreshWorkflowPanel() {
    if (!state.user || _wfPollInFlight) return;
    const epoch = Agy.getSessionEpoch?.();
    _wfPollInFlight = true;
    try {
      const { workflows } = await api("/api/workflows");
      if (!state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return;
      const list = workflows || [];
      const detailed = await Promise.all(list.slice(0, 20).map(async (wf) => {
        try { return await api(`/api/workflows/${encodeURIComponent(wf.id)}`); }
        catch { return { workflow: wf, steps: [], stats: {} }; }
      }));
      if (!state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return;
      _wfCache = detailed;
      renderWorkflowChip();
      if (!$("workflow-list-pop")?.classList.contains("hidden")) renderWorkflowList();
      const anyRunning = _wfCache.some((w) => w.workflow?.status === "running");
      if (anyRunning) startWorkflowPoll(); else stopWorkflowPoll();
    } catch {} finally {
      _wfPollInFlight = false;
    }
  }

  function startWorkflowPoll() {
    if (_wfPollTimer) return;
    _wfPollTimer = setInterval(() => {
      if (!state.user || document.visibilityState !== "visible") return;
      refreshWorkflowPanel();
    }, 2500);
  }
  function stopWorkflowPoll() {
    if (_wfPollTimer) { clearInterval(_wfPollTimer); _wfPollTimer = null; }
  }

  function openWorkflowModal() {
    if (!state.activeConvId) { showToast("Open a conversation first"); return; }
    $("wf-error")?.classList.add("hidden");
    $("wf-title").value = "";
    $("wf-rows").innerHTML = "";
    wfRow(); wfRow();
    refreshWorkflowTemplates();
    $("workflow-modal").classList.remove("hidden");
    $("wf-title").focus();
  }

  function wfRow(data = {}) {
    const rows = $("wf-rows");
    if (rows.children.length >= 16) { showToast("Max 16 steps"); return; }
    const row = document.createElement("div");
    row.className = "wf-row";
    const rawLvl = Number(data.level);
    const lvl = Number.isFinite(rawLvl) ? Math.max(0, Math.min(16, Math.trunc(rawLvl))) : 0;
    row.innerHTML = `
      <div class="wf-row-level">
        <span class="lvl-label">Level</span>
        <input class="input-text wf-row-lvl" type="number" min="0" max="16" value="${lvl}" />
      </div>
      <div class="wf-row-main">
        <input class="input-text wf-row-title" placeholder="Step title" value="${escapeHtml(data.title || "")}" />
        <input class="input-text wf-row-prompt" placeholder="Prompt… use {{prev}} for the previous step's result" value="${escapeHtml(data.prompt || "")}" />
        <div class="wf-row-opts">
          <label><input type="checkbox" class="wf-row-sub" ${data.use_subagent ? "checked" : ""} /> ${iconSvg("bolt", "agy-ic-xs agy-ic-accent")} subagent</label>
          <label>on error
            <select class="input-select wf-row-err">
              <option value="stop" ${data.on_error !== "continue" ? "selected" : ""}>stop</option>
              <option value="continue" ${data.on_error === "continue" ? "selected" : ""}>continue</option>
            </select>
          </label>
          <label>retries
            <select class="input-select wf-row-retries">
              ${[0, 1, 2, 3].map((n) => `<option value="${n}" ${Number(data.max_retries || 0) === n ? "selected" : ""}>${n}</option>`).join("")}
            </select>
          </label>
        </div>
      </div>
      <button type="button" class="btn btn-ghost btn-xs wf-row-del" title="Remove step">✕</button>`;
    row.querySelector(".wf-row-del").addEventListener("click", () => row.remove());
    rows.appendChild(row);
  }

  async function launchWorkflow() {
    const errEl = $("wf-error");
    errEl.classList.add("hidden");
    const steps = wfRowsToSteps();
    if (!steps.length) { errEl.textContent = "Add at least one step prompt"; errEl.classList.remove("hidden"); return; }
    const btn = $("btn-wf-launch");
    if (btn?.disabled) return;
    if (btn) btn.disabled = true;
    try {
      const res = await Agy.typedApi("CreateWorkflowReq", `/api/conversations/${encodeURIComponent(state.activeConvId)}/workflows`, { title: $("wf-title").value.trim(), steps }, { method: "POST" });
      $("workflow-modal").classList.add("hidden");
      showToast(`⧉ Workflow launched: ${res.steps.length} step${res.steps.length === 1 ? "" : "s"}`);
      _wfOpenWid = res.workflow.id;
      $("workflow-list-pop")?.classList.remove("hidden");
      refreshWorkflowPanel();
    } catch (e) {
      errEl.textContent = e.message || "Launch failed";
      errEl.classList.remove("hidden");
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  async function workflowListAction(ev) {
    const btn = ev.target.closest("[data-wf-toggle], [data-wf-cancel], [data-wf-delete], [data-wf-retry-step], [data-wf-steer-step], [data-wf-tpl-launch], [data-wf-tpl-del]");
    if (!btn || btn.disabled) return;
    const isMutating = !btn.dataset.wfToggle;
    if (isMutating) btn.disabled = true;
    try {
      if (btn.dataset.wfToggle) {
        _wfOpenWid = _wfOpenWid === btn.dataset.wfToggle ? null : btn.dataset.wfToggle;
        renderWorkflowList();
      } else if (btn.dataset.wfCancel) {
        await api(`/api/workflows/${encodeURIComponent(btn.dataset.wfCancel)}/cancel`, { method: "POST" });
        showToast("Workflow cancelled");
        refreshWorkflowPanel();
      } else if (btn.dataset.wfDelete) {
        await api(`/api/workflows/${encodeURIComponent(btn.dataset.wfDelete)}`, { method: "DELETE" });
        showToast("Workflow deleted");
        refreshWorkflowPanel();
      } else if (btn.dataset.wfSteerStep) {
        const wid = btn.dataset.wfId || btn.dataset.wfSteerStep.split(":")[0];
        const stepNo = btn.dataset.stepNo || btn.dataset.wfSteerStep.split(":")[1];
        const text = ((await Agy.promptText(`Steer step ${stepNo} — send a new instruction to the running step:`)) || "").trim();
        if (!text) return;
        await Agy.typedApi("SteerTextReq", `/api/workflows/${encodeURIComponent(wid)}/steps/${encodeURIComponent(stepNo)}/steer`, { text }, { method: "POST" });
        showToast("Steering instruction sent");
        refreshWorkflowPanel();
      } else if (btn.dataset.wfRetryStep) {
        const wid = btn.dataset.wfId || btn.dataset.wfRetryStep.split(":")[0];
        const stepNo = btn.dataset.stepNo || btn.dataset.wfRetryStep.split(":")[1];
        await api(`/api/workflows/${encodeURIComponent(wid)}/steps/${encodeURIComponent(stepNo)}/retry`, { method: "POST" });
        showToast("↻ Retrying step…");
        refreshWorkflowPanel();
      } else if (btn.dataset.wfTplLaunch) {
        if (!state.activeConvId) { showToast("Open a conversation first"); return; }
        const res = await api(`/api/workflow-templates/${encodeURIComponent(btn.dataset.wfTplLaunch)}/launch`, {
          method: "POST",
          body: JSON.stringify({ conversation_id: state.activeConvId }),
        });
        showToast(`⧉ Template launched: ${res.steps.length} step${res.steps.length === 1 ? "" : "s"}`);
        _wfOpenWid = res.workflow.id;
        $("workflow-list-pop")?.classList.remove("hidden");
        refreshWorkflowPanel();
      } else if (btn.dataset.wfTplDel) {
        if (!(await Agy.confirmDialog("Delete this workflow template?", { danger: true, okLabel: "Delete" }))) return;
        await api(`/api/workflow-templates/${encodeURIComponent(btn.dataset.wfTplDel)}`, { method: "DELETE" });
        showToast("Template deleted");
        refreshWorkflowTemplates();
      }
    } catch (e) { showToast(`Workflow action failed: ${e.message}`); }
    finally { if (isMutating) btn.disabled = false; }
  }

  async function refreshWorkflowTemplates() {
    const epoch = Agy.getSessionEpoch?.();
    try {
      const { templates } = await api("/api/workflow-templates");
      if (!state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return;
      _wfTplCache = templates || [];
    } catch {
      if (!state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return;
      _wfTplCache = [];
    }
    renderWorkflowTemplates();
    renderTemplateSelect();
  }

  function renderWorkflowTemplates() {
    const box = $("wf-tpl-list");
    if (!box) return;
    if (!_wfTplCache.length) {
      box.innerHTML = `<div class="muted small">No saved templates. Build a workflow, then <b>Save as template</b>.</div>`;
      return;
    }
    box.innerHTML = _wfTplCache.map((t) => `
      <div class="wf-card" data-tpl-id="${escapeHtml(t.id)}">
        <div class="wf-card-head">
          <span class="wf-card-title">${escapeHtml(t.name || t.id)}</span>
          <span class="badge">${(t.steps || []).length} step${(t.steps || []).length === 1 ? "" : "s"}</span>
        </div>
        <div class="wf-card-actions">
          <button type="button" class="btn btn-primary btn-xs" data-wf-tpl-launch="${escapeHtml(t.id)}">${iconSvg("play", "agy-ic-xs")}Launch</button>
          <button type="button" class="btn btn-ghost btn-xs" data-wf-tpl-edit="${escapeHtml(t.id)}">Edit in builder</button>
          <button type="button" class="btn btn-ghost btn-xs" data-wf-tpl-sched="${escapeHtml(t.id)}">Schedule…</button>
          <button type="button" class="btn btn-danger btn-xs" data-wf-tpl-del="${escapeHtml(t.id)}" aria-label="Delete template ${escapeHtml(t.name || t.id)}">${iconSvg("trash", "agy-ic-xs")}</button>
        </div>
      </div>`).join("");
  }

  function renderTemplateSelect() {
    const sel = $("wf-template-select");
    if (!sel) return;
    const cur = sel.value;
    sel.innerHTML = `<option value="">— none —</option>` + _wfTplCache
      .map((t) => `<option value="${escapeHtml(t.id)}">${escapeHtml(t.name || t.id)}</option>`).join("");
    if (cur && _wfTplCache.some((t) => t.id === cur)) sel.value = cur;
  }

  function wfRowsToSteps() {
    const steps = [];
    document.querySelectorAll("#wf-rows .wf-row").forEach((row) => {
      const prompt = row.querySelector(".wf-row-prompt").value.trim();
      if (!prompt) return;
      steps.push({
        title: row.querySelector(".wf-row-title").value.trim(),
        prompt,
        level: Math.max(0, Math.min(16, Number(row.querySelector(".wf-row-lvl").value) || 0)),
        use_subagent: row.querySelector(".wf-row-sub").checked,
        on_error: row.querySelector(".wf-row-err").value,
        max_retries: Number(row.querySelector(".wf-row-retries").value) || 0,
      });
    });
    return steps;
  }

  function loadTemplateIntoRows(tpl) {
    const rows = $("wf-rows");
    rows.innerHTML = "";
    (tpl.steps || []).forEach((s) => wfRow(s));
    if (!rows.children.length) wfRow();
  }

  async function saveCurrentAsTemplate() {
    const name = ($("wf-title").value.trim() || (await Agy.promptText("Template name:")) || "").trim();
    if (!name) { showToast("Template needs a name"); return; }
    const steps = wfRowsToSteps();
    if (!steps.length) { showToast("Add at least one step prompt first"); return; }
    try {
      await api("/api/workflow-templates", { method: "POST", body: JSON.stringify({ name, steps }) });
      showToast(`Template saved: ${name}`);
      await refreshWorkflowTemplates();
    } catch (e) { showToast(`Save failed: ${e.message}`); }
  }

  async function scheduleTemplateSteps(steps, name) {
    const cron = ((await Agy.promptText(`Run "${name}" on a cron schedule.\n5-field expression (e.g. '0 8 * * *' for 8 AM daily):`, "0 8 * * *")) || "").trim();
    if (!cron) return;
    try {
      await Agy.typedApi("CreateScheduleReq", "/api/schedules", {
        name, cron_expr: cron, steps,
        workspace: getSelectedWorkspace(),
        backend: $("backend-select")?.value || "primary",
      }, { method: "POST" });
      showToast(`⏱ Scheduled: ${name}`);
    } catch (e) { showToast(`Schedule failed: ${e.message}`); }
  }

  async function templateBarAction(ev) {
    const btn = ev.target.closest("#btn-wf-tpl-load, #btn-wf-tpl-save, #btn-wf-tpl-schedule, #btn-wf-tpl-del, #btn-wf-tpl-new");
    if (!btn) return;
    if (btn.id === "btn-wf-tpl-new") {
      $("workflow-list-pop")?.classList.add("hidden");
      openWorkflowModal();
      $("wf-template-select").value = "";
      $("wf-title").focus();
      return;
    }
    const sel = $("wf-template-select");
    const tpl = _wfTplCache.find((t) => t.id === sel.value);
    try {
      if (btn.id === "btn-wf-tpl-load") {
        if (!tpl) { showToast("Pick a template first"); return; }
        loadTemplateIntoRows(tpl);
        $("wf-title").value = tpl.name || "";
        showToast(`Loaded template: ${tpl.name}`);
      } else if (btn.id === "btn-wf-tpl-save") {
        await saveCurrentAsTemplate();
      } else if (btn.id === "btn-wf-tpl-schedule") {
        const steps = wfRowsToSteps();
        if (!steps.length) { showToast("Add at least one step prompt first"); return; }
        await scheduleTemplateSteps(steps, $("wf-title").value.trim() || "Workflow schedule");
      } else if (btn.id === "btn-wf-tpl-del") {
        if (!tpl) { showToast("Pick a template first"); return; }
        if (!(await Agy.confirmDialog(`Delete template "${tpl.name}"?`, { danger: true, okLabel: "Delete" }))) return;
        await api(`/api/workflow-templates/${encodeURIComponent(tpl.id)}`, { method: "DELETE" });
        showToast("Template deleted");
        await refreshWorkflowTemplates();
      }
    } catch (e) { showToast(`Template action failed: ${e.message}`); }
  }

  async function wfTemplateListAction(ev) {
    const btn = ev.target.closest("[data-wf-tpl-edit], [data-wf-tpl-sched]");
    if (!btn) return;
    const tpl = _wfTplCache.find((t) => t.id === (btn.dataset.wfTplEdit || btn.dataset.wfTplSched));
    if (!tpl) return;
    if (btn.dataset.wfTplEdit) {
      openWorkflowModal();
      loadTemplateIntoRows(tpl);
      $("wf-title").value = tpl.name || "";
    } else {
      await scheduleTemplateSteps(tpl.steps || [], tpl.name || "Workflow schedule");
    }
  }

  function clearWorkflowCache() {
    stopWorkflowPoll();
    _wfCache = [];
    _wfOpenWid = null;
    _wfTplCache = [];
  }

  Object.assign(Agy, {
    clearWorkflowCache,
    wfStatusBadge,
    renderWorkflowChip,
    renderWorkflowList,
    upsertWorkflowCache,
    refreshWorkflowPanel,
    startWorkflowPoll,
    stopWorkflowPoll,
    openWorkflowModal,
    wfRow,
    launchWorkflow,
    workflowListAction,
    refreshWorkflowTemplates,
    renderWorkflowTemplates,
    renderTemplateSelect,
    wfRowsToSteps,
    loadTemplateIntoRows,
    saveCurrentAsTemplate,
    scheduleTemplateSteps,
    templateBarAction,
    wfTemplateListAction,
  });
})();
