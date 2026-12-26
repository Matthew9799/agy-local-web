/* Golden prefill banner, compaction progress, loop notices, streaming UI & approval/question dock */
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
    isSubagentTool,
    buildSubagentsProgressPanelHtml,
    buildStepsCardHtml,
    scrollToBottom,
    renderApprovalModePill,
    renderQueueBanner,
    refreshStatus,
    refreshLiveContext,
  } = Agy;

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
    const epoch = Agy.getSessionEpoch?.();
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
        const superseded = _goldenEnsurePromise !== p;
        const staleSession = epoch != null && Agy.getSessionEpoch?.() !== epoch;
        const ok = res && res.ok !== false && !res.error;
        if (showBanner && !superseded) {
          state.goldenPrefillBusy = false;
          syncSendDisabled();
          setGoldenBanner(null);
        }
        if (superseded || staleSession) return res || {};
        if (!ok) {
          const err = (res && (res.error || res.reason)) || "golden prefill unavailable";
          if (!opts.silent) showToast(`Golden prefill: ${err}`, 5000);
        } else if (!res.skipped && !opts.silent) {
          showToast(res.restored ? "Golden prefill restored — chats start instantly" : "Golden prefill baked — chats start instantly", 3500);
        }
        Agy.refreshGoldenPrefillPanel?.();
        return res || {};
      } catch (e) {
        const superseded = _goldenEnsurePromise !== p;
        if (showBanner && !superseded) {
          state.goldenPrefillBusy = false;
          syncSendDisabled();
          setGoldenBanner(null);
        }
        if (!superseded && !opts.silent && (epoch == null || Agy.getSessionEpoch?.() === epoch)) {
          showToast(`Golden prefill check failed: ${e.message}`, 4500);
        }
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
  const _recentlyResolvedApprovals = new Map();
  const _recentlyResolvedQuestions = new Map();
  const RESOLVED_TTL_MS = 30000;
  function _pruneResolved(map) {
    const cutoff = Date.now() - RESOLVED_TTL_MS;
    for (const [k, ts] of map) {
      if (ts < cutoff) map.delete(k);
    }
  }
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
        _pruneResolved(_recentlyResolvedApprovals);
        _pruneResolved(_recentlyResolvedQuestions);
        dock.querySelectorAll(".approval-card").forEach((el) => {
          if (!pendingIds.has(el.dataset.approvalId)) el.remove();
        });
        dock.querySelectorAll(".question-card").forEach((el) => {
          if (!questionIds.has(el.dataset.questionId)) el.remove();
        });
        for (const p of pendingList) {
          if (_recentlyResolvedApprovals.has(p.approval_id)) continue;
          if (!dock.querySelector(`[data-approval-id="${Agy.cssEscape(p.approval_id)}"]`)) {
            showPendingApprovalInDock(p);
            showToast(`Approval needed: ${p.name}`, 4500);
          }
        }
        for (const q of pendingQuestions) {
          if (_recentlyResolvedQuestions.has(q.question_id)) continue;
          if (!dock.querySelector(`[data-question-id="${Agy.cssEscape(q.question_id)}"]`)) {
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
    if (dock.querySelector(`[data-approval-id="${Agy.cssEscape(payload.approval_id)}"]`)) return;
    dock.appendChild(buildApprovalCardEl(payload));
    syncApprovalDockState(dock);
  }

  function markApprovalResolved(approvalId, _approved, _timeout = false) {
    if (!approvalId) return;
    _pruneResolved(_recentlyResolvedApprovals);
    _recentlyResolvedApprovals.set(approvalId, Date.now());
    const dock = $("approval-dock");
    if (dock) {
      dock.querySelector(`[data-approval-id="${Agy.cssEscape(approvalId)}"]`)?.remove();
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
    if (dock.querySelector(`[data-question-id="${Agy.cssEscape(payload.question_id)}"]`)) return;
    dock.appendChild(buildQuestionCardEl(payload));
    syncApprovalDockState(dock);
  }

  function markQuestionResolved(questionId) {
    if (!questionId) return;
    _pruneResolved(_recentlyResolvedQuestions);
    _recentlyResolvedQuestions.set(questionId, Date.now());
    const dock = $("approval-dock");
    if (dock) {
      dock.querySelector(`[data-question-id="${Agy.cssEscape(questionId)}"]`)?.remove();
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


  Object.assign(Agy, {
    setGoldenBanner,
    syncSendDisabled,
    handleGoldenPrefillEvent,
    runGoldenPrefillEnsure,
    isGoldenEnsureInFlight: () => Boolean(_goldenEnsurePromise),
    updateLiveThoughtPeek,
    clearApprovalDock,
    stopApprovalHeartbeat,
    syncPendingApprovals,
    startApprovalHeartbeat,
    stopCompactionProgress,
    startCompactionProgress,
    getCompactionMode: () => _compactionMode,
    showLoopBanner,
    hideLoopBanner,
    readLoopNotice,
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
  });
})();
