/* Antigravity Local Web UI — Application bootstrap & event wiring */
(() => {
  "use strict";
  const Agy = window.Agy;
  const {
    state,
    $,
    api,
    showToast,
    showLogin,
    showApp,
    openSidebar,
    closeSidebar,
    teardownApp,
    startAppPolls,
    refreshPushSubscriptionState,
    syncPushUiState,
    enableWebPush,
    disableWebPush,
    updateNotifyButton,
    registerPasskey,
    loginWithPasskey,
    refreshStatus,
    populatePersonas,
    renderTemplates,
    renderProfilesUi,
    activateProfile,
    applyConfigData,
    syncComposerModelChip,
    showModelSheetView,
    renderModelSheetList,
    setReasoningLevel,
    refreshLiveContext,
    addContextConversation,
    downloadActiveUpload,
    uploadAttachments,
    renderConversations,
    loadConversations,
    createNewConversation,
    getInitialConvId,
    clearActiveConversationState,
    saveBootCache,
    restoreBootCache,
    saveDraft,
    downloadViaFetch,
    selectConversation,
    syncActiveConvSettings,
    getSelectConvSeq,
    openParentConversation,
    settleActiveCancelledUi,
    closeDiffReviewModal,
    updateJumpButton,
    scrollToBottom,
    getProgrammaticScrollUntil,
    setUserScrolledUp,
    getLastSseByteMs,
    getActiveStreamReader,
    syncPendingApprovals,
    setDrawerMaximized,
    reconnectLiveTurn,
    hideSlashPopover,
    renderSlashPopover,
    sendPrompt,
    initPtyTerminal,
    selectDrawerTab,
    loadAutomationsHub,
    loadOpsPanel,
    loadDockerContainers,
    loadFiles,
    setFileEditMode,
    saveEditedFile,
    openFilePreview,
    loadGitDiff,
    stopLogStream,
    toggleLogStream,
    loadArtifacts,
    renderPalette,
    openPalette,
    closePalette,
    loadSubagentSettings,
    loadSubagentRuns,
    saveSubagentSettings,
    refreshOrchBoard,
    inspectSubagentRun,
    refreshSubagentsEnabled,
    getOrchRunsCache,
    getInspectedRunId,
    renderWorkflowList,
    openWorkflowModal,
    wfRow,
    launchWorkflow,
    workflowListAction,
    refreshWorkflowTemplates,
    templateBarAction,
    wfTemplateListAction,
    renderMcpList,
    renderMcpTable,
    loadMcpSettings,
    switchSettingsTab,
    applyConnectionTypeUI,
    collectConnectionPayload,
    runConnectionTest,
    saveConnectionSettings,
    openSecurityModal,
    updateSecurityBadges,
    loadSessions,
    loadAutoResumeSetting,
    loadSharedSkills,
  } = Agy;

  function wireEvents() {
    // ---- Audit F7: focus trap for aria-modal overlays ----
    // Tab cycles inside the topmost visible `.modal-overlay` instead of
    // leaking focus to the page behind it; Esc already closes the same set
    // via the global keydown handler below.
    const FOCUSABLE_SEL = 'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';
    document.addEventListener('keydown', (ev) => {
      if (ev.key !== 'Tab') return;
      const open = [...document.querySelectorAll('.modal-overlay')]
        .filter((el) => !el.classList.contains('hidden'))
        .sort((a, b) => (parseInt(getComputedStyle(a).zIndex, 10) || 0) - (parseInt(getComputedStyle(b).zIndex, 10) || 0));
      if (!open.length) return;
      const top = open[open.length - 1];
      const focusables = [...top.querySelectorAll(FOCUSABLE_SEL)]
        .filter((el) => el.offsetParent !== null);
      if (!focusables.length) return;
      const first = focusables[0];
      const last = focusables[focusables.length - 1];
      if (ev.shiftKey && (document.activeElement === first || !top.contains(document.activeElement))) {
        ev.preventDefault(); last.focus();
      } else if (!ev.shiftKey && (document.activeElement === last || !top.contains(document.activeElement))) {
        ev.preventDefault(); first.focus();
      }
    });
    // Track & restore focus when any .modal-overlay opens or closes (supports nested modals).
    const _modalFocusStack = [];
    if (typeof MutationObserver !== "undefined") {
      const modalObs = new MutationObserver((muts) => {
        for (const m of muts) {
          if (m.type !== "attributes" || m.attributeName !== "class") continue;
          const el = m.target;
          const isHidden = el.classList.contains("hidden");
          const wasHidden = (m.oldValue || "").split(/\s+/).includes("hidden");
          if (wasHidden && !isHidden) {
            if (document.activeElement && !el.contains(document.activeElement)) {
              _modalFocusStack.push(document.activeElement);
            }
            if (!el.contains(document.activeElement)) {
              const firstFocusable = [...el.querySelectorAll(FOCUSABLE_SEL)].find((n) => n.offsetParent !== null);
              if (firstFocusable && typeof firstFocusable.focus === "function") {
                try { firstFocusable.focus(); } catch {}
              }
            }
          } else if (!wasHidden && isHidden) {
            const anyOpen = [...document.querySelectorAll(".modal-overlay")].some((o) => !o.classList.contains("hidden"));
            const prev = _modalFocusStack.pop();
            if (!anyOpen) _modalFocusStack.length = 0;
            if (prev && prev.isConnected && typeof prev.focus === "function") {
              try { prev.focus(); } catch {}
            }
          }
        }
      });
      document.querySelectorAll(".modal-overlay").forEach((el) => {
        modalObs.observe(el, { attributes: true, attributeFilter: ["class"], attributeOldValue: true });
      });
    }
    // ---- Sidebar resize: drag the edge handle to set width, persisted per browser ----
    const SIDEBAR_W_KEY = "agy_sidebar_w";
    const SIDEBAR_W_MIN = 220;
    const applySidebarWidth = (px) => {
      const maxW = Math.min(560, Math.floor((window.innerWidth || 1280) * 0.45));
      const w = Math.max(SIDEBAR_W_MIN, Math.min(Math.max(SIDEBAR_W_MIN, maxW), Math.round(px)));
      document.documentElement.style.setProperty("--sidebar-w", `${w}px`);
      $("sidebar").classList.toggle("is-narrow", w < 260);
      return w;
    };
    try {
      const savedW = parseInt(localStorage.getItem(SIDEBAR_W_KEY) || "", 10);
      if (Number.isFinite(savedW) && savedW > 0) applySidebarWidth(savedW);
    } catch {}
    const resizer = $("sidebar-resizer");
    if (resizer) {
      let dragStartX = 0;
      let dragStartW = 0;
      let dragging = false;
      resizer.addEventListener("pointerdown", (ev) => {
        if (window.matchMedia("(max-width: 900px)").matches) return;
        ev.preventDefault();
        dragging = true;
        dragStartX = ev.clientX;
        dragStartW = $("sidebar").getBoundingClientRect().width;
        resizer.classList.add("dragging");
        document.body.classList.add("sidebar-resizing");
        resizer.setPointerCapture(ev.pointerId);
      });
      resizer.addEventListener("pointermove", (ev) => {
        if (!dragging) return;
        applySidebarWidth(dragStartW + (ev.clientX - dragStartX));
      });
      const endDrag = (ev) => {
        if (!dragging) return;
        dragging = false;
        resizer.classList.remove("dragging");
        document.body.classList.remove("sidebar-resizing");
        try { if (ev.pointerId != null) resizer.releasePointerCapture(ev.pointerId); } catch {}
        const cur = parseInt(document.documentElement.style.getPropertyValue("--sidebar-w"), 10) || 292;
        try { localStorage.setItem(SIDEBAR_W_KEY, String(cur)); } catch {}
      };
      resizer.addEventListener("pointerup", endDrag);
      resizer.addEventListener("pointercancel", endDrag);
      resizer.addEventListener("dblclick", () => {
        const w = applySidebarWidth(292);
        try { localStorage.setItem(SIDEBAR_W_KEY, String(w)); } catch {}
      });
    }

    document.addEventListener("keydown", (ev) => {
      if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === "k") {
        if (!state.user || $("app-view")?.classList.contains("hidden")) return;
        ev.preventDefault();
        if ($("cmd-palette").classList.contains("hidden")) openPalette();
        else closePalette();
      } else if (ev.key === "Escape") {
        const slashPop = $("slash-popover");
        if (slashPop && !slashPop.classList.contains("hidden")) { hideSlashPopover(); return; }
        const uvModal = $("upload-viewer-modal");
        if (uvModal && !uvModal.classList.contains("hidden")) { uvModal.classList.add("hidden"); return; }
        const diffModal = $("diff-review-modal");
        if (diffModal && !diffModal.classList.contains("hidden")) { closeDiffReviewModal(); return; }
        const palette = $("cmd-palette");
        if (palette && !palette.classList.contains("hidden")) { closePalette(); return; }
        const modelSheet = $("model-sheet-modal");
        if (modelSheet && !modelSheet.classList.contains("hidden")) { modelSheet.classList.add("hidden"); return; }
        const wfModal = $("workflow-modal");
        if (wfModal && !wfModal.classList.contains("hidden")) { wfModal.classList.add("hidden"); return; }
        const secModal = $("security-modal");
        if (secModal && !secModal.classList.contains("hidden")) { secModal.classList.add("hidden"); return; }
        const wfPop = $("workflow-list-pop");
        if (wfPop && !wfPop.classList.contains("hidden")) { wfPop.classList.add("hidden"); return; }
        const tplPop = $("templates-popover");
        if (tplPop && !tplPop.classList.contains("hidden")) { tplPop.classList.add("hidden"); return; }
      }
    });

    $("btn-cmd-palette").addEventListener("click", openPalette);
    $("cmd-palette").addEventListener("click", (ev) => { if (ev.target === $("cmd-palette")) closePalette(); });
    $("palette-input").addEventListener("input", (ev) => renderPalette(ev.target.value));
    $("palette-input").addEventListener("keydown", (ev) => {
      if (!state.paletteItems.length) return;
      if (ev.key === "ArrowDown") { ev.preventDefault(); state.paletteIdx = (state.paletteIdx + 1) % state.paletteItems.length; }
      else if (ev.key === "ArrowUp") { ev.preventDefault(); state.paletteIdx = (state.paletteIdx - 1 + state.paletteItems.length) % state.paletteItems.length; }
      else if (ev.key === "Enter") { ev.preventDefault(); const it = state.paletteItems[state.paletteIdx]; closePalette(); it?.run(); return; }
      else return;
      [...$("palette-list").children].forEach((el, i) => {
        const sel = i === state.paletteIdx;
        el.classList.toggle("selected", sel);
        el.setAttribute("aria-selected", sel ? "true" : "false");
      });
    });

    $("login-form").addEventListener("submit", async (ev) => {
      ev.preventDefault();
      $("login-error").classList.add("hidden");
      const username = $("login-user").value;
      const password = $("login-pass").value;
      const totpCode = $("login-totp").value.trim() || null;
      $("login-pass").value = "";
      try {
        const res = await api("/api/auth/login", {
          method: "POST",
          body: JSON.stringify({ username, password, totp_code: totpCode }),
        });
        state.user = res.username || username.trim() || "admin";
        state.role = res.role || "user";
        state.isRoot = Boolean(res.is_root);
        $("login-totp").value = "";
        $("login-totp-wrap").classList.add("hidden");
        await bootApp();
      } catch (e) {
        if (e.data && e.data.totp_required) { $("login-totp-wrap").classList.remove("hidden"); $("login-totp").focus(); }
        $("login-error").textContent = e.message;
        $("login-error").classList.remove("hidden");
      }
    });

    $("btn-toggle-register")?.addEventListener("click", () => {
      const regForm = $("register-form");
      const loginForm = $("login-form");
      const btn = $("btn-toggle-register");
      if (!regForm || !loginForm) return;
      const showReg = regForm.classList.contains("hidden");
      regForm.classList.toggle("hidden", !showReg);
      loginForm.classList.toggle("hidden", showReg);
      $("reg-error")?.classList.add("hidden");
      $("login-error")?.classList.add("hidden");
      if (btn) btn.textContent = showReg ? "Back to sign in" : "Create an account";
      if (showReg) $("reg-user")?.focus();
      else $("login-user")?.focus();
    });

    $("register-form")?.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      const errEl = $("reg-error");
      if (errEl) errEl.classList.add("hidden");
      const username = $("reg-user").value.trim();
      const displayName = $("reg-display").value.trim();
      const password = $("reg-pass").value;
      const confirmPw = $("reg-pass-confirm").value;
      if (password !== confirmPw) {
        if (errEl) { errEl.textContent = "Passwords do not match"; errEl.classList.remove("hidden"); }
        return;
      }
      $("reg-pass").value = "";
      $("reg-pass-confirm").value = "";
      try {
        const res = await api("/api/auth/register", {
          method: "POST",
          body: JSON.stringify({ username, display_name: displayName, password }),
        });
        state.user = res.username || username;
        state.role = res.role || "user";
        state.isRoot = Boolean(res.is_root);
        await bootApp();
      } catch (e) {
        if (errEl) { errEl.textContent = e.message || "Registration failed"; errEl.classList.remove("hidden"); }
      }
    });

    const msgBox = $("messages");
    let touchStartY = 0;
    msgBox.addEventListener("wheel", (ev) => {
      if (ev.deltaY < 0) {
        setUserScrolledUp(true);
        state.autoScroll = false;
        updateJumpButton();
      }
    }, { passive: true });
    msgBox.addEventListener("touchstart", (ev) => {
      if (ev.touches.length) touchStartY = ev.touches[0].clientY;
    }, { passive: true });
    msgBox.addEventListener("touchmove", (ev) => {
      if (ev.touches.length && ev.touches[0].clientY > touchStartY + 8) {
        setUserScrolledUp(true);
        state.autoScroll = false;
        updateJumpButton();
      }
    }, { passive: true });
    msgBox.addEventListener("toggle", (ev) => {
      const det = ev.target;
      if (det && det.tagName === "DETAILS" && (det.classList.contains("agy-activity") || det.classList.contains("tool-card"))) {
        if (det.dataset.agyAutoOpen) {
          delete det.dataset.agyAutoOpen;
          return;
        }
        if (det.open) {
          setUserScrolledUp(true);
          state.autoScroll = false;
          updateJumpButton();
        }
      }
    }, true);
    let _lastMsgScrollTop = msgBox.scrollTop;
    msgBox.addEventListener("scroll", () => {
      if (Date.now() < getProgrammaticScrollUntil()) {
        _lastMsgScrollTop = msgBox.scrollTop;
        return;
      }
      const top = msgBox.scrollTop;
      const gap = msgBox.scrollHeight - top - msgBox.clientHeight;
      if (gap <= 8) {
        setUserScrolledUp(false);
        state.autoScroll = true;
      } else if (top < _lastMsgScrollTop - 2) {
        setUserScrolledUp(true);
        state.autoScroll = false;
      }
      _lastMsgScrollTop = top;
      updateJumpButton();
    }, { passive: true });
    $("btn-jump-bottom").addEventListener("click", () => scrollToBottom(true));

    $("btn-passkey-login").addEventListener("click", loginWithPasskey);
    $("btn-passkey-register").addEventListener("click", registerPasskey);
    $("btn-download-backup").addEventListener("click", () => { downloadViaFetch("/api/backup/export", "agy-backup.zip"); });
    $("toggle-group-ws").checked = state.groupByWorkspace;
    $("toggle-group-ws").addEventListener("change", (ev) => {
      state.groupByWorkspace = ev.target.checked;
      localStorage.setItem("agy_group_ws", state.groupByWorkspace ? "1" : "0");
      renderConversations();
    });
    $("btn-refresh-ops").addEventListener("click", loadOpsPanel);
    $("btn-preview-edit").addEventListener("click", () => setFileEditMode(true));
    $("btn-preview-cancel").addEventListener("click", () => setFileEditMode(false));
    $("btn-preview-save").addEventListener("click", saveEditedFile);
    $("preview-editor").addEventListener("keydown", (ev) => {
      if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === "s") { ev.preventDefault(); saveEditedFile(); }
    });

    $("btn-logout").addEventListener("click", async () => {
      await api("/api/auth/logout", { method: "POST" }).catch(() => {});
      try { navigator.serviceWorker?.controller?.postMessage({ type: "PURGE_CACHE" }); } catch {}
      showLogin();
    });
    $("btn-open-sidebar").addEventListener("click", openSidebar);
    $("btn-close-sidebar").addEventListener("click", closeSidebar);
    $("drawer-backdrop").addEventListener("click", closeSidebar);
    $("btn-new-chat").addEventListener("click", createNewConversation);

    $("workspace-select").addEventListener("change", () => {
      const isCustom = $("workspace-select").value === "__custom__";
      $("workspace-custom").classList.toggle("hidden", !isCustom);
      if (!isCustom) syncActiveConvSettings();
    });
    $("workspace-custom").addEventListener("change", syncActiveConvSettings);
    $("backend-select").addEventListener("change", () => syncActiveConvSettings({ model: "auto" }));
    $("persona-select").addEventListener("change", syncActiveConvSettings);
    $("proxy-select").addEventListener("change", syncActiveConvSettings);
    $("toggle-lightweight").addEventListener("change", syncActiveConvSettings);
    // v5.5.0: enabling Auto-approve (allow_all_tools) requires explicit confirmation.
    $("toggle-allow-all").addEventListener("change", async (ev) => {
      const targetCid = state.activeConvId;
      const epoch = Agy.getSessionEpoch?.();
      if (ev.target.checked) {
        const ok = await Agy.confirmDialog("Enable Auto-approve? Tools and commands will run WITHOUT human approval. Continue?", { title: "Auto-approve", danger: true, okLabel: "Enable" });
        if (!ok || !state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch) || state.activeConvId !== targetCid) {
          ev.target.checked = false;
          return;
        }
      }
      syncActiveConvSettings();
    });
    $("toggle-outside-reads").addEventListener("change", syncActiveConvSettings);
    $("toggle-review-edits").addEventListener("change", syncActiveConvSettings);

    $("idle-unload-select").addEventListener("change", async () => {
      const mins = Number($("idle-unload-select").value);
      try {
        await api("/api/settings", { method: "PATCH", body: JSON.stringify({ idle_unload_minutes: mins }) });
        showToast(mins ? `Auto-unload set to ${mins} min` : "Auto-unload disabled");
      } catch (e) { showToast(e.message || "Failed to update auto-unload", 4500); }
    });

    // v5.9.0: llama.cpp slot-caching + mandatory-notes toggles.
    const llamaSlotsToggle = $("toggle-llama-slots");
    if (llamaSlotsToggle) {
      llamaSlotsToggle.addEventListener("change", async () => {
        const on = llamaSlotsToggle.checked;
        try {
          await api("/api/settings", { method: "PATCH", body: JSON.stringify({ llama_slot_caching: on }) });
          showToast(on ? "Slot caching enabled (golden prefill + conversation snapshots)" : "Slot caching disabled — engine will re-prefill prefixes");
        } catch (e) {
          llamaSlotsToggle.checked = !on;
          showToast(e.message, 4500);
        }
      });
    }
    const mandatoryNotesToggle = $("toggle-mandatory-notes");
    if (mandatoryNotesToggle) {
      mandatoryNotesToggle.addEventListener("change", async () => {
        const on = mandatoryNotesToggle.checked;
        try {
          await api("/api/settings", { method: "PATCH", body: JSON.stringify({ mandatory_notes_enabled: on }) });
          showToast(on
            ? "Mandatory notes injection ON — standing rules load into every prompt (larger cached prefix)"
            : "Mandatory notes injection OFF — smaller static prefix for low-spec devices; re-enable to restore rule injection");
          // v5.10.0: the static prefix changed — mark the golden slot stale so
          // the panel prompts a re-bake (the next message re-bakes automatically).
          Agy.refreshGoldenPrefillPanel?.();
        } catch (e) {
          mandatoryNotesToggle.checked = !on;
          showToast(e.message, 4500);
        }
      });
    }

    $("conv-search").addEventListener("input", () => {
      clearTimeout(state.searchTimer);
      state.searchTimer = setTimeout(() => loadConversations($("conv-search").value), 220);
    });

    $("btn-notify").addEventListener("click", async () => {
      if (state.notifyEnabled) await disableWebPush();
      else await enableWebPush();
    });
    $("btn-push-toggle")?.addEventListener("click", async () => {
      const active = await syncPushUiState();
      if (active || state.notifyEnabled) await disableWebPush();
      else await enableWebPush();
    });
    $("btn-push-test")?.addEventListener("click", async () => {
      try {
        const res = await api("/api/push/test", { method: "POST" });
        showToast(res.ok ? `Test push sent (${res.sent} device${res.sent > 1 ? "s" : ""})` : (res.error || "No active push subscriptions — click Enable Push first"), 4500);
      } catch (e) { showToast(e.message, 4500); }
    });

    $("btn-refresh-status").addEventListener("click", refreshStatus);

    $("btn-attach").addEventListener("click", () => $("file-upload-input").click());
    $("file-upload-input").addEventListener("change", (ev) => { if (ev.target.files?.length) uploadAttachments(ev.target.files); ev.target.value = ""; });
    const dropZone = $("chat-drop-zone");
    dropZone.addEventListener("dragover", (ev) => {
      ev.preventDefault();
      const types = Array.from(ev.dataTransfer?.types || []);
      if (types.includes("application/x-agy-conv")) {
        dropZone.classList.add("is-conv-drop-target");
      } else {
        dropZone.classList.add("drag-over");
      }
    });
    dropZone.addEventListener("dragleave", () => {
      dropZone.classList.remove("drag-over");
      dropZone.classList.remove("is-conv-drop-target");
    });
    dropZone.addEventListener("drop", (ev) => {
      ev.preventDefault();
      dropZone.classList.remove("drag-over");
      dropZone.classList.remove("is-conv-drop-target");
      const convPayload = typeof ev.dataTransfer?.getData === "function" ? ev.dataTransfer.getData("application/x-agy-conv") : "";
      if (convPayload) {
        try {
          addContextConversation(JSON.parse(convPayload));
        } catch {}
        return;
      }
      if (ev.dataTransfer?.files?.length) uploadAttachments(ev.dataTransfer.files);
    });

    $("btn-templates").addEventListener("click", async () => {
      const pop = $("templates-popover");
      const opening = pop.classList.contains("hidden");
      pop.classList.toggle("hidden");
      if (opening && state.user) {
        const epoch = Agy.getSessionEpoch?.();
        try {
          const data = await api("/api/templates");
          if (state.user && (epoch == null || Agy.getSessionEpoch?.() === epoch) && Array.isArray(data?.templates)) {
            state.templates = data.templates;
            renderTemplates();
          }
        } catch {}
      }
    });
    $("btn-add-template").addEventListener("click", async () => {
      const name = await Agy.promptText("Template name:");
      if (!name) return;
      const body = await Agy.promptText("Template prompt text:");
      if (!body) return;
      try {
        const res = await api("/api/templates", { method: "POST", body: JSON.stringify({ name, prompt: body }) });
        state.templates.push(res.template);
        renderTemplates();
      } catch (e) { showToast(e.message || "Failed to save template", 4500); }
    });

    $("btn-clear-queue").addEventListener("click", async () => {
      if (!state.activeConvId) return;
      try {
        await api(`/api/conversations/${encodeURIComponent(state.activeConvId)}/queue`, { method: "DELETE" });
        state.queue = [];
        Agy.renderQueueBanner();
      } catch (e) { showToast(e.message || "Failed to clear queue", 4500); }
    });

    $("btn-terminal").addEventListener("click", () => {
      $("tools-drawer").classList.toggle("hidden");
      if ($("tools-drawer").classList.contains("hidden")) { stopLogStream(); Agy.closePtyTerminal?.(); }
      else {
        const activeTab = document.querySelector(".tab-btn.active")?.dataset.tab || "terminal";
        selectDrawerTab(activeTab);
      }
    });
    $("btn-close-tools").addEventListener("click", () => {
      setDrawerMaximized(false);
      $("tools-drawer").classList.add("hidden");
      stopLogStream();
      Agy.closePtyTerminal?.();
    });
    $("btn-drawer-maximize")?.addEventListener("click", () => setDrawerMaximized(!state.drawerMaximized));
    $("btn-refresh-automations")?.addEventListener("click", loadAutomationsHub);
    $("btn-file-load-more")?.addEventListener("click", () => {
      if (state.previewChunk && state.previewChunk.hasMore) {
        openFilePreview(state.previewChunk.path, state.previewChunk.endLine + 1, true);
      }
    });
    $("btn-pill-return-chat")?.addEventListener("click", () => {
      setDrawerMaximized(false);
      $("prompt-input")?.focus();
    });
    $("btn-pill-stop")?.addEventListener("click", () => { cancelActiveTurn(); });
    (() => {
      const pill = $("floating-agent-pill");
      if (!pill) return;
      let dragging = false, startX = 0, startY = 0, origLeft = 0, origTop = 0;
      pill.addEventListener("pointerdown", (ev) => {
        if (ev.target.closest("button")) return;
        dragging = true;
        const rect = pill.getBoundingClientRect();
        startX = ev.clientX;
        startY = ev.clientY;
        origLeft = rect.left;
        origTop = rect.top;
        pill.setPointerCapture?.(ev.pointerId);
      });
      pill.addEventListener("pointermove", (ev) => {
        if (!dragging) return;
        const dx = ev.clientX - startX;
        const dy = ev.clientY - startY;
        const x = Math.max(8, Math.min(window.innerWidth - pill.offsetWidth - 8, origLeft + dx));
        const y = Math.max(8, Math.min(window.innerHeight - pill.offsetHeight - 8, origTop + dy));
        pill.style.left = `${x}px`;
        pill.style.top = `${y}px`;
        pill.style.right = "auto";
        pill.style.bottom = "auto";
      });
      pill.addEventListener("pointerup", () => { dragging = false; });
      pill.addEventListener("pointercancel", () => { dragging = false; });
    })();
    document.querySelectorAll(".tab-btn").forEach((b) => b.addEventListener("click", () => selectDrawerTab(b.dataset.tab)));
    const decodePtySeq = (s) =>
      String(s || "").replace(/\\x([0-9a-fA-F]{2})|\\u([0-9a-fA-F]{4})|\\t|\\r|\\n/g, (m, hx, ux) => {
        if (hx) return String.fromCharCode(parseInt(hx, 16));
        if (ux) return String.fromCharCode(parseInt(ux, 16));
        return m === "\\t" ? "\t" : m === "\\r" ? "\r" : "\n";
      });
    document.querySelectorAll(".pty-key").forEach((b) => b.addEventListener("click", () => {
      const seq = decodePtySeq(b.dataset.seq);
      if (state.ptyWs && state.ptyWs.readyState === WebSocket.OPEN) state.ptyWs.send(seq);
      state.ptyTerm?.focus();
    }));
    $("btn-pty-reconnect").addEventListener("click", () => initPtyTerminal(true));
    $("btn-refresh-docker").addEventListener("click", loadDockerContainers);
    $("btn-files-up").addEventListener("click", () => loadFiles($("files-path").dataset.parent || "/"));
    $("btn-preview-close").addEventListener("click", () => $("file-preview").classList.add("hidden"));
    $("btn-preview-ask").addEventListener("click", () => { if (state.previewPath) { $("prompt-input").value = `Inspect ${state.previewPath}`; $("prompt-input").focus(); } });
    $("btn-refresh-diff").addEventListener("click", loadGitDiff);
    $("btn-log-toggle").addEventListener("click", toggleLogStream);
    $("btn-refresh-artifacts").addEventListener("click", loadArtifacts);
    $("btn-artifact-close").addEventListener("click", () => $("artifact-viewer").classList.add("hidden"));
    $("btn-artifact-copy").addEventListener("click", async () => {
      if (!state.activeArtifact) return;
      const ok = await Agy.copyToClipboard(state.activeArtifact.content);
      showToast(ok ? "Artifact copied" : "Clipboard unavailable");
    });
    $("btn-artifact-dl").addEventListener("click", () => {
      if (!state.activeArtifact) return;
      const blob = new Blob([state.activeArtifact.content], { type: "text/markdown" });
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = `${state.activeArtifact.title.replace(/[^a-zA-Z0-9._-]+/g, "_")}.md`;
      a.click();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
    });

    $("btn-model-picker")?.addEventListener("click", () => {
      syncComposerModelChip();
      renderModelSheetList();
      showModelSheetView("model");
      $("model-sheet-modal")?.classList.remove("hidden");
      refreshLiveContext(true);
    });
    $("btn-close-model-sheet")?.addEventListener("click", () => $("model-sheet-modal")?.classList.add("hidden"));
    $("model-sheet-modal")?.addEventListener("click", (ev) => {
      if (ev.target === $("model-sheet-modal")) $("model-sheet-modal").classList.add("hidden");
    });
    $("btn-open-usage-view")?.addEventListener("click", () => {
      syncComposerModelChip();
      showModelSheetView("usage");
      refreshLiveContext(true);
    });
    $("btn-usage-back")?.addEventListener("click", () => showModelSheetView("model"));
    $("btn-usage-compact")?.addEventListener("click", () => {
      $("model-sheet-modal")?.classList.add("hidden");
      sendPrompt("/compact");
    });
    document.querySelectorAll(".reasoning-opt").forEach((b) => {
      b.addEventListener("click", () => setReasoningLevel(b.dataset.reasoning));
    });

    $("btn-close-upload-viewer")?.addEventListener("click", () => $("upload-viewer-modal")?.classList.add("hidden"));
    $("upload-viewer-modal")?.addEventListener("click", (ev) => {
      if (ev.target === $("upload-viewer-modal")) $("upload-viewer-modal").classList.add("hidden");
    });
    $("btn-uv-download")?.addEventListener("click", downloadActiveUpload);

    $("btn-security").addEventListener("click", () => { closeSidebar(); openSecurityModal("conn"); });
    $("btn-open-mcp-settings")?.addEventListener("click", () => { closeSidebar(); openSecurityModal("mcp"); });
    // v5.10.0: manual golden-prefill re-bake (sidebar panel under MCP Servers).
    $("btn-golden-regen")?.addEventListener("click", () => Agy.rebakeGoldenPrefill?.());
    function openMcpSettingsShortcut() {
      if (!state.user || $("app-view")?.classList.contains("hidden")) return;
      closeSidebar();
      openSecurityModal("mcp");
      const fold = document.querySelector(".sidebar-config-fold");
      if (fold && !fold.open) fold.open = true;
    }
    window.addEventListener("hashchange", () => { if (location.hash === "#mcp") openMcpSettingsShortcut(); });
    $("btn-close-security").addEventListener("click", () => $("security-modal").classList.add("hidden"));
    $("security-modal").addEventListener("click", (ev) => { if (ev.target === $("security-modal")) $("security-modal").classList.add("hidden"); });
    document.querySelectorAll(".settings-tab").forEach((btn) => {
      btn.addEventListener("click", () => {
        switchSettingsTab(btn.dataset.stab);
        if (btn.dataset.stab === "mcp") loadMcpSettings(false);
        if (btn.dataset.stab === "subagents") loadSubagentSettings();
        if (btn.dataset.stab === "general") {
          loadAutoResumeSetting();
          loadSharedSkills();
        }
      });
    });

    $("toggle-auto-resume")?.addEventListener("change", async (ev) => {
      const enabled = Boolean(ev.target.checked);
      try {
        await api("/api/settings/auto-resume", { method: "PATCH", body: JSON.stringify({ enabled }) });
        const badge = $("auto-resume-badge");
        if (badge) badge.textContent = enabled ? "On" : "Off";
        showToast(enabled ? "Auto Resume enabled" : "Auto Resume disabled");
      } catch (e) {
        ev.target.checked = !enabled;
        showToast(e.message);
      }
    });

    $("skill-form")?.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      const name = $("skill-name")?.value.trim() || "";
      if (!name) return;
      const description = $("skill-desc")?.value.trim() || "";
      const content = $("skill-content")?.value || "";
      try {
        await api("/api/skills", {
          method: "POST",
          body: JSON.stringify({ name, description, content, enabled: true }),
        });
        $("skill-name").value = "";
        $("skill-desc").value = "";
        $("skill-content").value = "";
        await loadSharedSkills();
        showToast(`Saved shared skill: ${name}`);
      } catch (e) { showToast(e.message); }
    });
    $("mcp-search")?.addEventListener("input", renderMcpTable);
    $("mcp-filter")?.addEventListener("change", renderMcpTable);
    $("btn-subagents-save")?.addEventListener("click", saveSubagentSettings);
    $("btn-subagents-refresh")?.addEventListener("click", loadSubagentRuns);
    $("btn-live-agents")?.addEventListener("click", () => {
      const runs = getOrchRunsCache();
      const runningRun = runs.find((r) => r.status === "running" || r.status === "queued") || runs[0];
      if (runningRun) inspectSubagentRun(runningRun.id);
      else { $("tools-drawer")?.classList.remove("hidden"); selectDrawerTab("subagents"); }
    });
    $("messages")?.addEventListener("click", async (ev) => {
      const stopSubBtn = ev.target.closest("[data-sub-stop]");
      if (stopSubBtn) {
        ev.preventDefault();
        ev.stopPropagation();
        const rid = stopSubBtn.dataset.subStop;
        if (rid) {
          try {
            await api(`/api/subagents/${encodeURIComponent(rid)}/cancel`, { method: "POST" });
            showToast("Subagent stopped");
            refreshOrchBoard();
          } catch (e) { showToast(`Stop failed: ${e.message}`); }
        }
        return;
      }
      const inspBtn = ev.target.closest("[data-sub-inspect]");
      if (inspBtn) {
        ev.preventDefault();
        ev.stopPropagation();
        const tid = inspBtn.dataset.subInspect;
        const match = getOrchRunsCache().find((r) => r.id === tid);
        if (match) { inspectSubagentRun(match.id); return; }
        for (const m of state.messages) {
          const t = (m.tools || []).find((x) => x.subagent_run_id === tid || x.id === tid);
          if (t) {
            inspectSubagentRun(t.subagent_run_id || t.id);
            return;
          }
        }
        inspectSubagentRun(tid);
        return;
      }
      const subLine = ev.target.closest(".agy-subagent-line[data-sub-line]");
      if (subLine && !ev.target.closest("button")) {
        ev.preventDefault();
        ev.stopPropagation();
        const rid = subLine.dataset.subLine;
        if (rid) inspectSubagentRun(rid);
        return;
      }
      const copyBtn = ev.target.closest("[data-sub-copy]");
      if (copyBtn) {
        ev.preventDefault();
        ev.stopPropagation();
        const tid = copyBtn.dataset.subCopy;
        for (const m of state.messages) {
          const t = (m.tools || []).find((x) => x.id === tid);
          if (t?.result) {
            const ok = await Agy.copyToClipboard(t.result);
            showToast(ok ? "Subagent report copied" : "Clipboard unavailable");
            return;
          }
        }
      }
    });
    $("btn-back-to-parent")?.addEventListener("click", openParentConversation);
    $("btn-sub-insp-open")?.addEventListener("click", () => {
      const rid = getInspectedRunId();
      const cur = Agy.getInspectedRun?.();
      const r = (cur && cur.id === rid ? cur : null) || getOrchRunsCache().find((x) => x.id === rid);
      if (r?.child_conversation_id) selectConversation(r.child_conversation_id, null, state.activeConvId);
    });
    $("btn-sub-insp-synth")?.addEventListener("click", async () => {
      const rid = getInspectedRunId();
      if (!rid) return;
      try { await api(`/api/subagents/${encodeURIComponent(rid)}/synthesize`, { method: "POST" }); showToast("↙ Inserted result into parent chat"); }
      catch (e) { showToast(`Insert failed: ${e.message}`); }
    });
    $("btn-sub-insp-retry")?.addEventListener("click", async () => {
      const rid = getInspectedRunId();
      if (!rid) return;
      try {
        const res = await api(`/api/subagents/${encodeURIComponent(rid)}/retry`, { method: "POST" });
        showToast("↻ Retrying subagent…");
        refreshOrchBoard();
        if (res?.run?.id) inspectSubagentRun(res.run.id);
      } catch (e) { showToast(`Retry failed: ${e.message}`); }
    });
    $("btn-sub-insp-cancel")?.addEventListener("click", async () => {
      const rid = getInspectedRunId();
      if (!rid) return;
      try { await api(`/api/subagents/${encodeURIComponent(rid)}/cancel`, { method: "POST" }); showToast("Subagent cancelled"); }
      catch (e) { showToast(`Cancel failed: ${e.message}`); }
      refreshOrchBoard();
    });
    $("sub-insp-steer-form")?.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      const rid = getInspectedRunId();
      if (!rid) return;
      const inp = $("sub-insp-steer-input");
      const text = (inp?.value || "").trim();
      if (!text) return;
      try {
        const res = await api(`/api/subagents/${encodeURIComponent(rid)}/steer`, { method: "POST", body: JSON.stringify({ text }) });
        inp.value = "";
        Agy.renderInspectorThread(res.messages || []);
        showToast("Steering instruction sent");
      } catch (e) { showToast(`Steer failed: ${e.message}`); }
    });
    $("btn-workflow-new")?.addEventListener("click", openWorkflowModal);
    $("btn-close-workflow")?.addEventListener("click", () => $("workflow-modal")?.classList.add("hidden"));
    $("btn-wf-cancel")?.addEventListener("click", () => $("workflow-modal")?.classList.add("hidden"));
    $("workflow-modal")?.addEventListener("click", (ev) => {
      if (ev.target === $("workflow-modal")) $("workflow-modal").classList.add("hidden");
    });
    $("btn-close-diff-review")?.addEventListener("click", closeDiffReviewModal);
    $("diff-review-modal")?.addEventListener("click", (ev) => {
      if (ev.target === $("diff-review-modal")) closeDiffReviewModal();
    });
    $("btn-diff-review-toggle-all")?.addEventListener("click", () => {
      const files = Array.from(document.querySelectorAll("#diff-review-body .dr-file"));
      if (!files.length) return;
      const anyExpanded = files.some((el) => !el.classList.contains("is-collapsed"));
      files.forEach((el) => el.classList.toggle("is-collapsed", anyExpanded));
    });
    $("btn-wf-add")?.addEventListener("click", () => wfRow());
    $("btn-wf-launch")?.addEventListener("click", launchWorkflow);
    $("btn-workflows")?.addEventListener("click", () => {
      const pop = $("workflow-list-pop");
      if (!pop) return;
      pop.classList.toggle("hidden");
      if (!pop.classList.contains("hidden")) { renderWorkflowList(); refreshWorkflowTemplates(); }
    });
    $("btn-wf-list-close")?.addEventListener("click", () => $("workflow-list-pop")?.classList.add("hidden"));
    $("wf-list-body")?.addEventListener("click", workflowListAction);
    $("wf-tpl-list")?.addEventListener("click", (ev) => { workflowListAction(ev); wfTemplateListAction(ev); });
    $("btn-wf-tpl-new")?.addEventListener("click", () => templateBarAction({ target: $("btn-wf-tpl-new") }));
    document.querySelector(".wf-tpl-bar")?.addEventListener("click", templateBarAction);
    $("btn-mcp-scan")?.addEventListener("click", () => loadMcpSettings(true));
    $("btn-mcp-add-toggle")?.addEventListener("click", () => $("mcp-add-panel")?.classList.toggle("hidden"));
    $("btn-mcp-add-close")?.addEventListener("click", () => $("mcp-add-panel")?.classList.add("hidden"));
    $("mcp-new-transport")?.addEventListener("change", (ev) => {
      const isHttp = ev.target.value === "http";
      $("mcp-new-stdio-fields")?.classList.toggle("hidden", isHttp);
      $("mcp-new-http-fields")?.classList.toggle("hidden", !isHttp);
    });
    $("mcp-add-form")?.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      const transport = $("mcp-new-transport").value;
      const body = {
        name: $("mcp-new-name").value.trim(),
        transport,
        command: transport === "stdio" ? $("mcp-new-cmd").value.trim() : "",
        args: transport === "stdio" ? $("mcp-new-args").value.trim().split(/\s+/).filter(Boolean) : [],
        url: transport === "http" ? $("mcp-new-url").value.trim() : "",
        description: $("mcp-new-desc").value.trim(),
        enabled: $("mcp-new-enabled").checked,
      };
      try {
        const res = await api("/api/mcp/servers", { method: "POST", body: JSON.stringify(body) });
        state.mcpCatalog = res.servers || [];
        renderMcpList();
        renderMcpTable();
        $("mcp-add-form").reset();
        $("mcp-new-stdio-fields")?.classList.remove("hidden");
        $("mcp-new-http-fields")?.classList.add("hidden");
        $("mcp-add-panel").classList.add("hidden");
        showToast(`Saved MCP server "${body.name}"`);
        Agy.refreshGoldenPrefillPanel?.();
      } catch (e) { showToast(e.message, 4500); }
    });
    $("btn-mcp-import-json")?.addEventListener("click", async () => {
      const txt = $("mcp-import-json").value.trim();
      if (!txt) return;
      try {
        const res = await api("/api/mcp/import-json", { method: "POST", body: JSON.stringify({ json_text: txt, auto_enable: true }) });
        state.mcpCatalog = res.servers || [];
        renderMcpList();
        renderMcpTable();
        $("mcp-import-json").value = "";
        $("mcp-add-panel").classList.add("hidden");
        showToast(`Imported ${res.imported_count} MCP server(s)`);
        Agy.refreshGoldenPrefillPanel?.();
      } catch (e) { showToast(e.message, 4500); }
    });
    $("btn-mcp-add-dir")?.addEventListener("click", async () => {
      const dir = $("mcp-scan-dir-input").value.trim();
      if (!dir) return;
      try {
        const next = [...new Set([...(state.mcpScanDirs || []), dir])];
        const res = await api("/api/mcp/scan-dirs", { method: "PUT", body: JSON.stringify({ dirs: next }) });
        state.mcpScanDirs = res.scan_dirs || [];
        $("mcp-scan-dir-input").value = "";
        await loadMcpSettings(true);
      } catch (e) { showToast(e.message || "Failed to add directory", 4500); }
    });
    $("conn-type").addEventListener("change", (ev) => applyConnectionTypeUI(ev.target.value, true));
    $("btn-conn-test").addEventListener("click", () => runConnectionTest(false));
    $("btn-conn-fetch").addEventListener("click", () => runConnectionTest(true));
    $("btn-conn-save").addEventListener("click", saveConnectionSettings);
    $("btn-conn-save-profile")?.addEventListener("click", async () => {
      const defName = $("conn-type").options[$("conn-type").selectedIndex]?.text.split("(")[0].trim() || "My LLM";
      const name = await Agy.promptText("Profile name (e.g. Desktop Strata, Local llama.cpp, OpenRouter):", defName);
      if (!name || !name.trim()) return;
      try {
        const payload = collectConnectionPayload();
        const res = await api("/api/settings/profiles", { method: "POST", body: JSON.stringify({ name: name.trim(), connection: payload }) });
        $("conn-api-key").value = "";
        state.profiles = res.profiles || [];
        renderProfilesUi();
        showToast(`Saved profile "${name.trim()}"`);
      } catch (e) { showToast(e.message, 4500); }
    });
    $("profile-switcher")?.addEventListener("change", async (ev) => {
      const pid = ev.target.value;
      ev.target.value = "";
      if (pid) await activateProfile(pid);
    });
    $("btn-save-gemini-key").addEventListener("click", async () => {
      const val = $("gemini-key-input").value.trim();
      if (!val && state.geminiConfigured && !(await Agy.confirmDialog("Clear stored Gemini API key?", { danger: true, okLabel: "Clear" }))) return;
      try {
        const res = await api("/api/settings", { method: "PATCH", body: JSON.stringify({ gemini_api_key: val }) });
        state.geminiConfigured = Boolean(res.gemini_configured);
        $("gemini-key-input").value = "";
        updateSecurityBadges();
        showToast(state.geminiConfigured ? "Gemini API key saved" : "Gemini API key cleared");
      } catch (e) { showToast(e.message || "Failed to update Gemini key", 4500); }
    });
    $("persona-form").addEventListener("submit", async (ev) => {
      ev.preventDefault();
      try {
        const res = await api("/api/personas", { method: "POST", body: JSON.stringify({ name: $("persona-name").value, instructions: $("persona-instr").value }) });
        state.personas.push(res.persona);
        populatePersonas();
        $("persona-name").value = ""; $("persona-instr").value = "";
        showToast(`Added persona "${res.persona.name}"`);
      } catch (e) { showToast(e.message || "Failed to add persona", 4500); }
    });
    $("btn-totp-setup").addEventListener("click", async () => {
      try {
        const data = await api("/api/security/totp/setup", { method: "POST" });
        const qrBox = $("totp-qr");
        qrBox.textContent = "";
        const img = document.createElement("img");
        img.alt = "2FA QR code";
        img.style.cssText = "max-width:200px; height:auto; display:block;";
        img.src = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(String(data.qr_svg || ""))}`;
        qrBox.appendChild(img);
        $("totp-secret-text").textContent = data.secret;
        $("totp-setup-box").classList.remove("hidden");
        $("totp-verify-input").focus();
      } catch (e) { showToast(e.message, 4000); }
    });
    $("btn-totp-confirm").addEventListener("click", async () => {
      const currentPassword = await (Agy.promptPassword ? Agy.promptPassword("Confirm your current password to enable 2FA:") : prompt("Confirm your current password to enable 2FA:"));
      if (!currentPassword) return;
      try {
        await api("/api/security/totp/enable", { method: "POST", body: JSON.stringify({ code: $("totp-verify-input").value.trim(), current_password: currentPassword }) });
        state.totpEnabled = true; updateSecurityBadges(); $("totp-setup-box").classList.add("hidden"); $("totp-verify-input").value = ""; showToast("2FA enabled!");
      } catch (e) { showToast(e.message, 4000); }
    });
    $("btn-totp-disable").addEventListener("click", async () => {
      try {
        await api("/api/security/totp/disable", { method: "POST", body: JSON.stringify({ current_password: $("totp-disable-pw").value, code: $("totp-disable-code").value.trim() }) });
        state.totpEnabled = false; $("totp-disable-pw").value = ""; $("totp-disable-code").value = ""; updateSecurityBadges(); showToast("2FA disabled");
      } catch (e) { showToast(e.message, 4000); }
    });
    $("pw-form").addEventListener("submit", async (ev) => {
      ev.preventDefault();
      try {
        await api("/api/security/password", { method: "POST", body: JSON.stringify({ current_password: $("pw-current").value, new_password: $("pw-new").value }) });
        $("pw-current").value = ""; $("pw-new").value = ""; showToast("Password updated!");
      } catch (e) { showToast(e.message, 4000); }
    });
    $("btn-revoke-others").addEventListener("click", async () => {
      try {
        const res = await api("/api/security/sessions/revoke-others", { method: "POST" });
        showToast(`Revoked ${res.revoked} other session(s)`);
        loadSessions();
      } catch (e) { showToast(e.message || "Failed to revoke sessions", 4500); }
    });

    $("toggle-allow-registration")?.addEventListener("change", async (ev) => {
      const enabled = Boolean(ev.target.checked);
      try {
        const res = await api("/api/admin/registration", {
          method: "PUT",
          body: JSON.stringify({ enabled }),
        });
        state.registrationEnabled = Boolean(res.registration_enabled);
        const badge = $("registration-status-badge");
        if (badge) {
          badge.textContent = state.registrationEnabled ? "Enabled" : "Disabled";
          badge.className = "badge " + (state.registrationEnabled ? "badge-green" : "");
        }
        showToast(state.registrationEnabled ? "Self-registration enabled" : "Self-registration disabled");
      } catch (e) {
        ev.target.checked = !enabled;
        showToast(e.message || "Failed to update registration setting", 4500);
      }
    });

    $("admin-user-form")?.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      try {
        const res = await api("/api/admin/users", {
          method: "POST",
          body: JSON.stringify({
            username: $("admin-new-username").value.trim(),
            display_name: $("admin-new-display").value.trim(),
            password: $("admin-new-password").value,
            role: $("admin-new-role").value,
          }),
        });
        $("admin-new-username").value = "";
        $("admin-new-display").value = "";
        $("admin-new-password").value = "";
        $("admin-new-role").value = "user";
        showToast(`Created user "${res.user.username}"`);
        await Agy.loadAdminUsers?.();
      } catch (e) { showToast(e.message || "Failed to create user", 4500); }
    });

    $("btn-admin-refresh-users")?.addEventListener("click", () => {
      Agy.loadAdminUsers?.();
      Agy.loadAdminDbStatus?.();
    });

    document.querySelectorAll(".chip").forEach((chip) => chip.addEventListener("click", () => sendPrompt(chip.dataset.prompt)));
    const input = $("prompt-input");
    input.addEventListener("paste", async (ev) => {
      const items = ev.clipboardData?.items;
      if (!items) return;
      const files = [];
      for (const it of items) {
        if (it.kind === "file") {
          const f = it.getAsFile();
          if (f) files.push(f);
        }
      }
      if (files.length) {
        ev.preventDefault();
        showToast(`Uploading ${files.length} pasted file${files.length > 1 ? "s" : ""}…`);
        await uploadAttachments(files);
      }
    });

    input.addEventListener("input", () => {
      input.style.height = "auto";
      input.style.height = Math.min(input.scrollHeight, 180) + "px";
      saveDraft(state.activeConvId, input.value);
      renderSlashPopover(input.value);
    });
    input.addEventListener("blur", () => setTimeout(hideSlashPopover, 120));
    input.addEventListener("keydown", (ev) => {
      if (state.slashMatches.length) {
        if (ev.key === "ArrowDown") {
          ev.preventDefault();
          state.slashIdx = (state.slashIdx + 1) % state.slashMatches.length;
          renderSlashPopover(input.value);
          return;
        }
        if (ev.key === "ArrowUp") {
          ev.preventDefault();
          state.slashIdx = (state.slashIdx - 1 + state.slashMatches.length) % state.slashMatches.length;
          renderSlashPopover(input.value);
          return;
        }
        if (ev.key === "Tab" || (ev.key === "Enter" && !ev.shiftKey)) {
          const picked = state.slashMatches[state.slashIdx];
          if (picked && input.value.trim() !== picked.cmd) {
            ev.preventDefault();
            input.value = picked.args ? `${picked.cmd} ` : picked.cmd;
            hideSlashPopover();
            if (!picked.args && ev.key === "Enter") $("composer").requestSubmit();
            return;
          }
        }
        if (ev.key === "Escape") { hideSlashPopover(); return; }
      }
      if (ev.key === "ArrowUp" && (!input.value || state.promptHistoryIdx >= 0) && input.selectionStart === 0) {
        const userPrompts = state.messages
          .filter((m) => m.role === "user" && m.content)
          .map((m) => String(m.content)
            .replace(/\n*\[Attached file:[^\]]*\]\n(`{3,})\n[\s\S]*?\n\1/g, "")
            .replace(/\n*\[Attached binary file:[^\]]*\]/g, "")
            .trim())
          .filter(Boolean);
        if (userPrompts.length) {
          ev.preventDefault();
          state.promptHistoryIdx = state.promptHistoryIdx < 0 ? userPrompts.length - 1 : Math.max(0, state.promptHistoryIdx - 1);
          input.value = userPrompts[state.promptHistoryIdx];
          input.style.height = "auto";
          input.style.height = Math.min(input.scrollHeight, 180) + "px";
          return;
        }
      }
      if (ev.key === "ArrowDown" && state.promptHistoryIdx >= 0) {
        const userPrompts = state.messages
          .filter((m) => m.role === "user" && m.content)
          .map((m) => String(m.content)
            .replace(/\n*\[Attached file:[^\]]*\]\n(`{3,})\n[\s\S]*?\n\1/g, "")
            .replace(/\n*\[Attached binary file:[^\]]*\]/g, "")
            .trim())
          .filter(Boolean);
        ev.preventDefault();
        state.promptHistoryIdx += 1;
        if (state.promptHistoryIdx >= userPrompts.length) {
          state.promptHistoryIdx = -1;
          input.value = "";
        } else {
          input.value = userPrompts[state.promptHistoryIdx];
        }
        input.style.height = "auto";
        input.style.height = Math.min(input.scrollHeight, 180) + "px";
        return;
      }
      if (ev.key === "Enter" && !ev.shiftKey && window.innerWidth > 900 && !ev.isComposing) { ev.preventDefault(); hideSlashPopover(); $("composer").requestSubmit(); }
    });
    let _sending = false;
    $("composer").addEventListener("submit", async (ev) => {
      ev.preventDefault();
      if (_sending && !state.streaming) return;
      const submitCid = state.activeConvId;
      const submitEpoch = Agy.getSessionEpoch?.();
      const text = input.value.trim();
      const prevDraft = input.value;
      _sending = true;
      input.value = ""; input.style.height = "auto";
      state.promptHistoryIdx = -1;
      saveDraft(submitCid, "");
      try {
        await sendPrompt(text);
      } catch (e) {
        if (!state.user || (submitEpoch != null && Agy.getSessionEpoch?.() !== submitEpoch)) return;
        if (state.activeConvId === submitCid && !input.value) {
          input.value = prevDraft;
          saveDraft(submitCid, prevDraft);
        } else if (submitCid) {
          saveDraft(submitCid, prevDraft);
        }
        showToast(e?.message || "Failed to send message", 4500);
      } finally {
        _sending = false;
      }
    });
    $("messages").addEventListener("toggle", async (ev) => {
      const det = ev.target;
      if (!det || !det.matches?.("details.tool-card[data-truncated='1']") || !det.open) return;
      const mid = det.dataset.msgId;
      const tid = det.dataset.toolId;
      if (!mid || !tid) return;
      det.dataset.truncated = "loading";
      try {
        const res = await api(`/api/messages/${encodeURIComponent(mid)}/tool/${encodeURIComponent(tid)}`);
        const pre = det.querySelector(".tool-result-pre");
        if (pre && res.tool?.result != null) {
          pre.textContent = res.tool.result;
          det.dataset.truncated = "0";
          const note = det.querySelector(".tool-body .muted.tiny, summary .muted.tiny");
          if (note) note.remove();
        }
      } catch {
        det.dataset.truncated = "1";
      }
    }, true);

    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "visible" && state.activeConvId) {
        refreshLiveContext(true);
        if (state.streaming) {
          syncPendingApprovals(state.activeConvId);
          const reader = getActiveStreamReader();
          const lastMs = getLastSseByteMs();
          // Audit F9: the server pings every 12s (conversations.rs), so a 6s
          // threshold cancels healthy idle streams on tab return. Use 20s
          // (above the ping interval and the 16s stale watchdog).
          if (reader && lastMs && Date.now() - lastMs > 20000) {
            try { reader.cancel(); } catch {}
          }
        } else {
          const visCid = state.activeConvId;
          api(`/api/conversations/${encodeURIComponent(visCid)}/approvals`).then((d) => {
            if (state.activeConvId === visCid && d && d.running && !state.streaming) reconnectLiveTurn(visCid);
          }).catch(() => {});
        }
      }
    });

    $("btn-stop").addEventListener("click", () => { cancelActiveTurn(); });
    window.addEventListener("beforeunload", () => {
      try { if (state.user) saveBootCache(); } catch {}
      teardownApp();
    });
  }

  async function cancelActiveTurn() {
    const cid = state.activeConvId;
    const ac = state.abortController;
    const wasActive = Boolean(state.streaming || ac);
    if (ac) {
      ac.abort();
      if (state.abortController === ac) state.abortController = null;
    }
    if (wasActive) {
      settleActiveCancelledUi();
      Agy.setStreamingUi?.(false);
    }
    let cancelOk = true;
    if (cid) {
      try {
        await api(`/api/conversations/${encodeURIComponent(cid)}/cancel`, { method: "POST" });
      } catch {
        cancelOk = false;
      }
      if (cancelOk && state.activeConvId === cid && !state.streaming) {
        state.turnGen += 1;
        refreshLiveContext(true);
      }
    }
    showToast(cancelOk ? "Generation cancelled" : "Failed to cancel on server — try stopping again", cancelOk ? 2500 : 4500);
  }

  async function bootApp() {
    showApp();
    updateNotifyButton();
    $("user-label").textContent = state.user || "admin";

    restoreBootCache();

    const epoch = Agy.getSessionEpoch?.();
    const bootSeq = getSelectConvSeq();
    const lastCid = getInitialConvId();
    const [cfgData, convsData, prefetchedConv] = await Promise.all([
      api("/api/config").catch(() => null),
      api("/api/conversations").catch(() => ({ conversations: [] })),
      lastCid ? api(`/api/conversations/${encodeURIComponent(lastCid)}?limit=25`).catch(() => null) : Promise.resolve(null),
      refreshSubagentsEnabled(),
    ]);
    if (!state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return;

    applyConfigData(cfgData);
    refreshWorkflowTemplates();

    state.conversations = convsData?.conversations || [];
    renderConversations();

    if (getSelectConvSeq() === bootSeq) {
      if (prefetchedConv?.conversation) {
        await selectConversation(prefetchedConv.conversation.id, prefetchedConv);
      } else if (lastCid && state.conversations.some((c) => c.id === lastCid)) {
        await selectConversation(lastCid);
      } else if (state.conversations.length > 0) {
        await selectConversation(state.conversations[0].id);
      } else {
        clearActiveConversationState();
      }
    }
    if (!state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return;

    if (cfgData?.needs_setup) {
      openSecurityModal("conn");
      showToast("Welcome! Configure your LLM endpoint to get started.", 5000);
    }

    refreshStatus();
    startAppPolls();
    refreshPushSubscriptionState();
    // v5.10.0: golden-prefill startup gate. For llama.cpp providers with the
    // blocking toggle ON, kick the bake/restore pre-flight immediately (the
    // banner + progress bar show while it runs) and keep the sidebar panel +
    // poller in sync so a stale prefix hash (MCP list / persona / notes edit)
    // surfaces as "Stale — re-bake" instead of silently re-prefilling.
    //
    // v5.10.4: only kick the boot-time pre-flight when the external llama-server
    // is actually reachable. With silent:true the banner is suppressed (the
    // streaming.js fix), but the ensure endpoint would still poll /slots for 90s
    // against a dead server. Gate on the status probe's server_slots field.
    Agy.refreshGoldenPrefillPanel?.();
    if (
      cfgData?.connection?.type === "llama_cpp" &&
      cfgData?.llama_slots?.enabled &&
      cfgData.llama_slots.golden_blocking &&
      cfgData.llama_slots.server_slots != null &&
      !cfgData.llama_slots.active_slot_conversation &&
      !cfgData.llama_slots.golden_ready_this_run
    ) {
      Agy.runGoldenPrefillEnsure?.({ silent: true });
    }
    if (state._llamaSlotsTimer) clearInterval(state._llamaSlotsTimer);
    state._llamaSlotsTimer = setInterval(() => {
      if (!state.user || state.streaming || document.visibilityState !== "visible") return;
      if ((state.connection?.type || "") !== "llama_cpp") return;
      api("/api/llama-slots/status")
        .then((ls) => {
          if (!state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return;
          state.llamaSlots = ls;
          Agy.refreshGoldenPrefillPanel?.();
        })
        .catch(() => {});
    }, 20000);
    if (location.hash === "#mcp") {
      closeSidebar();
      openSecurityModal("mcp");
      const fold = document.querySelector(".sidebar-config-fold");
      if (fold && !fold.open) fold.open = true;
    }
  }

  async function init() {
    wireEvents();
    try {
      const me = await api("/api/auth/me");
      state.user = me.username;
      state.role = me.role || "user";
      state.isRoot = Boolean(me.is_root);
      state.registrationEnabled = Boolean(me.registration_enabled);
      state.totpEnabled = Boolean(me.totp_enabled);
      state.geminiConfigured = Boolean(me.gemini_configured);
      await bootApp();
    } catch { showLogin(); }
  }

  Agy.cancelActiveTurn = cancelActiveTurn;
  Agy.bootApp = bootApp;
  init();
})();
