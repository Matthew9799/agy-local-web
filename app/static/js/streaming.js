/* SSE stream consumption, reconnection, compaction progress, loop alerts & tool approvals */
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
    renderMarkdown,
    enhanceRenderedMarkdown,
    summarizeToolArgs,
    describeActivityTool,
    isSubagentTool,
    buildSubagentsProgressPanelHtml,
    buildToolCardHtml,
    buildStepsCardHtml,
    buildSharedFilesCardEl,
    mountFileChangesCard,
    renderMessageNode,
    finalizeAssistantRow,
    renderMessages,
    scrollToBottom,
    renderApprovalModePill,
    renderQueueBanner,
    markConvMetaUpdated,
    saveBootCache,
    renderConversations,
    syncTopbarTitle,
    loadConversations,
    refreshStatus,
    resetContextPillState,
    updateContextPillFromMessages,
    refreshLiveContext,
  } = Agy;

  function stopStartupProgress() {}

  function setStartupProgress() {}

  function setLiveActivity() {}

  // v5.10.0: golden-prefill banner controller. The backend emits `golden_prefill`
  // SSE events while a blocking bake/restore runs (app startup, MCP-list or
  // prompt-hash change re-bake, manual regen). While active, Send stays disabled
  // (state.goldenPrefillBusy) so the user's first message never races a cold slot.
  const GOLDEN_PHASE_LABELS = {
    waiting_engine: "Waiting for llama-server…",
    restoring: "Restoring cached system prompt…",
    baking: "Baking golden system prompt…",
    failed: "Golden prefill failed",
    idle: "",
  };

  function setGoldenBanner(phase, pct, detail) {
    const banner = $("golden-banner");
    if (!banner) return;
    if (!phase || phase === "idle") {
      banner.classList.add("hidden");
      return;
    }
    const txt = $("golden-banner-text");
    const fill = $("golden-banner-fill");
    const pctEl = $("golden-banner-pct");
    if (txt) txt.textContent = detail || GOLDEN_PHASE_LABELS[phase] || "Preparing cached system prompt…";
    if (fill) fill.style.width = `${Math.max(4, Math.min(98, Number(pct || 5)))}%`;
    if (pctEl) pctEl.textContent = pct != null ? `${Math.round(Number(pct))}%` : "";
    banner.classList.remove("hidden");
  }

  function syncSendDisabled() {
    const sendBtn = $("btn-send");
    if (sendBtn) sendBtn.disabled = Boolean(state.goldenPrefillBusy && !state.streaming);
  }

  let _goldenEnsurePromise = null;
  function handleGoldenPrefillEvent(payload) {
    const done = Boolean(payload && payload.done);
    if (done) {
      const ok = payload.ok !== false;
      state.goldenPrefillBusy = false;
      syncSendDisabled();
      setGoldenBanner(null);
      const res = payload.result || {};
      if (!ok) {
        const err = res.error || res.reason || "golden prefill failed";
        showToast(`Golden prefill: ${err} — first message will prefill normally`, 5000);
      }
      Agy.refreshGoldenPrefillPanel?.();
      return;
    }
    const prog = (payload && payload.progress) || {};
    state.goldenPrefillBusy = true;
    syncSendDisabled();
    setGoldenBanner(prog.phase || "baking", prog.pct, prog.detail || prog.error || "");
  }

  // Public: run the blocking pre-flight (POST /api/llama-slots/ensure) and keep
  // the banner + Send-gate in sync until it settles. Returns the result JSON.
  // When `silent` is true (boot-time warm-up), the banner is NOT shown and
  // goldenPrefillBusy is NOT set — the engine may not even be up yet, and the
  // user hasn't sent a message. The banner only appears for user-initiated sends.
  async function runGoldenPrefillEnsure(opts = {}) {
    const showBanner = !opts.silent;
    if (_goldenEnsurePromise && !opts.force) return _goldenEnsurePromise;
    if (state.goldenPrefillBusy && !opts.force) return { ok: true, in_flight: true };
    if (showBanner) {
      state.goldenPrefillBusy = true;
      syncSendDisabled();
      setGoldenBanner("waiting_engine", 4, opts.label || "Preparing cached system prompt…");
    }
    const p = (async () => {
      try {
        const res = await api("/api/llama-slots/ensure", { method: "POST" });
        const ok = res && res.ok !== false && !res.error;
        if (showBanner) {
          state.goldenPrefillBusy = false;
          syncSendDisabled();
          setGoldenBanner(null);
        }
        if (!ok) {
          const err = (res && (res.error || res.reason)) || "golden prefill unavailable";
          if (!opts.silent) showToast(`Golden prefill: ${err}`, 5000);
        } else if (!res.skipped && !opts.silent) {
          showToast(res.restored ? "Golden prefill restored — chats start instantly" : "Golden prefill baked — chats start instantly", 3500);
        }
        Agy.refreshGoldenPrefillPanel?.();
        return res || {};
      } catch (e) {
        if (showBanner) {
          state.goldenPrefillBusy = false;
          syncSendDisabled();
          setGoldenBanner(null);
        }
        if (!opts.silent) showToast(`Golden prefill check failed: ${e.message}`, 4500);
        return { ok: false, error: e.message };
      } finally {
        if (_goldenEnsurePromise === p) _goldenEnsurePromise = null;
      }
    })();
    _goldenEnsurePromise = p;
    return p;
  }

  function updateLiveThoughtPeek() {}

  let _approvalPollTimer = null;
  function syncApprovalDockState(dock) {
    if (!dock) return;
    dock.classList.toggle("has-question", Boolean(dock.querySelector(".question-card")));
    dock.classList.toggle("hidden", !dock.children.length);
  }

  function clearApprovalDock() {
    const dock = $("approval-dock");
    if (!dock) return;
    dock.innerHTML = "";
    dock.classList.remove("has-question");
    dock.classList.add("hidden");
  }

  function stopApprovalHeartbeat() {
    if (_approvalPollTimer) { clearInterval(_approvalPollTimer); _approvalPollTimer = null; }
  }

  async function syncPendingApprovals(cid) {
    if (!cid || state.activeConvId !== cid) return;
    try {
      const data = await api(`/api/conversations/${encodeURIComponent(cid)}/approvals`);
      if (state.activeConvId !== cid) return;
      const pendingList = data.pending || [];
      const pendingIds = new Set(pendingList.map((p) => p.approval_id));
      const pendingQuestions = data.pending_questions || [];
      const questionIds = new Set(pendingQuestions.map((q) => q.question_id));
      const dock = $("approval-dock");
      if (dock) {
        dock.querySelectorAll(".approval-card").forEach((el) => {
          if (!pendingIds.has(el.dataset.approvalId)) el.remove();
        });
        dock.querySelectorAll(".question-card").forEach((el) => {
          if (!questionIds.has(el.dataset.questionId)) el.remove();
        });
        for (const p of pendingList) {
          if (!dock.querySelector(`[data-approval-id="${CSS.escape(p.approval_id)}"]`)) {
            showPendingApprovalInDock(p);
            showToast(`Approval needed: ${p.name}`, 4500);
          }
        }
        for (const q of pendingQuestions) {
          if (!dock.querySelector(`[data-question-id="${CSS.escape(q.question_id)}"]`)) {
            showPendingQuestionInDock(q);
            showToast(q.title ? `Input needed: ${q.title}` : "Antigravity has a question", 4500);
          }
        }
        syncApprovalDockState(dock);
      }
    } catch {}
  }

  function startApprovalHeartbeat(cid) {
    stopApprovalHeartbeat();
    if (!cid) return;
    syncPendingApprovals(cid);
    _approvalPollTimer = setInterval(() => {
      if (state.streaming && state.activeConvId === cid) syncPendingApprovals(cid);
    }, 3000);
  }

  let _compactionTimer = null;
  let _compactionHideTimer = null;
  let _compactionMode = null;
  function stopCompactionProgress(completed = false, summaryLabel = "") {
    if (_compactionTimer) { clearInterval(_compactionTimer); _compactionTimer = null; }
    if (_compactionHideTimer) { clearTimeout(_compactionHideTimer); _compactionHideTimer = null; }
    _compactionMode = null;
    const banner = $("compaction-banner");
    const fill = $("compaction-progress-fill");
    const etaEl = $("compaction-eta");
    const txt = $("compaction-banner-text");
    if (!banner) return;
    if (completed && !banner.classList.contains("hidden")) {
      if (fill) fill.style.width = "100%";
      if (etaEl) etaEl.textContent = "Done";
      if (summaryLabel && txt) txt.textContent = summaryLabel;
      _compactionHideTimer = setTimeout(() => {
        _compactionHideTimer = null;
        banner.classList.add("hidden");
      }, 1500);
    } else {
      banner.classList.add("hidden");
    }
  }

  function startCompactionProgress(detail, etaSecs = 20, mode = "auto") {
    if (_compactionTimer) { clearInterval(_compactionTimer); _compactionTimer = null; }
    if (_compactionHideTimer) { clearTimeout(_compactionHideTimer); _compactionHideTimer = null; }
    _compactionMode = mode;
    const banner = $("compaction-banner");
    const txt = $("compaction-banner-text");
    const fill = $("compaction-progress-fill");
    const etaEl = $("compaction-eta");
    if (!banner) return;
    if (txt) txt.textContent = detail || "Compacting conversation context…";
    banner.classList.remove("hidden");
    const eta = Math.max(4, Number(etaSecs || 20));
    const startedAt = Date.now();
    if (fill) fill.style.width = "8%";
    if (etaEl) etaEl.textContent = `0s / ~${eta}s`;
    _compactionTimer = setInterval(() => {
      const elapsed = (Date.now() - startedAt) / 1000;
      const frac = 1 - Math.exp(-elapsed / Math.max(2.0, eta * 0.65));
      const pct = 8 + 88 * frac;
      if (fill) fill.style.width = `${Math.min(96, pct).toFixed(1)}%`;
      const rem = Math.max(0, Math.ceil(eta - elapsed));
      if (etaEl) etaEl.textContent = rem > 0 ? `${Math.floor(elapsed)}s · ~${rem}s left` : `${Math.floor(elapsed)}s elapsed`;
    }, 250);
  }

  // v5.7.1: the loop alert follows the inline compaction-divider model — a
  // persistent notice inside the live message timeline (never auto-dismissed)
  // plus a cid-scoped sessionStorage record so it can be re-notified after a
  // page refresh. The old floating #loop-banner with an 8s auto-hide timer was
  // re-triggered by the live-turn history replay on every reconnect/refresh and
  // then vanished, which read as a bug.
  //
  // Replay discrimination: every SSE payload carries the live turn's `gen`
  // (injected by LiveTurn::emit). A loop_detected whose gen matches the stored
  // record's gen is a REPLAY of the same turn — the divider is re-added
  // idempotently and the original record (with its original timestamp) is
  // preserved. A different gen is a NEW detection in a later turn — a fresh
  // record + divider replace the old one.
  const LOOP_NOTICE_STORE_KEY = "agy_loop_notice";

  // Module-level live-timeline lookup: mirrors consumeSseResponse's getLiveWrap
  // fallback (the last assistant row in #messages) so showLoopBanner works both
  // from the SSE handler and as a standalone Agy export (tests).
  function getLiveTimelineEl() {
    const box = $("messages");
    if (!box) return null;
    const wrap = box.lastElementChild?.querySelector?.(".msg-assistant") || null;
    if (!wrap) return null;
    let tl = wrap.querySelector(".msg-timeline");
    if (!tl) {
      tl = document.createElement("div");
      tl.className = "msg-timeline";
      wrap.appendChild(tl);
    }
    return tl;
  }

  function formatLoopNoticeTime(ts) {
    try {
      return new Date(ts).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
    } catch {
      return "";
    }
  }

  function readLoopNotice(cid) {
    try {
      const raw = sessionStorage.getItem(LOOP_NOTICE_STORE_KEY);
      if (!raw) return null;
      const rec = JSON.parse(raw);
      if (!rec || rec.cid !== cid) return null;
      return rec;
    } catch {
      return null;
    }
  }

  function buildLoopNoticeEl(detail, ts) {
    const div = document.createElement("div");
    div.className = "loop-divider";
    const when = formatLoopNoticeTime(ts);
    div.textContent = when
      ? `Loop detected at ${when} — thinking output was repeating; recovery notice queued for the next step`
      : "Loop detected — thinking output was repeating; recovery notice queued for the next step";
    div.title = detail || "";
    return div;
  }
  Agy.buildLoopNoticeEl = buildLoopNoticeEl;

  // Append the inline divider to the live timeline (idempotent per turn: a
  // replayed loop_detected must not stack a second divider).
  function appendLoopDivider(detail, ts) {
    const tl = getLiveTimelineEl();
    if (!tl || tl.querySelector(".loop-divider")) return;
    tl.appendChild(buildLoopNoticeEl(detail, ts));
  }

  // Public API used by tests and the SSE handler. `gen` is the live turn's
  // generation id (carried on every SSE payload); when it matches the stored
  // record the event is a replay of the SAME turn — the original record and
  // its timestamp are preserved. A standalone call without gen always records
  // a fresh notice.
  function showLoopBanner(detail, gen = null) {
    const existing = readLoopNotice(state.activeConvId);
    const isReplay = gen != null && existing && existing.gen === gen;
    const ts = isReplay ? existing.ts : Date.now();
    appendLoopDivider(detail, ts);
    if (isReplay) return;
    try {
      sessionStorage.setItem(LOOP_NOTICE_STORE_KEY, JSON.stringify({
        cid: state.activeConvId,
        detail: detail || "",
        ts,
        gen,
      }));
    } catch {}
  }

  function hideLoopBanner() {
    // Kept as an explicit no-op so older callers/tests stay valid; the notice
    // is now a persistent timeline divider and is intentionally NOT cleared on
    // turn settle or new-turn start (same lifecycle as the compaction divider).
  }

  // Re-notify a persisted loop notice after a conversation (re)load — the
  // inline divider is re-rendered by the live-turn replay, this only restores
  // the toast so the user can see roughly when the loop was triggered. Same
  // 5-minute expiry window as the compaction summary toast.
  function renotifyLoopNotice(cid) {
    try {
      const raw = sessionStorage.getItem(LOOP_NOTICE_STORE_KEY);
      if (!raw) return;
      const rec = JSON.parse(raw);
      if (!rec || rec.cid !== cid || Date.now() - rec.ts > 300000) {
        sessionStorage.removeItem(LOOP_NOTICE_STORE_KEY);
        return;
      }
      showToast("Loop detected during this turn — recovery notice was queued", 4500);
    } catch {
      try { sessionStorage.removeItem(LOOP_NOTICE_STORE_KEY); } catch {}
    }
  }

  function setStreamingUi(active, bannerText = "") {
    state.streaming = active;
    $("composer")?.classList.toggle("is-streaming", Boolean(active));
    $("btn-stop").classList.toggle("hidden", !active);
    const sendBtn = $("btn-send");
    sendBtn.classList.toggle("is-steer", Boolean(active));
    if (active) {
      sendBtn.textContent = "Steer ↵";
      sendBtn.title = "Queue steering message (runs as soon as current step finishes)";
      sendBtn.setAttribute("aria-label", "Queue steering message");
    } else {
      sendBtn.innerHTML = '<svg class="agy-ic agy-ic-md" viewBox="0 0 24 24" aria-hidden="true"><line x1="5" y1="12" x2="19" y2="12"/><polyline points="12 5 19 12 12 19"/></svg>';
      sendBtn.title = "Send message";
      sendBtn.setAttribute("aria-label", "Send message");
    }
    if (active) {
      startApprovalHeartbeat(state.activeConvId);
    } else {
      stopApprovalHeartbeat();
      clearApprovalDock();
      stopCompactionProgress(false);
    }
    syncSendDisabled();
    syncFloatingPill(bannerText);
  }

  function syncFloatingPill(bannerText = "") {
    const pill = $("floating-agent-pill");
    if (!pill) return;
    pill.classList.toggle("hidden", !state.drawerMaximized);
    pill.classList.toggle("is-streaming", Boolean(state.streaming));
    const txt = $("pill-status-text");
    if (txt) {
      if (state.streaming) txt.textContent = bannerText || "Agent working…";
      else {
        const active = state.conversations.find((c) => c.id === state.activeConvId);
        txt.textContent = active?.title ? `Chat: ${active.title}` : "Agent ready";
      }
    }
    $("btn-pill-stop")?.classList.toggle("hidden", !state.streaming);
  }

  function setDrawerMaximized(flag) {
    state.drawerMaximized = Boolean(flag);
    const drawer = $("tools-drawer");
    if (drawer) {
      drawer.classList.toggle("is-maximized", state.drawerMaximized);
      if (state.drawerMaximized) drawer.classList.remove("hidden");
    }
    const maxBtn = $("btn-drawer-maximize");
    if (maxBtn) {
      maxBtn.title = state.drawerMaximized ? "Restore side panel" : "Maximize side panel";
      maxBtn.setAttribute("aria-label", maxBtn.title);
    }
    syncFloatingPill();
    if (state.ptyFit) setTimeout(() => { try { state.ptyFit.fit(); } catch {} }, 60);
  }

  function formatUnifiedDiffHtml(diffText) {
    return diffText.split("\n").map((ln) => {
      const esc = escapeHtml(ln);
      if (ln.startsWith("+++") || ln.startsWith("---")) return `<span class="diff-line-hunk">${esc}</span>`;
      if (ln.startsWith("@@")) return `<span class="diff-line-hunk">${esc}</span>`;
      if (ln.startsWith("+")) return `<span class="diff-line-add">${esc}</span>`;
      if (ln.startsWith("-")) return `<span class="diff-line-del">${esc}</span>`;
      return `<span class="diff-line-ctx">${esc}</span>`;
    }).join("");
  }

  function buildApprovalCardEl(payload) {
    const card = document.createElement("div");
    card.className = "approval-card";
    card.dataset.approvalId = payload.approval_id;
    const isEdit = payload.kind === "file_edit";
    const targetPath = (payload.args && (payload.args.path || payload.args.Path || payload.args.TargetFile || payload.args.file_path)) || "";
    const shortTarget = targetPath ? targetPath.split("/").slice(-2).join("/") : "";
    const titleLabel = isEdit
      ? `Review save: <code class="mono">${escapeHtml(shortTarget || payload.name)}</code>`
      : `Approve <code class="mono">${escapeHtml(payload.name)}</code>`;
    const hasDiff = Boolean(payload.diff && payload.diff.trim());
    const detailBody = hasDiff
      ? `<pre class="diff-pre">${formatUnifiedDiffHtml(payload.diff)}</pre>`
      : `<pre class="tool-pre">${escapeHtml(JSON.stringify(payload.args || {}, null, 2))}</pre>`;
    card.innerHTML = `
      <div class="approval-row-top">
        <span class="approval-title" title="${escapeHtml(targetPath || payload.name)}">${titleLabel}</span>
        <div class="approval-btns" style="margin:0">
          <button type="button" class="btn btn-success btn-xs btn-allow">✓ ${isEdit ? "Approve" : "Allow"}</button>
          <button type="button" class="btn btn-danger btn-xs btn-deny">✕ Deny</button>
        </div>
      </div>
      <details class="approval-args-details">
        <summary>${hasDiff ? "View unified diff" : `View details (${escapeHtml(payload.name)})`}</summary>
        ${detailBody}
      </details>
    `;
    const decide = async (allow) => {
      card.querySelectorAll("button").forEach((b) => (b.disabled = true));
      try {
        await api(`/api/approvals/${encodeURIComponent(payload.approval_id)}`, { method: "POST", body: JSON.stringify({ allow }) });
        markApprovalResolved(payload.approval_id, allow, false);
      } catch (e) {
        card.querySelectorAll("button").forEach((b) => (b.disabled = false));
        showToast(`Approval failed: ${e.message || "try again"}`, 4500);
      }
    };
    card.querySelector(".btn-allow").addEventListener("click", () => decide(true));
    card.querySelector(".btn-deny").addEventListener("click", () => decide(false));
    return card;
  }

  function showPendingApprovalInDock(payload) {
    const dock = $("approval-dock");
    if (!dock) return;
    if (dock.querySelector(`[data-approval-id="${CSS.escape(payload.approval_id)}"]`)) return;
    dock.appendChild(buildApprovalCardEl(payload));
    syncApprovalDockState(dock);
  }

  function markApprovalResolved(approvalId, _approved, _timeout = false) {
    if (!approvalId) return;
    const dock = $("approval-dock");
    if (dock) {
      dock.querySelector(`[data-approval-id="${CSS.escape(approvalId)}"]`)?.remove();
      syncApprovalDockState(dock);
    }
  }

  function appendApprovalCard(_wrap, payload) {
    showPendingApprovalInDock(payload);
  }

  function buildQuestionCardEl(payload) {
    const questions = Array.isArray(payload.questions) ? payload.questions : [];
    const card = document.createElement("div");
    card.className = "question-card";
    card.dataset.questionId = payload.question_id;

    const countBadge = questions.length > 1
      ? `<span class="question-count-badge">${questions.length} questions</span>`
      : "";
    const titleHtml = payload.title
      ? `<span class="question-card-title">${escapeHtml(payload.title)}</span>`
      : "";

    const itemsHtml = questions.map((q, qIdx) => {
      const opts = Array.isArray(q.options) ? q.options : [];
      const isMulti = Boolean(q.multi_select);
      const allowCustom = q.allow_custom !== false;
      const numHtml = questions.length > 1 ? `<span class="question-num">${qIdx + 1}.</span>` : "";

      let bodyHtml = "";
      if (opts.length) {
        const hint = isMulti ? "Select all that apply" : "Choose an option";
        const btnsHtml = opts.map((opt) => {
          const rawLabel = String(opt?.label || opt || "");
          const recMatch = rawLabel.match(/^(.*?)\s*\(recommended\)\s*$/i);
          const cleanLabel = recMatch && recMatch[1].trim() ? recMatch[1].trim() : rawLabel;
          const isRec = Boolean(recMatch);
          const desc = String(opt?.description || "").trim();
          return `
            <button type="button" class="question-option-btn" data-q-idx="${qIdx}" data-opt-label="${escapeHtml(rawLabel)}" aria-pressed="false">
              <span class="question-opt-mark ${isMulti ? "is-check" : "is-radio"}">${isMulti ? iconSvg("check", "agy-ic-xs") : ""}</span>
              <span class="question-opt-body">
                <span class="question-opt-label-row">
                  <span class="question-opt-label">${escapeHtml(cleanLabel)}</span>
                  ${isRec ? '<span class="question-opt-rec">Recommended</span>' : ""}
                </span>
                ${desc ? `<span class="question-opt-desc">${escapeHtml(desc)}</span>` : ""}
              </span>
            </button>
          `;
        }).join("");
        const customHtml = allowCustom
          ? `<input type="text" class="input-text input-sm question-custom-input" data-q-idx="${qIdx}" placeholder="${escapeHtml(q.placeholder || "Or type a custom answer…")}" autocomplete="off" />`
          : "";
        bodyHtml = `<div class="question-hint">${hint}</div><div class="question-options${isMulti ? " is-multi" : ""}">${btnsHtml}</div>${customHtml}`;
      } else {
        bodyHtml = `<textarea class="input-text question-textarea" data-q-idx="${qIdx}" rows="2" placeholder="${escapeHtml(q.placeholder || "Type your answer…")}"></textarea>`;
      }

      return `
        <div class="question-item" data-q-idx="${qIdx}" data-q-id="${escapeHtml(q.id || `q${qIdx + 1}`)}">
          <div class="question-prompt">${numHtml}<span class="question-prompt-text">${escapeHtml(q.question || "")}</span></div>
          ${bodyHtml}
        </div>
      `;
    }).join("");

    card.innerHTML = `
      <div class="question-card-head">
        <div class="question-card-head-left">
          <span class="question-pill">${iconSvg("help-circle", "agy-ic-xs")}<span>Question</span></span>
          ${titleHtml}
        </div>
        ${countBadge}
      </div>
      <div class="question-card-body">${itemsHtml}</div>
      <div class="question-card-footer">
        <span class="question-status-hint muted tiny">Waiting for your response…</span>
        <div class="question-card-actions">
          <button type="button" class="btn btn-ghost btn-xs btn-question-skip">Skip</button>
          <button type="button" class="btn btn-primary btn-xs btn-question-submit" disabled>Submit Answer</button>
        </div>
      </div>
    `;

    const selections = questions.map(() => new Set());
    const customValues = questions.map(() => "");
    const submitBtn = card.querySelector(".btn-question-submit");
    const skipBtn = card.querySelector(".btn-question-skip");
    const statusHint = card.querySelector(".question-status-hint");

    const refreshValidity = () => {
      let answeredCount = 0;
      for (let i = 0; i < questions.length; i += 1) {
        if (selections[i].size > 0 || customValues[i].trim().length > 0) answeredCount += 1;
      }
      const allAnswered = questions.length > 0 && answeredCount === questions.length;
      submitBtn.disabled = !allAnswered;
      if (statusHint) {
        statusHint.textContent = questions.length > 1
          ? `${answeredCount} of ${questions.length} answered`
          : (allAnswered ? "Ready to send" : "Waiting for your response…");
      }
    };

    const syncOptionStates = (qIdx) => {
      card.querySelectorAll(`.question-option-btn[data-q-idx="${qIdx}"]`).forEach((btn) => {
        const active = selections[qIdx].has(btn.dataset.optLabel);
        btn.classList.toggle("is-selected", active);
        btn.setAttribute("aria-pressed", active ? "true" : "false");
      });
    };

    card.querySelectorAll(".question-option-btn").forEach((btn) => {
      btn.addEventListener("click", () => {
        const qIdx = Number(btn.dataset.qIdx);
        const label = btn.dataset.optLabel || "";
        const isMulti = Boolean(questions[qIdx]?.multi_select);
        if (isMulti) {
          if (selections[qIdx].has(label)) selections[qIdx].delete(label);
          else selections[qIdx].add(label);
        } else {
          const already = selections[qIdx].has(label) && selections[qIdx].size === 1;
          selections[qIdx].clear();
          if (!already) selections[qIdx].add(label);
          const customInput = card.querySelector(`.question-custom-input[data-q-idx="${qIdx}"]`);
          if (customInput && !already) {
            customInput.value = "";
            customValues[qIdx] = "";
          }
        }
        syncOptionStates(qIdx);
        refreshValidity();
      });
    });

    const submit = async (skipped) => {
      card.querySelectorAll("button, input, textarea").forEach((el) => { el.disabled = true; });
      const body = skipped
        ? { skipped: true }
        : {
            skipped: false,
            answers: questions.map((q, i) => ({
              id: q.id || `q${i + 1}`,
              selected: Array.from(selections[i]),
              custom_text: customValues[i].trim(),
            })),
          };
      try {
        await api(`/api/questions/${encodeURIComponent(payload.question_id)}`, {
          method: "POST",
          body: JSON.stringify(body),
        });
        markQuestionResolved(payload.question_id);
        setLiveActivity(skipped ? "Prompt skipped — continuing…" : "Answer sent — continuing…", "");
      } catch (e) {
        card.querySelectorAll("button, input, textarea").forEach((el) => { el.disabled = false; });
        refreshValidity();
        showToast(`Failed to send answer: ${e.message || "try again"}`, 4500);
      }
    };

    card.querySelectorAll(".question-custom-input").forEach((inp) => {
      inp.addEventListener("input", () => {
        const qIdx = Number(inp.dataset.qIdx);
        customValues[qIdx] = inp.value;
        if (!questions[qIdx]?.multi_select && inp.value.trim().length > 0 && selections[qIdx].size > 0) {
          selections[qIdx].clear();
          syncOptionStates(qIdx);
        }
        refreshValidity();
      });
      inp.addEventListener("keydown", (e) => {
        if (e.key === "Enter" && !e.shiftKey) {
          e.preventDefault();
          if (!submitBtn.disabled) submit(false);
        }
      });
    });

    card.querySelectorAll(".question-textarea").forEach((ta) => {
      ta.addEventListener("input", () => {
        const qIdx = Number(ta.dataset.qIdx);
        customValues[qIdx] = ta.value;
        refreshValidity();
      });
      ta.addEventListener("keydown", (e) => {
        if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
          e.preventDefault();
          if (!submitBtn.disabled) submit(false);
        }
      });
    });

    skipBtn.addEventListener("click", () => submit(true));
    submitBtn.addEventListener("click", () => submit(false));
    refreshValidity();

    const firstTextarea = card.querySelector(".question-textarea");
    if (firstTextarea && typeof requestAnimationFrame === "function") {
      requestAnimationFrame(() => { try { firstTextarea.focus(); } catch {} });
    }
    return card;
  }

  function showPendingQuestionInDock(payload) {
    const dock = $("approval-dock");
    if (!dock || !payload?.question_id) return;
    if (dock.querySelector(`[data-question-id="${CSS.escape(payload.question_id)}"]`)) return;
    dock.appendChild(buildQuestionCardEl(payload));
    syncApprovalDockState(dock);
  }

  function markQuestionResolved(questionId) {
    if (!questionId) return;
    const dock = $("approval-dock");
    if (dock) {
      dock.querySelector(`[data-question-id="${CSS.escape(questionId)}"]`)?.remove();
      syncApprovalDockState(dock);
    }
  }

  function patchLiveStepsCard(wrap, steps, opts = {}) {
    if (!wrap || !Array.isArray(steps) || !steps.length) return null;
    const tmp = document.createElement("div");
    tmp.innerHTML = buildStepsCardHtml(steps, opts).trim();
    const fresh = tmp.firstElementChild;
    if (!fresh) return null;
    const old = wrap.querySelector(":scope > .agy-steps-card");
    if (old) old.replaceWith(fresh);
    else wrap.insertBefore(fresh, wrap.firstChild);
    return fresh;
  }

  function patchLiveSubagentsPanel(wrap, tools) {
    if (!wrap) return null;
    const subTools = Array.isArray(tools) ? tools.filter((t) => isSubagentTool(t)) : [];
    const old = wrap.querySelector(":scope > .agy-subagents-panel");
    if (!subTools.length) {
      if (old) old.remove();
      return null;
    }
    const tmp = document.createElement("div");
    tmp.innerHTML = buildSubagentsProgressPanelHtml(subTools).trim();
    const fresh = tmp.firstElementChild;
    if (!fresh) return null;
    if (old) old.replaceWith(fresh);
    else {
      const stepsCard = wrap.querySelector(":scope > .agy-steps-card");
      if (stepsCard && stepsCard.nextSibling) wrap.insertBefore(fresh, stepsCard.nextSibling);
      else if (stepsCard) wrap.appendChild(fresh);
      else wrap.insertBefore(fresh, wrap.firstChild);
    }
    return fresh;
  }

  async function consumeSseResponse(res, cid, asstMsg, userMsg, asstRow = null, resetOnFirstFrame = null) {
    if (!Array.isArray(asstMsg.segments)) asstMsg.segments = [];
    const box = $("messages");
    const isActiveConv = () => state.activeConvId === cid;
    const getLiveWrap = () => {
      if (!isActiveConv()) return null;
      if (asstRow && asstRow.isConnected) return asstRow.querySelector(".msg-assistant");
      return box.lastElementChild?.querySelector(".msg-assistant") || null;
    };
    const getTimeline = () => {
      const wrap = getLiveWrap();
      if (!wrap) return null;
      let tl = wrap.querySelector(".msg-timeline");
      if (!tl) {
        tl = document.createElement("div");
        tl.className = "msg-timeline";
        wrap.appendChild(tl);
      }
      return tl;
    };

    let activeTextEl = null;
    let textRenderTimer = null;
    let thoughtRenderTimer = null;
    let activityTimer = null;
    const activityStartMs = Date.now();
    let terminalEvent = null;

    const formatElapsedLocal = (ms) => {
      const secs = Math.max(0, Math.floor(ms / 1000));
      if (secs < 60) return `${secs}s`;
      const m = Math.floor(secs / 60);
      const s = secs % 60;
      return `${m}m ${s}s`;
    };

    const ensureLiveActivity = () => {
      const wrap = getLiveWrap();
      if (!wrap) return null;
      let det = wrap.querySelector(":scope > details.agy-activity");
      if (!det) {
        det = document.createElement("details");
        det.className = "agy-activity is-live";
        det.open = false;
        det.innerHTML = `<summary><span class="agy-activity-title">Working</span><span class="agy-activity-time">0s</span><span class="agy-activity-chev">›</span></summary><div class="agy-act-list"><div class="agy-working-line"><span class="agy-thought-shimmer">Working</span></div></div>`;
        const anchorCard = wrap.querySelector(":scope > .agy-subagents-panel") || wrap.querySelector(":scope > .agy-steps-card");
        if (anchorCard && anchorCard.nextSibling) wrap.insertBefore(det, anchorCard.nextSibling);
        else if (anchorCard) wrap.appendChild(det);
        else wrap.insertBefore(det, wrap.firstChild);
        if (!activityTimer) {
          activityTimer = setInterval(() => {
            const w = getLiveWrap();
            const tEl = w && w.querySelector(":scope > details.agy-activity.is-live > summary .agy-activity-time");
            if (tEl) tEl.textContent = formatElapsedLocal(Date.now() - activityStartMs);
          }, 1000);
        }
      }
      return det;
    };

    const updateLiveActivityTitle = (tool) => {
      const det = ensureLiveActivity();
      if (!det) return;
      const titleEl = det.querySelector(":scope > summary .agy-activity-title");
      if (!titleEl) return;
      const desc = describeActivityTool(tool);
      const label = [desc.verb, desc.target].filter(Boolean).join(" ").trim();
      if (label) titleEl.textContent = label.slice(0, 48);
    };

    const settleLiveUi = (finalStatus) => {
      if (activityTimer) { clearInterval(activityTimer); activityTimer = null; }
      const wrapEl = getLiveWrap();
      if (!wrapEl) return;
      const stepSeg = asstMsg.segments.find((s) => s.type === "steps");
      if (stepSeg) {
        patchLiveStepsCard(wrapEl, stepSeg.steps, { isLive: false, finalStatus });
      }
      wrapEl.querySelectorAll(".agy-activity.is-live").forEach((el) => {
        el.classList.remove("is-live");
        if (finalStatus === "done") el.open = false;
      });
      wrapEl.querySelectorAll(".agy-working-line").forEach((el) => el.remove());
      if (finalStatus === "done" || finalStatus === "error" || finalStatus === "cancelled") {
        flushTextRender(true);
        const fcSeg = [...asstMsg.segments].reverse().find((s) => s.type === "file_changes" && Array.isArray(s.files) && s.files.length);
        if (fcSeg) {
          mountFileChangesCard(wrapEl, fcSeg, state.activeConvId, asstMsg.id || "");
        }
      }
    };

    const flushThoughtRender = (finalize = false) => {
      thoughtRenderTimer = null;
      const wrap = getLiveWrap();
      if (!wrap || !asstMsg.thoughts) return;
      const actDet = ensureLiveActivity();
      const actList = actDet && actDet.querySelector(":scope > .agy-act-list");
      let det = wrap.querySelector(".thought-card");
      if (!det && actList) {
        det = document.createElement("details");
        det.className = "thought-card agy-thought-row";
        det.innerHTML = `<summary><span class="agy-thought-label">Thought</span><span class="agy-act-chev">›</span></summary><div class="thought-body"></div>`;
        det.addEventListener("toggle", () => {
          if (det.open) det.querySelector(".thought-body").textContent = asstMsg.thoughts;
        });
        actList.insertBefore(det, actList.firstChild);
      }
      if (!det) return;
      if (finalize || det.open) {
        det.querySelector(".thought-body").textContent = asstMsg.thoughts;
        if (!finalize) scrollToBottom(false);
      }
    };

    const scheduleThoughtRender = () => {
      if (thoughtRenderTimer) return;
      thoughtRenderTimer = setTimeout(flushThoughtRender, 50);
    };

    const splitCompletedMarkdownBlocks = (text) => {
      const blocks = [];
      let cur = [];
      let inFence = false;
      const lines = text.replace(/\r\n/g, "\n").split("\n");
      for (let i = 0; i < lines.length; i++) {
        const ln = lines[i];
        if (/^```/.test(ln.trim())) inFence = !inFence;
        if (!inFence && ln.trim() === "" && cur.length > 0 && i < lines.length - 1) {
          blocks.push(cur.join("\n"));
          cur = [];
        } else {
          cur.push(ln);
        }
      }
      return { frozen: blocks, tail: cur.join("\n") };
    };

    const flushTextRender = (finalize = false) => {
      if (textRenderTimer) { clearTimeout(textRenderTimer); textRenderTimer = null; }
      if (!activeTextEl || !activeTextEl.isConnected) return;
      // v5.17.3 sticky: the burst may no longer be the LAST segment (a tool
      // segment was appended after it by appendToolNode). Render the segment
      // activeTextEl belongs to, not segments.at(-1) — otherwise the
      // finalize on a tool_call would silently skip the sticky burst.
      const lastSeg = [...asstMsg.segments].reverse().find((s) => s.type === "text");
      if (!lastSeg) return;
      if (finalize) {
        activeTextEl.dataset.frozenCount = "0";
        activeTextEl.innerHTML = renderMarkdown(lastSeg.text, false);
        enhanceRenderedMarkdown(activeTextEl);
        activeTextEl.dataset.enhanced = "1";
      } else {
        const { frozen, tail } = splitCompletedMarkdownBlocks(lastSeg.text);
        let frozenCount = Number(activeTextEl.dataset.frozenCount || 0);
        if (frozenCount > frozen.length) {
          activeTextEl.innerHTML = "";
          frozenCount = 0;
        }
        let tailEl = activeTextEl.querySelector(":scope > .md-stream-tail");
        if (!tailEl) {
          tailEl = document.createElement("div");
          tailEl.className = "md-stream-tail";
          activeTextEl.appendChild(tailEl);
        }
        for (let i = frozenCount; i < frozen.length; i++) {
          const blk = document.createElement("div");
          blk.className = "md-stream-block";
          blk.innerHTML = renderMarkdown(frozen[i], false);
          activeTextEl.insertBefore(blk, tailEl);
        }
        activeTextEl.dataset.frozenCount = String(frozen.length);
        tailEl.innerHTML = renderMarkdown(tail, true);
        delete activeTextEl.dataset.enhanced;
      }
      scrollToBottom(false);
    };

    // v5.17.0 + v5.17.3 sticky-last-burst text streaming. Each LLM step
    // emits its own text burst (pre-tool narration, then the final reply).
    // A new burst REPLACES the previously shown text instead of
    // accumulating behind it: only the latest burst is displayed live.
    // Deltas within one burst still accumulate, so a single response still
    // types out normally. A burst ends at the first
    // tool_call / tool_result / done / error / cancelled frame.
    // v5.17.3: the last burst is STICKY. Ending a burst (tool call, tool
    // result, terminal frame) only closes it for the next delta — it never
    // removes the segment or DOM node. The text disappears only when a NEW
    // text delta arrives, so a step that produces no text (tool-only step,
    // silent step) leaves the previous burst visible instead of blanking
    // the row. The server mirrors this (LiveTurn::content is only reset
    // when a step actually emits text — see llm.rs), so refresh/reconnect
    // replays stay consistent.
    let textBurstOpen = false;
    const closeTextBurst = () => { textBurstOpen = false; };

    const appendTextDelta = (delta) => {
      const tl = getTimeline();
      if (!tl) return;
      const lastSeg = asstMsg.segments[asstMsg.segments.length - 1];
      // v5.17.3 sticky: the visible burst may be an EARLIER segment (a tool
      // segment was appended after it by appendToolNode). Locate it by the
      // still-connected activeTextEl, not by segments.at(-1).
      const stickySeg = !textBurstOpen
        ? [...asstMsg.segments].reverse().find((s) => s.type === "text")
        : null;
      if (textBurstOpen && lastSeg && lastSeg.type === "text" && activeTextEl && activeTextEl.parentElement === tl) {
        lastSeg.text += delta;
      } else if (!textBurstOpen && stickySeg && activeTextEl && activeTextEl.isConnected && activeTextEl.parentElement === tl) {
        // New burst: the first delta after a closed burst replaces the
        // sticky one. Remove its DOM node and segment, then start fresh
        // below (fall through to the new-burst branch).
        activeTextEl.remove();
        asstMsg.segments.splice(asstMsg.segments.indexOf(stickySeg), 1);
        activeTextEl = null;
        asstMsg.segments.push({ type: "text", text: delta });
        activeTextEl = document.createElement("div");
        activeTextEl.className = "md-body";
        activeTextEl.dataset.frozenCount = "0";
        tl.appendChild(activeTextEl);
        textBurstOpen = true;
        if (!textRenderTimer) {
          textRenderTimer = setTimeout(() => flushTextRender(false), 40);
        }
        return;
      } else if (lastSeg && lastSeg.type === "text" && activeTextEl && !activeTextEl.isConnected) {
        // v5.10.13: the live row was re-rendered from a snapshot (refresh /
        // reconnect) and activeTextEl points at a detached node. Re-attach
        // to the fresh timeline and keep appending to the same text segment
        // instead of pushing a duplicate segment that renders twice.
        lastSeg.text += delta;
        const lastEl = tl.lastElementChild;
        if (lastEl && lastEl.classList?.contains("md-body")) {
          activeTextEl = lastEl;
        } else {
          activeTextEl = document.createElement("div");
          activeTextEl.className = "md-body";
          tl.appendChild(activeTextEl);
        }
        activeTextEl.dataset.frozenCount = "0";
        if (!activeTextEl.isConnected) tl.appendChild(activeTextEl);
        textBurstOpen = true;
        if (!textRenderTimer) {
          textRenderTimer = setTimeout(() => flushTextRender(false), 40);
        }
        return;
      } else {
        // New burst: no open burst and no sticky burst handled above (first
        // delta of the turn, or the previous burst's element was detached).
        // Drop any stale text segment so only the latest burst is shown.
        // This branch only runs when a new delta actually arrives, so the
        // previous burst stays visible (sticky) through text-less steps.
        const staleSeg = [...asstMsg.segments].reverse().find((s) => s.type === "text");
        if (staleSeg) asstMsg.segments.splice(asstMsg.segments.indexOf(staleSeg), 1);
        asstMsg.segments.push({ type: "text", text: delta });
        activeTextEl = document.createElement("div");
        activeTextEl.className = "md-body";
        activeTextEl.dataset.frozenCount = "0";
        tl.appendChild(activeTextEl);
      }
      textBurstOpen = true;
      if (!textRenderTimer) {
        textRenderTimer = setTimeout(() => flushTextRender(false), 40);
      }
    };

    const appendToolNode = (tool) => {
      flushTextRender(true);
      // v5.17.3 sticky: do NOT drop the preceding text burst here. The
      // tool_call frame only closes the burst (closeTextBurst in the event
      // handler); the burst stays on screen until the next text delta
      // arrives and replaces it in appendTextDelta. Dropping it here made
      // tool-only / text-less steps blank the row. Keep activeTextEl
      // pointing at the (still-connected) burst node so a later delta can
      // finalize/remove it; flushTextRender(true) above already rendered
      // the burst's final markdown.
      const actDet = ensureLiveActivity();
      const actList = actDet && actDet.querySelector(":scope > .agy-act-list");
      const target = actList || getTimeline();
      if (!target) return;
      asstMsg.segments.push({ type: "tool", tool_id: tool.id });
      const tmp = document.createElement("div");
      tmp.innerHTML = buildToolCardHtml(tool, asstMsg.id || "").trim();
      if (tmp.firstElementChild) {
        const workLine = target.querySelector(":scope > .agy-working-line");
        if (workLine) target.insertBefore(tmp.firstElementChild, workLine);
        else target.appendChild(tmp.firstElementChild);
      }
      updateLiveActivityTitle(tool);
      scrollToBottom(false);
    };

    const patchToolNode = (tool) => {
      const wrap = getLiveWrap();
      const existing = wrap && wrap.querySelector(`details.tool-card[data-tool-id="${CSS.escape(tool.id)}"]`);
      const actDet = ensureLiveActivity();
      const target = (actDet && actDet.querySelector(":scope > .agy-act-list")) || getTimeline();
      if (!target && !existing) return;
      const wasOpen = existing ? existing.open : false;
      const tmp = document.createElement("div");
      tmp.innerHTML = buildToolCardHtml(tool, asstMsg.id || "").trim();
      const fresh = tmp.firstElementChild;
      if (!fresh) return;
      if (wasOpen) fresh.open = true;
      if (existing) existing.replaceWith(fresh);
      else if (target) {
        const workLine = target.querySelector(":scope > .agy-working-line");
        if (workLine) target.insertBefore(fresh, workLine);
        else target.appendChild(fresh);
      }
      scrollToBottom(false);
    };

    let reader = null;
    let firstFramePending = Boolean(resetOnFirstFrame);
    let lastByteMs = Date.now();
    Agy.setLastSseByteMs(lastByteMs);
    const staleWatchdog = setInterval(() => {
      if (reader && Date.now() - lastByteMs > 16000) {
        try { reader.cancel(); } catch {}
      }
    }, 4000);

    try {
      await Agy.readSseFrames(
        res,
        (evName, dataStr) => {
          let payload = {};
          try { payload = JSON.parse(dataStr); } catch { return; }
          if (!Array.isArray(asstMsg.tools)) asstMsg.tools = [];
          if (firstFramePending && evName !== "idle" && evName !== "stale" && evName !== "resync" && evName !== "error") {
            firstFramePending = false;
            try {
              const nextRow = resetOnFirstFrame();
              if (nextRow) asstRow = nextRow;
            } catch {}
          }

          if (evName === "idle") {
            terminalEvent = "idle";
            return false;
          } else if (evName === "stale") {
            terminalEvent = "stale";
            return false;
          } else if (evName === "resync") {
            // Server closed the stream on a lagged broadcast (9083a00): the
            // client missed deltas. Mark as a dropped connection so the caller
            // resyncs from GET /api/conversations/:id (authoritative history)
            // instead of finalizing a half-rendered row.
            terminalEvent = "resync";
            return false;
          } else if (evName === "start") {
            if (payload.gen != null && Number.isFinite(Number(payload.gen))) {
              state.turnGen = Number(payload.gen);
            }
            if (userMsg) userMsg.id = payload.user_message_id || userMsg.id;
            asstMsg.id = payload.assistant_message_id || asstMsg.id;
            if (asstRow && asstMsg.id) asstRow.dataset.msgId = asstMsg.id;
          } else if (evName === "title" && payload.title) {
            const c = state.conversations.find((x) => x.id === cid);
            if (c && c.title !== payload.title) {
              c.title = payload.title;
              markConvMetaUpdated(cid);
              saveBootCache();
              renderConversations();
            } else if (isActiveConv()) {
              syncTopbarTitle();
            }
          } else if (evName === "summary" && payload.summary) {
            const c = state.conversations.find((x) => x.id === cid);
            if (c && c.summary !== payload.summary) {
              c.summary = payload.summary;
              markConvMetaUpdated(cid);
              saveBootCache();
              renderConversations();
            }
          } else if (evName === "golden_prefill") {
            handleGoldenPrefillEvent(payload);
          } else if (evName === "status") {
            if (isActiveConv() && payload.progress != null) setStartupProgress(payload.progress, payload.eta_secs || 5);
          } else if (evName === "subagent_update") {
            if (isActiveConv() && payload.run) {
              Agy.upsertOrchRun?.(payload.run);
              const wrapEl = getLiveWrap();
              if (wrapEl && asstMsg.tools.some((t) => isSubagentTool(t))) {
                patchLiveSubagentsPanel(wrapEl, asstMsg.tools);
              }
            }
          } else if (evName === "workflow_update") {
            if (payload.workflow) {
              Agy.upsertWorkflowCache?.(payload.workflow);
            }
          } else if (evName === "compaction") {
            if (isActiveConv()) {
              const active = Boolean(payload.active);
              if (active) {
                startCompactionProgress(payload.detail || "Compacting conversation context…", payload.eta_secs || 20, payload.mode || "auto");
                showToast(payload.mode === "manual" ? "Manual compaction started" : "Auto-compaction triggered", 3500);
                const tl = getTimeline();
                if (tl && !tl.querySelector(".compaction-divider")) {
                  const div = document.createElement("div");
                  div.className = "compaction-divider";
                  div.textContent = payload.mode === "manual"
                    ? "Manual compaction — summarizing conversation state"
                    : "Context auto-compacted to stay within token limits";
                  tl.appendChild(div);
                }
              } else {
                const oldK = payload.old_tokens ? `${(payload.old_tokens / 1000).toFixed(1)}k` : "";
                const newK = payload.new_tokens ? `${(payload.new_tokens / 1000).toFixed(1)}k` : "";
                const lbl = (oldK && newK) ? `Context compacted: ${oldK} → ~${newK} tok` : "Context compacted";
                stopCompactionProgress(true, lbl);
                if (isActiveConv()) {
                  resetContextPillState(state.activeConvId);
                  const lastMsg = [...state.messages].reverse().find((m) => m.usage && m.usage.prompt_tokens);
                  if (lastMsg) lastMsg.usage = {};
                  refreshLiveContext(true);
                }
                if (oldK && newK) {
                  showToast(lbl, 4500);
                  // Persist the compaction summary so it can be re-shown on page refresh
                  try {
                    sessionStorage.setItem("agy_compaction_summary", JSON.stringify({
                      cid: state.activeConvId,
                      label: lbl,
                      ts: Date.now(),
                    }));
                  } catch {}
                }
              }
            }
          } else if (evName === "steps" && Array.isArray(payload.steps)) {
            const existingIdx = asstMsg.segments.findIndex((s) => s.type === "steps");
            const wrapEl = getLiveWrap();
            if (payload.steps.length === 0) {
              if (existingIdx >= 0) asstMsg.segments.splice(existingIdx, 1);
              if (wrapEl) {
                const old = wrapEl.querySelector(":scope > .agy-steps-card");
                if (old) old.remove();
              }
            } else {
              if (existingIdx >= 0) asstMsg.segments[existingIdx] = { type: "steps", steps: payload.steps };
              else asstMsg.segments.unshift({ type: "steps", steps: payload.steps });
              if (wrapEl) patchLiveStepsCard(wrapEl, payload.steps, { isLive: true });
              if (isActiveConv()) {
                stopStartupProgress();
                const activeStep = payload.steps.find((s) => s.status === "in_progress");
                if (activeStep && activeStep.title) setLiveActivity(activeStep.title, "");
              }
            }
            if (isActiveConv()) scrollToBottom(false);
          } else if (evName === "file_changes" && Array.isArray(payload.files) && payload.files.length) {
            const fcSeg = {
              type: "file_changes",
              files: payload.files,
              total_added: Number(payload.total_added || 0),
              total_removed: Number(payload.total_removed || 0),
              prompt: payload.prompt || "",
            };
            const existingIdx = asstMsg.segments.findIndex((s) => s.type === "file_changes");
            if (existingIdx >= 0) asstMsg.segments[existingIdx] = fcSeg;
            else asstMsg.segments.push(fcSeg);
            // Defer rendering the code-change table until the final turn finishes responding.
            const wrapEl = getLiveWrap();
            wrapEl?.querySelector(":scope > .fc-card")?.remove();
          } else if (evName === "shared_files" && Array.isArray(payload.files) && payload.files.length) {
            const sfSeg = { type: "shared_files", files: payload.files };
            const existingIdx = asstMsg.segments.findIndex((s) => s.type === "shared_files");
            if (existingIdx >= 0) asstMsg.segments[existingIdx] = sfSeg;
            else asstMsg.segments.push(sfSeg);
            const wrapEl = getLiveWrap();
            if (wrapEl) {
              const fresh = buildSharedFilesCardEl(payload.files);
              const old = wrapEl.querySelector(":scope > .shared-files-tray");
              if (old) old.replaceWith(fresh);
              else {
                const footerEl = wrapEl.querySelector(":scope > .msg-footer");
                if (footerEl) wrapEl.insertBefore(fresh, footerEl);
                else wrapEl.appendChild(fresh);
              }
            }
            if (isActiveConv()) scrollToBottom(false);
          } else if (evName === "loop_detected") {
            if (isActiveConv()) {
              stopStartupProgress();
              // v5.7.1: inline persistent divider (compaction-divider model).
              // payload.gen is the live turn's generation id: a gen matching
              // the stored record means this is a REPLAY of the same turn
              // (reconnect/refresh) — the divider is re-added idempotently and
              // the original timestamp is kept; any other gen is a NEW
              // detection and records a fresh notice. The toast only fires on
              // a fresh detection; the post-refresh toast is restored by
              // renotifyLoopNotice() on conversation load.
              const prior = readLoopNotice(cid);
              const isReplay = Boolean(prior) && prior.gen === payload.gen;
              showLoopBanner(payload.detail || "Thinking output is repeating itself — recovery queued", payload.gen);
              if (!isReplay) {
                showToast("Loop detected in thinking output — recovery notice queued", 5000);
              }
            }
          } else if (evName === "thought") {
            asstMsg.thoughts += payload.delta || "";
            if (isActiveConv()) {
              stopStartupProgress();
              if (_compactionMode !== "manual") stopCompactionProgress(true);
              const stillRunning = asstMsg.tools.find((t) => t.status === "running");
              if (!stillRunning) setLiveActivity("Thinking…");
              updateLiveThoughtPeek(asstMsg.thoughts);
            }
            scheduleThoughtRender();
          } else if (evName === "text") {
            if (isActiveConv()) {
              stopStartupProgress();
              if (_compactionMode !== "manual") stopCompactionProgress(true);
              const stillRunning = asstMsg.tools.find((t) => t.status === "running");
              if (!stillRunning) setLiveActivity("Writing response…", "");
            }
            const delta = payload.delta || "";
            if (delta) {
              if (!textBurstOpen) {
                // New burst: the displayed text is the burst, not the
                // accumulation. Reset the mirror so the next render shows
                // only this burst (v5.17.0). This only fires on an actual
                // delta, so text-less steps leave asstMsg.content (and the
                // visible burst) untouched (v5.17.3 sticky).
                asstMsg.content = "";
              }
              asstMsg.content += delta;
              appendTextDelta(delta);
            }
          } else if (evName === "content_sync" && typeof payload.content === "string") {
            // Server-authoritative scrub of the CURRENT burst (leaked
            // tool-call markup stripped from LiveTurn::content). The burst
            // is the only text segment; locate it even if a tool segment
            // followed it. When the synced content is empty (the whole burst
            // was markup), drop the burst; otherwise re-render the scrubbed
            // text. v5.17.3: an empty sync must not blank a burst that
            // still has visible text — only scrub when the synced content
            // differs from what is currently shown.
            const syncSeg = [...asstMsg.segments].reverse().find((s) => s.type === "text");
            if (syncSeg && payload.content !== asstMsg.content && payload.content) {
              syncSeg.text = String(payload.content || "").trimEnd();
              if (!syncSeg.text && activeTextEl && activeTextEl.isConnected) {
                activeTextEl.remove();
                activeTextEl = null;
                asstMsg.segments.splice(asstMsg.segments.indexOf(syncSeg), 1);
              } else if (activeTextEl && activeTextEl.isConnected) {
                activeTextEl.dataset.frozenCount = "0";
                activeTextEl.innerHTML = "";
                flushTextRender(false);
              }
            }
            if (payload.content) asstMsg.content = payload.content;
          } else if (evName === "tool_call") {
            // A tool call ends the current text burst (v5.17.0): the next
            // text delta starts a fresh burst that replaces the prior one.
            closeTextBurst();
            const isStepsTool = String(payload.name || "").toLowerCase() === "update_steps";
            if (!asstMsg.tools.some((t) => t.id === payload.id)) {
              asstMsg.tools.push(payload);
              if (!isStepsTool) appendToolNode(payload);
            }
            if (isSubagentTool(payload)) {
              const wrapEl = getLiveWrap();
              if (wrapEl) patchLiveSubagentsPanel(wrapEl, asstMsg.tools);
            }
            if (isActiveConv()) {
              stopStartupProgress();
              if (_compactionMode !== "manual") {
                stopCompactionProgress(false);
                $("compaction-banner").classList.add("hidden");
              }
              if (!isStepsTool) {
                const argHint = summarizeToolArgs(payload.name, payload.args);
                const td = describeActivityTool({ ...payload, status: "running" });
                setLiveActivity([td.verb, td.target].filter(Boolean).join(" ").trim() || `Running ${payload.name}`, argHint);
              }
            }
          } else if (evName === "tool_result") {
            closeTextBurst();
            const isStepsTool = String(payload.name || "").toLowerCase() === "update_steps";
            let idx = payload.id ? asstMsg.tools.findIndex((t) => t.id === payload.id) : -1;
            if (idx < 0) {
              for (let k = asstMsg.tools.length - 1; k >= 0; k--) {
                if (asstMsg.tools[k].status === "running" && (!payload.name || asstMsg.tools[k].name === payload.name)) {
                  idx = k;
                  break;
                }
              }
            }
            if (idx >= 0) {
              asstMsg.tools[idx] = { ...asstMsg.tools[idx], ...payload };
              if (!isStepsTool) patchToolNode(asstMsg.tools[idx]);
            } else {
              asstMsg.tools.push(payload);
              if (!isStepsTool) appendToolNode(payload);
            }
            if (isSubagentTool(payload)) {
              const wrapEl = getLiveWrap();
              if (wrapEl) patchLiveSubagentsPanel(wrapEl, asstMsg.tools);
            }
            if (isActiveConv()) {
              const nextRunning = asstMsg.tools.find((t) => t.status === "running");
              if (nextRunning) {
                const ntd = describeActivityTool({ ...nextRunning, status: "running" });
                setLiveActivity([ntd.verb, ntd.target].filter(Boolean).join(" ").trim() || `Running ${nextRunning.name}`, summarizeToolArgs(nextRunning.name, nextRunning.args));
              } else {
                const doneObj = idx >= 0 ? asstMsg.tools[idx] : payload;
                const dtd = describeActivityTool({ ...doneObj, status: "done" });
                const doneLabel = [dtd.verb, dtd.target].filter(Boolean).join(" ").trim() || (payload.name || "tool");
                setLiveActivity(payload.status === "error" ? `Error: ${doneLabel} · Thinking…` : `${doneLabel} · Thinking…`);
              }
            }
          } else if (evName === "approval_mode") {
            if (isActiveConv()) {
              renderApprovalModePill(payload.mode, {
                allow_all_tools: Boolean(payload.allow_all_tools),
                review_file_edits: Boolean(payload.review_file_edits),
              });
            }
          } else if (evName === "approval_required") {
            if (isActiveConv()) {
              setLiveActivity(`Waiting for approval: ${payload.name}`, summarizeToolArgs(payload.name, payload.args));
              const tl = getTimeline();
              appendApprovalCard(tl, payload);
            }
          } else if (evName === "approval_resolved") {
            if (isActiveConv()) {
              markApprovalResolved(payload.approval_id, Boolean(payload.approved), Boolean(payload.timeout));
              setLiveActivity(payload.approved ? "Approval granted — running…" : "Approval denied — continuing…", "");
            }
          } else if (evName === "question_required") {
            if (isActiveConv()) {
              const firstQ = (payload.questions && payload.questions[0]?.question) || payload.title || "Input needed";
              setLiveActivity("Waiting for your answer…", String(firstQ).slice(0, 72));
              showPendingQuestionInDock(payload);
              scrollToBottom(false);
            }
          } else if (evName === "question_resolved") {
            if (isActiveConv()) {
              markQuestionResolved(payload.question_id);
              setLiveActivity(payload.answered ? "Answer received — continuing…" : "Prompt dismissed — continuing…", "");
            }
          } else if (evName === "queue_update") {
            if (isActiveConv()) {
              state.queue = payload.queue || [];
              renderQueueBanner();
            }
          } else if (evName === "usage") {
            asstMsg.usage = { ...payload, source: payload.source || (payload.estimated ? "estimate" : "usage_log") };
            if (isActiveConv()) updateContextPillFromMessages();
          } else if (evName === "done") {
            closeTextBurst();
            terminalEvent = "done";
            for (const t of asstMsg.tools) {
              if (t.status === "running") { t.status = "done"; patchToolNode(t); }
            }
            if (payload && payload.stop_reason === "steered" && isActiveConv() && state.queue.length) {
              state.queue = state.queue.slice(1);
              renderQueueBanner();
            }
            settleLiveUi("done");
            setTimeout(() => {
              if (!state.user) return;
              loadConversations($("conv-search").value).catch(() => {});
            }, 1200);
            return false;
          } else if (evName === "error") {
            closeTextBurst();
            terminalEvent = "error";
            for (const t of asstMsg.tools) {
              if (t.status === "running") { t.status = "error"; patchToolNode(t); }
            }
            settleLiveUi("error");
            const errDelta = (asstMsg.content ? "\n\n" : "") + `**Error:** ${payload.message || "Unknown error"}`;
            asstMsg.content += errDelta;
            appendTextDelta(errDelta);
            if (isActiveConv()) showToast(payload.message || "Stream error", 4500);
            return false;
          } else if (evName === "cancelled") {
            closeTextBurst();
            terminalEvent = "cancelled";
            for (const t of asstMsg.tools) {
              if (t.status === "running") { t.status = "cancelled"; patchToolNode(t); }
            }
            if (isActiveConv() && state.queue.length) {
              state.queue = [];
              renderQueueBanner();
            }
            settleLiveUi("cancelled");
            if (isActiveConv()) showToast("Generation stopped");
            return false;
          }
        },
        {
          onReader: (r) => {
            reader = r;
            Agy.setActiveStreamReader(r);
          },
          onBytes: () => {
            lastByteMs = Date.now();
            Agy.setLastSseByteMs(lastByteMs);
          },
        }
      );
    } finally {
      clearInterval(staleWatchdog);
      if (Agy.getActiveStreamReader() === reader) Agy.setActiveStreamReader(null);
      if (activityTimer) { clearInterval(activityTimer); activityTimer = null; }
      if (thoughtRenderTimer) { clearTimeout(thoughtRenderTimer); }
      if (state.goldenPrefillBusy) {
        state.goldenPrefillBusy = false;
        syncSendDisabled();
        setGoldenBanner(null);
      }
      if (asstMsg.thoughts) flushThoughtRender(true);
      flushTextRender(true);
    }
    return terminalEvent;
  }

  function showSseReconnectOverlay(title = "Reconnecting to live turn…", subtitle = "Restoring the active SSE stream and syncing conversation state.") {
    const el = $("sse-reconnect-overlay");
    if (!el) return;
    const tEl = $("sse-reconnect-title");
    const sEl = $("sse-reconnect-sub");
    if (tEl && title) tEl.textContent = title;
    if (sEl && subtitle) sEl.textContent = subtitle;
    el.classList.remove("hidden");
  }

  function hideSseReconnectOverlay() {
    $("sse-reconnect-overlay")?.classList.add("hidden");
  }

  let _reconnectCid = null;
  async function reconnectLiveTurn(cid, existingRow = null) {
    if (!cid) return;
    if (_reconnectCid === cid && state.abortController && !state.abortController.signal.aborted) return;
    if (state.abortController) {
      try { state.abortController.abort(); } catch {}
      state.abortController = null;
    }
    _reconnectCid = cid;
    showSseReconnectOverlay(
      "Reconnecting to live turn…",
      "Restoring the active SSE stream and syncing conversation state."
    );
    let asstMsg = state.messages[state.messages.length - 1];
    let asstRow = existingRow;
    if (!asstMsg || asstMsg.role !== "assistant") {
      asstMsg = { id: "a-live", role: "assistant", content: "", thoughts: "", tools: [], segments: [], usage: {}, status: "streaming" };
      state.messages.push(asstMsg);
      asstRow = renderMessageNode(asstMsg, state.messages.length - 1);
      $("empty-state").classList.add("hidden");
      $("messages").appendChild(asstRow);
      scrollToBottom(false);
    } else {
      asstMsg.status = "streaming";
      if (!asstRow || !asstRow.isConnected) {
        asstRow = $("messages").lastElementChild;
      }
      if (asstRow && asstRow.isConnected && !asstMsg.content && !asstMsg.thoughts && !(asstMsg.tools && asstMsg.tools.length)) {
        const freshRow = renderMessageNode(asstMsg, state.messages.length - 1);
        asstRow.replaceWith(freshRow);
        asstRow = freshRow;
      }
    }

    const ac = new AbortController();
    state.abortController = ac;
    setStreamingUi(true, "Reconnected to live turn…");
    if (!Agy.getUserScrolledUp()) scrollToBottom(true);
    let term = null;
    let handingOffToQueue = false;
    try {
      for (let attempt = 0; attempt < 3 && !term && !ac.signal.aborted; attempt++) {
        if (attempt > 0) {
          showSseReconnectOverlay(
            "Reconnecting to live stream…",
            `Attempt ${attempt + 1} of 3 — waiting for the server stream…`
          );
          await new Promise((r) => setTimeout(r, 900 * attempt));
          if (state.activeConvId !== cid || ac.signal.aborted) break;
        }
        let resetArmed = false;
        const resetOnFirstFrame = () => {
          hideSseReconnectOverlay();
          if (resetArmed) return null;
          resetArmed = true;
          asstMsg.content = ""; asstMsg.thoughts = ""; asstMsg.tools = []; asstMsg.segments = []; asstMsg.status = "streaming";
          const freshRow = renderMessageNode(asstMsg, state.messages.length - 1);
          if (asstRow && asstRow.isConnected) {
            asstRow.replaceWith(freshRow);
            asstRow = freshRow;
          } else if (state.activeConvId === cid) {
            $("empty-state")?.classList.add("hidden");
            $("messages")?.appendChild(freshRow);
            asstRow = freshRow;
          }
          return freshRow;
        };
        try {
          const res = await fetch(`/api/conversations/${encodeURIComponent(cid)}/stream?gen=${encodeURIComponent(state.turnGen)}`, { credentials: "same-origin", signal: ac.signal });
          if (state.activeConvId !== cid || ac.signal.aborted) return;
          if (res.status === 401) { Agy.showLogin(); return; }
          if (res.status === 404 || (res.status >= 400 && res.status < 500 && res.status !== 408 && res.status !== 429)) {
            term = "error";
            break;
          }
          if (res.ok && res.body) {
            term = await consumeSseResponse(res, cid, asstMsg, null, asstRow, resetOnFirstFrame);
            if (state.activeConvId !== cid || ac.signal.aborted) return;
          }
        } catch (err) {
          if (err?.name === "AbortError" || ac.signal.aborted) throw err;
          if (attempt === 2) throw err;
        }
      }
      if ((term === "idle" || term === "stale" || term === "resync") && state.activeConvId === cid && !ac.signal.aborted) {
        const synced = await api(`/api/conversations/${encodeURIComponent(cid)}`, { signal: ac.signal }).catch(() => null);
        if (state.activeConvId !== cid || ac.signal.aborted) return;
        if (synced?.messages) {
          state.messages = synced.messages;
          state.turnGen = Number(synced.gen || state.turnGen);
          state.queue = synced.queue || [];
          renderQueueBanner();
          renderMessages();
        }
        if (term === "resync" && synced?.running) {
          const nextDepth = (window.__agyResyncDepth || 0) + 1;
          if (nextDepth <= 5) {
            window.__agyResyncDepth = nextDepth;
            handingOffToQueue = true;
            if (_reconnectCid === cid) _reconnectCid = null;
            await new Promise((r) => setTimeout(r, Math.min(5000, 500 * nextDepth)));
            if (state.activeConvId === cid && !ac.signal.aborted) reconnectLiveTurn(cid);
            return;
          }
          window.__agyResyncDepth = 0;
        } else {
          window.__agyResyncDepth = 0;
        }
      } else {
        asstMsg.status = (term === "error" || term === null) ? "error" : (term === "cancelled" ? "cancelled" : "done");
        if (state.activeConvId === cid && !ac.signal.aborted) {
          finalizeAssistantRow(asstRow, asstMsg, state.messages.length - 1);
        }
      }
      if (!ac.signal.aborted && state.activeConvId === cid) {
        updateContextPillFromMessages();
        refreshLiveContext(true);
        refreshStatus();
      }

      if (state.activeConvId === cid && !ac.signal.aborted) {
        const prevGen = Number(state.turnGen || 0);
        let check = null;
        for (let i = 0; i < 3; i++) {
          check = await api(`/api/conversations/${encodeURIComponent(cid)}`, { signal: ac.signal }).catch(() => null);
          if (state.activeConvId !== cid || ac.signal.aborted) return;
          if (check && (check.running || !check.queue?.length)) break;
          await new Promise((r) => setTimeout(r, 400));
          if (state.activeConvId !== cid || ac.signal.aborted) return;
        }
        if (check && state.activeConvId === cid && !ac.signal.aborted) {
          state.queue = check.queue || [];
          const nextGen = check.gen != null ? Number(check.gen) : prevGen;
          state.turnGen = nextGen;
          renderQueueBanner();
          if (check.running && nextGen > prevGen) {
            handingOffToQueue = true;
            state.messages = check.messages || [];
            renderMessages();
            if (_reconnectCid === cid) _reconnectCid = null;
            reconnectLiveTurn(cid);
          }
        }
      }
    } catch (e) {
      if (e.name !== "AbortError") showToast(e.message);
    } finally {
      hideSseReconnectOverlay();
      if (_reconnectCid === cid && !handingOffToQueue) _reconnectCid = null;
      if (state.abortController === ac && !handingOffToQueue) {
        state.abortController = null;
        setStreamingUi(false);
      }
    }
  }

  Object.assign(Agy, {
    stopStartupProgress,
    setStartupProgress,
    setLiveActivity,
    setGoldenBanner,
    handleGoldenPrefillEvent,
    runGoldenPrefillEnsure,
    updateLiveThoughtPeek,
    clearApprovalDock,
    stopApprovalHeartbeat,
    syncPendingApprovals,
    startApprovalHeartbeat,
    stopCompactionProgress,
    startCompactionProgress,
    showLoopBanner,
    hideLoopBanner,
    renotifyLoopNotice,
    setStreamingUi,
    syncFloatingPill,
    setDrawerMaximized,
    formatUnifiedDiffHtml,
    buildApprovalCardEl,
    showPendingApprovalInDock,
    markApprovalResolved,
    appendApprovalCard,
    buildQuestionCardEl,
    showPendingQuestionInDock,
    markQuestionResolved,
    patchLiveStepsCard,
    patchLiveSubagentsPanel,
    consumeSseResponse,
    reconnectLiveTurn,
    showSseReconnectOverlay,
    hideSseReconnectOverlay,
  });
})();
