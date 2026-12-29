/* SSE stream consumption and live-turn reconnection */
(() => {
  "use strict";
  const Agy = window.Agy;
  const {
    state,
    $,
    api,
    escapeHtml,
    showToast,
    renderMarkdown,
    enhanceRenderedMarkdown,
    summarizeToolArgs,
    describeActivityTool,
    isSubagentTool,
    buildToolCardHtml,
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
    setGoldenBanner,
    syncSendDisabled,
    handleGoldenPrefillEvent,
    clearApprovalDock,
    stopApprovalHeartbeat,
    syncPendingApprovals,
    startApprovalHeartbeat,
    stopCompactionProgress,
    startCompactionProgress,
    showLoopBanner,
    hideLoopBanner,
    readLoopNotice,
    renotifyLoopNotice,
    updateLiveThoughtPeek,
    setStreamingUi,
    showPendingApprovalInDock,
    markApprovalResolved,
    appendApprovalCard,
    showPendingQuestionInDock,
    markQuestionResolved,
    patchLiveStepsCard,
    patchLiveSubagentsPanel,
  } = Agy;

  function stopStartupProgress() {}
  function setStartupProgress() {}
  function setLiveActivity() {}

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
        det.dataset.agyAutoOpen = "1";
        det.open = true;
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
        delete el.dataset.agyAutoOpen;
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

    const allocateClientToolId = (rawId) => {
      const base = String(rawId || "").trim() || "call";
      if (!asstMsg.tools.some((t) => t.id === base)) return base;
      let seq = asstMsg.tools.length + 1;
      while (asstMsg.tools.some((t) => t.id === `${base}__${seq}`)) seq += 1;
      return `${base}__${seq}`;
    };

    const findToolIdxForResult = (payload) => {
      const pid = payload.id ? String(payload.id) : "";
      for (let k = asstMsg.tools.length - 1; k >= 0; k--) {
        const t = asstMsg.tools[k];
        if (!t.status || t.status === "running") {
          if (pid ? (t.id === pid || t.raw_id === pid) : (!payload.name || t.name === payload.name)) {
            return k;
          }
        }
      }
      if (pid) {
        for (let k = asstMsg.tools.length - 1; k >= 0; k--) {
          const t = asstMsg.tools[k];
          if (t.id === pid || t.raw_id === pid) return k;
        }
      }
      return -1;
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
      const existing = wrap && wrap.querySelector(`details.tool-card[data-tool-id="${Agy.cssEscape(tool.id)}"]`);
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
                  if (lastMsg) {
                    const nextUsage = { ...lastMsg.usage };
                    delete nextUsage.prompt_tokens;
                    delete nextUsage.cache_n;
                    lastMsg.usage = nextUsage;
                  }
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
              if (Agy.getCompactionMode() !== "manual") stopCompactionProgress(true);
              const stillRunning = asstMsg.tools.find((t) => t.status === "running");
              if (!stillRunning) setLiveActivity("Thinking…");
              updateLiveThoughtPeek(asstMsg.thoughts);
            }
            scheduleThoughtRender();
          } else if (evName === "text") {
            if (isActiveConv()) {
              stopStartupProgress();
              if (Agy.getCompactionMode() !== "manual") stopCompactionProgress(true);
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
            if (payload.content && payload.content !== asstMsg.content) {
              const trimmed = payload.content.trimEnd();
              if (syncSeg) {
                syncSeg.text = trimmed;
                if (!trimmed && activeTextEl && activeTextEl.isConnected) {
                  activeTextEl.remove();
                  activeTextEl = null;
                  asstMsg.segments.splice(asstMsg.segments.indexOf(syncSeg), 1);
                } else if (trimmed && activeTextEl && activeTextEl.isConnected) {
                  activeTextEl.dataset.frozenCount = "0";
                  activeTextEl.innerHTML = "";
                  flushTextRender(false);
                }
              }
              asstMsg.content = trimmed;
            }
          } else if (evName === "tool_call") {
            // A tool call ends the current text burst (v5.17.0): the next
            // text delta starts a fresh burst that replaces the prior one.
            closeTextBurst();
            const isStepsTool = String(payload.name || "").toLowerCase() === "update_steps";
            const alreadyRunning = Boolean(
              payload.id &&
              asstMsg.tools.some((t) => (t.raw_id || t.id) === payload.id && (!t.status || t.status === "running"))
            );
            let toolEntry = null;
            if (!alreadyRunning) {
              const uiId = allocateClientToolId(payload.id);
              toolEntry = {
                ...payload,
                id: uiId,
                raw_id: payload.id || uiId,
                status: payload.status || "running",
              };
              asstMsg.tools.push(toolEntry);
              if (!isStepsTool) appendToolNode(toolEntry);
            }
            if (isSubagentTool(toolEntry || payload)) {
              const wrapEl = getLiveWrap();
              if (wrapEl) patchLiveSubagentsPanel(wrapEl, asstMsg.tools);
            }
            if (isActiveConv()) {
              stopStartupProgress();
              if (Agy.getCompactionMode() !== "manual") {
                stopCompactionProgress(false);
                $("compaction-banner")?.classList.add("hidden");
              }
              if (!isStepsTool) {
                const activeTool = toolEntry || payload;
                const argHint = summarizeToolArgs(activeTool.name, activeTool.args);
                const td = describeActivityTool({ ...activeTool, status: "running" });
                setLiveActivity([td.verb, td.target].filter(Boolean).join(" ").trim() || `Running ${activeTool.name}`, argHint);
              }
            }
          } else if (evName === "tool_result") {
            closeTextBurst();
            const isStepsTool = String(payload.name || "").toLowerCase() === "update_steps";
            const idx = findToolIdxForResult(payload);
            if (idx >= 0) {
              const keepId = asstMsg.tools[idx].id;
              const keepRawId = asstMsg.tools[idx].raw_id || payload.id || keepId;
              asstMsg.tools[idx] = { ...asstMsg.tools[idx], ...payload, id: keepId, raw_id: keepRawId };
              if (!isStepsTool) patchToolNode(asstMsg.tools[idx]);
            } else {
              const uiId = allocateClientToolId(payload.id);
              const toolEntry = { ...payload, id: uiId, raw_id: payload.id || uiId };
              asstMsg.tools.push(toolEntry);
              if (!isStepsTool) appendToolNode(toolEntry);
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
            const doneEpoch = Agy.getSessionEpoch?.();
            setTimeout(() => {
              if (!state.user || (doneEpoch != null && Agy.getSessionEpoch?.() !== doneEpoch)) return;
              loadConversations($("conv-search")?.value || "").catch(() => {});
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
            // Append error text without replacing any prior streamed partial burst.
            const tl = getTimeline();
            activeTextEl = null;
            asstMsg.segments.push({ type: "text", text: errDelta });
            if (tl) {
              const errEl = document.createElement("div");
              errEl.className = "md-body";
              errEl.innerHTML = renderMarkdown(errDelta);
              tl.appendChild(errEl);
            }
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
      if (state.goldenPrefillBusy && !Agy.isGoldenEnsureInFlight()) {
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
            await new Promise((r) => setTimeout(r, Math.min(5000, 500 * nextDepth)));
            if (state.activeConvId === cid && !ac.signal.aborted) {
              handingOffToQueue = true;
              if (_reconnectCid === cid) _reconnectCid = null;
              reconnectLiveTurn(cid);
            }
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
    consumeSseResponse,
    reconnectLiveTurn,
    showSseReconnectOverlay,
    hideSseReconnectOverlay,
  });
})();
