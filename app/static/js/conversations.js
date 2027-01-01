/* Conversations list, sidebar status, workspace selection, boot cache & selection */
(() => {
  "use strict";
  const Agy = window.Agy;
  const { state, $, api, iconSvg, escapeHtml, formatCompactAge, showToast } = Agy;

  function renderApprovalModePill(mode, opts = {}) {
    const pill = $("approval-mode-pill");
    if (!pill) return;
    const m = (mode || "").toLowerCase();
    const isYolo = m === "yolo" || m === "auto";
    pill.textContent = isYolo ? "Auto" : "Review";
    pill.classList.toggle("auto", isYolo);
    pill.classList.toggle("review", !isYolo);
    const allow = opts.allow_all_tools;
    const review = opts.review_file_edits;
    let title = isYolo
      ? "Agent approval: Auto — tools run without human confirmation"
      : "Agent approval: Review — file edits and commands require Allow/Deny";
    if (allow === true && review === true) {
      title = "Agent approval: Auto for commands, Review for file edits";
    } else if (allow === true) {
      title = "Agent approval: Auto — tools run without human confirmation";
    }
    pill.title = title;
  }

  function renderQueueBanner() {
    const banner = $("queue-banner");
    if (!state.queue.length) { banner.classList.add("hidden"); return; }
    $("queue-banner-text").textContent = `Steering queued (${state.queue.length}) — redirecting after current step: "${state.queue[0].slice(0, 60)}"`;
    banner.classList.remove("hidden");
  }

  function applyProviderChrome(ptype, label) {
    const isStrata = ptype === "strata";
    const isLocal = ["strata", "llama_cpp", "ollama", "lm_studio", "vllm"].includes(ptype);
    const shortLabels = {
      llama_cpp: "llama.cpp",
      ollama: "Ollama",
      lm_studio: "LM Studio",
      vllm: "vLLM",
      openai_compat: "OpenAI-API",
      strata: "Strata",
      gemini: "Gemini",
    };
    const badge = $("provider-badge");
    if (badge) badge.textContent = shortLabels[ptype] || label || "LLM";
    const primaryOpt = $("backend-select")?.querySelector('option[value="primary"]');
    if (primaryOpt) primaryOpt.textContent = `${shortLabels[ptype] || "Primary"} (Active)`;
    $("proxy-select-wrap")?.classList.toggle("hidden", !isStrata);
    $("idle-unload-wrap")?.classList.toggle("hidden", !isLocal);
    $("strata-controls-row")?.classList.toggle("hidden", !isStrata && !isLocal);
  }

  let _statusSeq = 0;
  async function refreshStatus(opts = {}) {
    const mySeq = ++_statusSeq;
    const epoch = Agy.getSessionEpoch?.();
    try {
      // If the last observed state was not fully online (yellow standby or red
      // offline), bypass the backend's short status cache so recovery shows on
      // the very next poll instead of lingering until the cache TTL expires.
      const prevOnline = $("status-dot")?.classList.contains("online");
      const params = new URLSearchParams();
      if (opts.force || !prevOnline) params.set("force", "1");
      const activeConv = state.conversations.find((c) => c.id === state.activeConvId);
      const activeBackend = activeConv?.backend || $("backend-select")?.value || "primary";
      if (activeBackend === "gemini") params.set("backend", "gemini");
      const convModel = activeConv?.model && activeConv.model !== "auto" ? activeConv.model : "";
      if (convModel) params.set("model", convModel);
      const qs = params.toString() ? `?${params.toString()}` : "";
      const st = await api(`/api/status${qs}`);
      if (mySeq !== _statusSeq || !state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return null;
      state.geminiConfigured = Boolean(st.gemini_configured);
      if (st.model) state.liveModelName = String(st.model);
      if (Array.isArray(st.models) && st.models.length) {
        state.availableModels = st.models.map((x) => String(x)).filter(Boolean);
      } else if (st.model) {
        state.availableModels = [String(st.model)];
      }
      if (st.compaction_token_threshold) {
        state.compactionThreshold = Number(st.compaction_token_threshold);
      }
      // Live and DB-restored (reasoning_caps_source === "db") levels are
      // authoritative; only an empty live response clears the list. A
      // heuristic fallback must never clobber stored caps.
      if (Array.isArray(st.reasoning_levels) && st.reasoning_levels.length) {
        state.reasoningLevels = st.reasoning_levels.map((x) => String(x).toLowerCase());
      } else if (st.reasoning_caps_source === "db") {
        // DB restore reported no levels (stored snapshot was empty): keep
        // the previous list so the UI does not flash the generic default.
      } else {
        state.reasoningLevels = [];
      }
      state.reasoningCapsSource = st.reasoning_caps_source || "live";
      if (st.default_reasoning_level) {
        state.defaultReasoningLevel = String(st.default_reasoning_level).toLowerCase();
      } else if (st.reasoning_caps_source !== "db") {
        state.defaultReasoningLevel = "";
      }
      state.contextNative = Number(st.context_native) || 0;
      state.loadedModels = Array.isArray(st.loaded_models) ? st.loaded_models.map(String) : [];
      state.engineCapabilities = (st.capabilities && typeof st.capabilities === "object") ? st.capabilities : {};
      state.supportsLoad = Boolean(st.supports_load);
      state.supportsUnload = Boolean(st.supports_unload);
      state.supportsWol = Boolean(st.supports_wol);
      state.engineSleeping = Boolean(st.sleeping);
      state.engineLoading = Boolean(st.loading);
      const ptype = st.provider_type || "strata";
      const plabel = st.provider_label || st.engine || "LLM";
      applyProviderChrome(ptype, plabel);
      Agy.syncComposerModelChip();
      Agy.renderModelSheetList?.();

      const dot = $("status-dot");
      const dotCls = "status-dot " + (st.desktop_reachable ? (st.loaded ? "online" : "standby") : "offline");
      dot.className = dotCls;
      const sideDot = $("sidebar-status-dot");
      if (sideDot) sideDot.className = dotCls;
      if (st.desktop_reachable) {
        const stateLbl = st.loading ? "Loading…" : st.sleeping ? "Sleeping" : st.loaded ? (ptype === "strata" ? "Loaded" : "Ready") : "Standby";
        const ctxTxt = st.context_native ? ` · ${Math.round(st.context_native / 1024)}k ctx` : "";
        const vramTxt = st.vram_used_mib ? ` · ${Math.round(st.vram_used_mib)} MiB VRAM` : "";
        const kvTxt = st.kv_cache_usage_pct != null ? ` · ${st.kv_cache_usage_pct}% KV` : "";
        if (ptype === "strata") {
          $("status-primary").textContent = `${st.model || "Strata"} · ${stateLbl}`;
          const gpu = st.gpu ? `${st.gpu.name} (${Math.round(st.gpu.used_mib)}/${Math.round(st.gpu.total_mib)} MiB · ${Math.round(st.gpu.temp_c)}°C)` : `${st.host}:${st.port}`;
          $("status-secondary").textContent = `Strata ${st.engine || ""} · ${gpu}${ctxTxt}`;
        } else {
          $("status-primary").textContent = `${st.model || plabel} · ${stateLbl}`;
          const modeTxt = st.engine_mode && st.engine_mode !== "unknown" ? ` (${st.engine_mode})` : "";
          $("status-secondary").textContent = `${plabel}${modeTxt} · ${st.host || st.base_url || ""}${ctxTxt}${vramTxt}${kvTxt}`;
        }
        if (state.contextNative > 0) {
          if ($("context-label")?.textContent?.startsWith("0 / ")) {
            $("context-label").textContent = `0 / ${Math.round(state.contextNative / 1024)}k (0%)`;
          }
          Agy.renderContextPill?.({
            prompt_tokens: 0,
            context_native: st.context_native,
            kv_cache_usage_pct: st.kv_cache_usage_pct,
            vram_used_mib: st.vram_used_mib,
            source: "none",
          });
        }
      } else {
        $("status-primary").textContent = st.auth_error ? `${plabel} Auth Error` : `${plabel} Offline`;
        if (st.auth_error && st.error) {
          $("status-secondary").textContent = String(st.error);
        } else {
          $("status-secondary").textContent = ptype === "strata"
            ? `${st.host}:${st.port} · Click Wake or open Settings`
            : `${st.base_url || st.host || "Unconfigured"} · Open Settings to configure`;
        }
      }
      return st;
    } catch (e) {
      if (mySeq !== _statusSeq || !state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return null;
      $("status-dot").className = "status-dot offline";
      const sideDotErr = $("sidebar-status-dot");
      if (sideDotErr) sideDotErr.className = "status-dot offline";
      $("status-primary").textContent = "Status unavailable";
      $("status-secondary").textContent = e.message;
      return null;
    }
  }

  function getSelectedWorkspace() {
    const fallback = state.defaultWorkspace || state.workspaces[0] || "/workspace";
    const val = $("workspace-select").value;
    return val === "__custom__" ? ($("workspace-custom").value.trim() || fallback) : (val || fallback);
  }

  function setSelectedWorkspace(ws) {
    const sel = $("workspace-select");
    if (state.workspaces.includes(ws)) { sel.value = ws; $("workspace-custom").classList.add("hidden"); }
    else { sel.value = "__custom__"; $("workspace-custom").value = ws; $("workspace-custom").classList.remove("hidden"); }
    $("active-workspace-pill").textContent = ws;
    state.filesPath = ws;
  }

  function syncTopbarTitle() {
    const el = $("topbar-conv-title");
    if (!el) return;
    const active = state.conversations.find((c) => c.id === state.activeConvId);
    el.textContent = (active && active.title) ? active.title : "New conversation";
  }

  const _metaFlashCids = new Map();
  function markConvMetaUpdated(cid) {
    if (!cid) return;
    const expiry = Date.now() + 1400;
    _metaFlashCids.set(cid, expiry);
    setTimeout(() => {
      if (_metaFlashCids.get(cid) === expiry) {
        _metaFlashCids.delete(cid);
        const row = document.querySelector(`.conv-item[data-conv-id="${Agy.cssEscape(cid)}"]`);
        if (row) row.classList.remove("is-meta-updated");
      }
    }, 1450);
  }

  function renderConvRow(c) {
    const item = document.createElement("div");
    const isActive = c.id === state.activeConvId;
    const isMetaUpdated = (_metaFlashCids.get(c.id) || 0) > Date.now();
    item.dataset.convId = c.id;
    item.setAttribute("role", "button");
    item.setAttribute("tabindex", "0");
    item.className = "conv-item" + (isActive ? " active" : "") + (c.running ? " is-running" : "") + (isMetaUpdated ? " is-meta-updated" : "");
    const age = formatCompactAge(c.updated_at || c.created_at);
    const rightMeta = c.running
      ? `<span class="conv-blue-dot" title="Running"></span>`
      : `<span class="conv-age">${escapeHtml(age)}</span>`;
    item.innerHTML = `
      <div class="conv-info">
        <div class="conv-title" title="${escapeHtml(c.title)}">${c.pinned ? `<span class="conv-pin-ico">${iconSvg("pin", "agy-ic-xs")}</span>` : ""}${escapeHtml(c.title)}</div>
      </div>
      <div class="conv-right">${rightMeta}</div>
      <div class="conv-actions">
        <button type="button" class="conv-act-btn pin" title="${c.pinned ? "Unpin" : "Pin"}" aria-label="${c.pinned ? "Unpin conversation" : "Pin conversation"}">${iconSvg("pin", "agy-ic-xs")}</button>
        <button type="button" class="conv-act-btn ren" title="Rename" aria-label="Rename conversation">${iconSvg("pencil", "agy-ic-xs")}</button>
        <button type="button" class="conv-act-btn exp" title="Export Markdown" aria-label="Export conversation as Markdown">⤓</button>
        <button type="button" class="conv-act-btn del" title="Delete" aria-label="Delete conversation">✕</button>
      </div>
    `;
    item.draggable = true;
    item.addEventListener("dragstart", (ev) => {
      if (!ev.dataTransfer) return;
      item.classList.add("is-dragging");
      ev.dataTransfer.effectAllowed = "copy";
      ev.dataTransfer.setData("application/x-agy-conv", JSON.stringify({ id: c.id, title: c.title || "Untitled" }));
      ev.dataTransfer.setData("text/plain", c.title || c.id);
    });
    item.addEventListener("dragend", () => {
      item.classList.remove("is-dragging");
      $("chat-drop-zone")?.classList.remove("is-conv-drop-target");
    });
    item.addEventListener("click", (ev) => {
      if (ev.target.closest(".conv-actions")) return;
      selectConversation(c.id);
      Agy.closeSidebar();
    });
    item.addEventListener("keydown", (ev) => {
      if (ev.target !== item) return;
      if (ev.key === "Enter" || ev.key === " ") {
        ev.preventDefault();
        selectConversation(c.id);
        Agy.closeSidebar();
      }
    });
    item.querySelector(".pin").addEventListener("click", async (ev) => {
      ev.stopPropagation();
      const next = !c.pinned;
      try {
        await Agy.typedApi("PatchConversationReq", `/api/conversations/${encodeURIComponent(c.id)}`, { pinned: next }, { method: "PATCH" });
        c.pinned = next;
        await loadConversations($("conv-search").value);
      } catch (e) { showToast(e.message || "Failed to pin conversation", 4000); }
    });
    item.querySelector(".ren").addEventListener("click", async (ev) => {
      ev.stopPropagation();
      const name = await Agy.promptText("Rename conversation:", c.title);
      if (name && name.trim()) {
        try {
          await Agy.typedApi("PatchConversationReq", `/api/conversations/${encodeURIComponent(c.id)}`, { title: name.trim() }, { method: "PATCH" });
          c.title = name.trim();
          renderConversations();
        } catch (e) { showToast(e.message || "Failed to rename conversation", 4000); }
      }
    });
    item.querySelector(".exp").addEventListener("click", (ev) => {
      ev.stopPropagation();
      downloadViaFetch(`/api/conversations/${encodeURIComponent(c.id)}/export`, `${(c.title || c.id).replace(/[^a-z0-9_-]+/gi, "_")}.md`, c.id);
    });
    const delBtn = item.querySelector(".del");
    delBtn.addEventListener("click", async (ev) => {
      ev.stopPropagation();
      if (!(await Agy.confirmDialog(`Delete conversation "${c.title || c.id}"?`, { danger: true, okLabel: "Delete" }))) return;
      delBtn.disabled = true;
      try {
        await api(`/api/conversations/${encodeURIComponent(c.id)}`, { method: "DELETE" });
        try { localStorage.removeItem(`agy_draft_${c.id}`); } catch {}
        state.conversations = state.conversations.filter((x) => x.id !== c.id);
        if (state.activeConvId === c.id) {
          state.activeConvId = state.conversations[0]?.id || null;
          if (state.activeConvId) await selectConversation(state.activeConvId);
          else clearActiveConversationState();
        } else {
          saveBootCache();
        }
        renderConversations();
      } catch (e) {
        delBtn.disabled = false;
        showToast(e.message || "Failed to delete conversation", 4000);
      }
    });
    return item;
  }

  function renderConversations() {
    syncTopbarTitle();
    Agy.syncComposerModelChip();
    const list = $("conv-list");
    list.innerHTML = "";
    if (!state.groupByWorkspace) {
      for (const c of state.conversations) list.appendChild(renderConvRow(c));
      return;
    }
    const pinned = state.conversations.filter((c) => c.pinned);
    const unpinned = state.conversations.filter((c) => !c.pinned);
    if (pinned.length) {
      const h = document.createElement("div");
      h.className = "ws-group-header";
      h.innerHTML = `${iconSvg("pin", "agy-ic-xs")} Pinned`;
      list.appendChild(h);
      pinned.forEach((c) => list.appendChild(renderConvRow(c)));
    }
    const groups = new Map();
    for (const c of unpinned) {
      const ws = c.workspace || state.defaultWorkspace || "/workspace";
      if (!groups.has(ws)) groups.set(ws, []);
      groups.get(ws).push(c);
    }
    for (const [ws, items] of groups.entries()) {
      const h = document.createElement("div");
      h.className = "ws-group-header truncate";
      h.innerHTML = `${iconSvg("folder", "agy-ic-xs")} ${escapeHtml(ws)}`;
      list.appendChild(h);
      items.forEach((c) => list.appendChild(renderConvRow(c)));
    }
  }

  let _loadConvsSeq = 0;
  async function loadConversations(q = "") {
    const epoch = Agy.getSessionEpoch?.();
    const mySeq = ++_loadConvsSeq;
    const data = await api(q ? `/api/conversations?q=${encodeURIComponent(q)}` : "/api/conversations");
    if (!state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch) || mySeq !== _loadConvsSeq) return;
    state.conversations = data.conversations || [];
    renderConversations();
    if (!q && !state.activeConvId && state.conversations.length > 0) {
      await selectConversation(state.conversations[0].id);
    }
  }

  async function createNewConversation() {
    const epoch = Agy.getSessionEpoch?.();
    const mySeq = ++_selectConvSeq;
    if (state.abortController) { state.abortController.abort(); state.abortController = null; }
    Agy.setStreamingUi?.(false);
    const dock = $("approval-dock");
    if (dock) { dock.innerHTML = ""; dock.classList.add("hidden"); }
    _activeParentConvId = null;
    $("child-parent-banner")?.classList.add("hidden");
    const pendingModel = state.pendingModel || undefined;
    state.pendingModel = null;
    const data = await Agy.typedApi("CreateConversationReq", "/api/conversations", {
      workspace: getSelectedWorkspace(),
      backend: $("backend-select").value,
      ...(pendingModel ? { model: pendingModel } : {}),
      proxy_mode: $("proxy-select").value,
      persona_id: $("persona-select").value || "default",
      lightweight: $("toggle-lightweight").checked,
      allow_all_tools: $("toggle-allow-all").checked,
      allow_outside_reads: $("toggle-outside-reads").checked,
      review_file_edits: $("toggle-review-edits").checked,
      mcp_servers: state.selectedMcp,
    }, { method: "POST" });
    if (!state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch) || mySeq !== _selectConvSeq) return;
    const conv = data.conversation;
    state.conversations.unshift(conv);
    state.activeConvId = conv.id;
    persistActiveConvId(conv.id);
    Agy.resetContextPillState(conv.id);
    state.messages = [];
    state.queue = [];
    state.artifacts = [];
    state.attachments = [];
    state.contextConversations = [];
    Agy.renderAttachments?.();
    const inpNew = $("prompt-input");
    if (inpNew) { inpNew.value = ""; inpNew.style.height = "auto"; }
    state.hasMoreMessages = false;
    state.oldestMsgId = null;
    state.totalMessages = 0;
    state.promptHistoryIdx = -1;
    renderConversations();
    Agy.renderMessages();
    renderQueueBanner();
    $("active-workspace-pill").textContent = conv.workspace;
    Agy.syncComposerModelChip?.();
    Agy.updateContextPillFromMessages();
    saveBootCache();
    Agy.refreshLiveContext(true);
    Agy.closeSidebar();
    $("prompt-input").focus();
    return conv;
  }

  const VALID_CID_RE = /^[a-zA-Z0-9_-]{1,128}$/;
  function getInitialConvId() {
    try {
      const qs = new URLSearchParams(window.location.search || "");
      const fromUrl = (qs.get("cid") || "").trim();
      if (fromUrl && VALID_CID_RE.test(fromUrl)) return fromUrl;
    } catch {}
    try {
      const fromTab = (sessionStorage.getItem("agy_tab_cid") || "").trim();
      if (fromTab && VALID_CID_RE.test(fromTab)) return fromTab;
    } catch {}
    try {
      const fromLocal = (localStorage.getItem("agy_last_cid") || "").trim();
      if (fromLocal && VALID_CID_RE.test(fromLocal)) return fromLocal;
      return "";
    } catch { return ""; }
  }

  function persistActiveConvId(cid) {
    if (!cid) return;
    try { sessionStorage.setItem("agy_tab_cid", cid); } catch {}
    try { localStorage.setItem("agy_last_cid", cid); } catch {}
    try {
      if (window.location && /^https?:$/.test(window.location.protocol) && window.history?.replaceState) {
        const u = new URL(window.location.href);
        if (u.searchParams.get("cid") !== cid) {
          u.searchParams.set("cid", cid);
          window.history.replaceState(null, "", u.pathname + u.search + u.hash);
        }
      }
    } catch {}
  }

  function clearActiveConversationState() {
    if (state.abortController) { state.abortController.abort(); state.abortController = null; }
    Agy.setStreamingUi?.(false);
    state.activeConvId = null;
    state.messages = [];
    state.queue = [];
    state.artifacts = [];
    state.hasMoreMessages = false;
    state.oldestMsgId = null;
    state.totalMessages = 0;
    const dock = $("approval-dock");
    if (dock) { dock.innerHTML = ""; dock.classList.add("hidden"); }
    try { localStorage.removeItem("agy_boot_cache_v1"); } catch {}
    try { localStorage.removeItem("agy_last_cid"); } catch {}
    try { sessionStorage.removeItem("agy_tab_cid"); } catch {}
    try {
      if (window.location && /^https?:$/.test(window.location.protocol) && window.history?.replaceState) {
        const u = new URL(window.location.href);
        if (u.searchParams.has("cid")) {
          u.searchParams.delete("cid");
          window.history.replaceState(null, "", u.pathname + u.search + u.hash);
        }
      }
    } catch {}
    Agy.renderMessages?.();
    renderQueueBanner();
    syncTopbarTitle();
    Agy.updateContextPillFromMessages();
  }

  function saveBootCache() {
    try {
      if (!state.user || !state.activeConvId || !state.conversations.length) {
        localStorage.removeItem("agy_boot_cache_v1");
        return;
      }
      const snap = {
        ts: Date.now(),
        conversations: state.conversations.slice(0, 30),
        activeConvId: state.activeConvId,
        personas: state.personas || [],
        workspaces: state.workspaces || [],
      };
      localStorage.setItem("agy_boot_cache_v1", JSON.stringify(snap));
    } catch {}
  }

  function restoreBootCache() {
    try {
      const raw = localStorage.getItem("agy_boot_cache_v1");
      if (!raw) return false;
      const snap = JSON.parse(raw);
      if (!snap || !snap.conversations?.length || Date.now() - (snap.ts || 0) > 86400000) return false;
      if (Array.isArray(snap.mcpCatalog) && snap.mcpCatalog.length) {
        state.mcpCatalog = snap.mcpCatalog;
        Agy.renderMcpList?.();
      }
      if (Array.isArray(snap.personas) && snap.personas.length) {
        state.personas = snap.personas;
        Agy.populatePersonas();
      }
      if (Array.isArray(snap.workspaces) && snap.workspaces.length) {
        state.workspaces = snap.workspaces;
        Agy.populateWorkspaces();
      }
      if (snap.connection) {
        state.connection = snap.connection;
        applyProviderChrome(snap.connection.type, snap.connection.label);
      }
      state.conversations = snap.conversations;
      const desiredCid = getInitialConvId();
      if (!desiredCid || desiredCid === snap.activeConvId) {
        state.activeConvId = snap.activeConvId;
        state.messages = snap.messages || [];
      } else {
        state.activeConvId = desiredCid;
        state.messages = [];
      }
      renderConversations();
      Agy.renderMessages?.();
      Agy.updateContextPillFromMessages();
      return true;
    } catch { return false; }
  }

  function saveDraft(cid, text) {
    if (!cid) return;
    try {
      if (text) localStorage.setItem(`agy_draft_${cid}`, text);
      else localStorage.removeItem(`agy_draft_${cid}`);
    } catch {}
  }

  function restoreDraft(cid) {
    const inp = $("prompt-input");
    if (!inp || !cid) return;
    try {
      const d = localStorage.getItem(`agy_draft_${cid}`) || "";
      inp.value = d;
      inp.style.height = "auto";
      if (d) inp.style.height = Math.min(inp.scrollHeight, 180) + "px";
    } catch {}
  }

  let _selectConvSeq = 0;
  let _activeParentConvId = null;

  async function downloadViaFetch(url, fallbackFilename = "download", convIdIfMissing = null) {
    if (typeof Agy.isSafeAssetUrl === "function" && !Agy.isSafeAssetUrl(url)) {
      showToast("Blocked unsafe download URL", 4000);
      return;
    }
    try {
      const resp = await fetch(url, { credentials: "same-origin" });
      if (resp.status === 401) { Agy.showLogin(); return; }
      if (!resp.ok) {
        let detail = `HTTP ${resp.status}`;
        try {
          const j = await resp.json();
          if (j && j.detail) detail = String(j.detail);
        } catch {}
        if (resp.status === 404 && convIdIfMissing) {
          state.conversations = state.conversations.filter((x) => x.id !== convIdIfMissing);
          if (state.activeConvId === convIdIfMissing) {
            if (state.conversations.length) await selectConversation(state.conversations[0].id);
            else clearActiveConversationState();
          }
          renderConversations();
        }
        showToast(detail, 4000);
        return;
      }
      const blob = await resp.blob();
      const cd = resp.headers.get("content-disposition") || "";
      const m = cd.match(/filename="?([^";]+)"?/i);
      const fname = (m && m[1]) ? m[1] : fallbackFilename;
      const objUrl = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = objUrl;
      a.download = fname;
      document.body.appendChild(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(objUrl), 2000);
    } catch (e) {
      showToast(e?.message || "Download failed", 4000);
    }
  }

  async function selectConversation(cid, prefetchedData = null, parentHint = null) {
    const mySeq = ++_selectConvSeq;
    const epoch = Agy.getSessionEpoch?.();
    if (state.abortController) { state.abortController.abort(); state.abortController = null; }
    Agy.setStreamingUi?.(false);
    const dock = $("approval-dock");
    if (dock) { dock.innerHTML = ""; dock.classList.add("hidden"); }
    let data = prefetchedData;
    if (!data) {
      try {
        data = await api(`/api/conversations/${encodeURIComponent(cid)}?limit=25`);
      } catch (e) {
        if (mySeq !== _selectConvSeq || !state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return;
        if (e?.status === 404) {
          state.conversations = state.conversations.filter((x) => x.id !== cid);
          renderConversations();
          if (state.conversations.length > 0) {
            await selectConversation(state.conversations[0].id);
          } else {
            clearActiveConversationState();
          }
          showToast(e?.message || "Conversation not found", 4000);
        } else {
          showToast(e?.message || "Failed to load conversation", 4000);
        }
        return;
      }
    }
    if (mySeq !== _selectConvSeq || !state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return;
    const conv = data.conversation;
    state.activeConvId = conv.id;
    Agy.resetContextPillState(conv.id);
    _activeParentConvId = parentHint || null;
    const cpBanner = $("child-parent-banner");
    if (cpBanner) {
      cpBanner.classList.toggle("hidden", !_activeParentConvId);
      if (_activeParentConvId) {
        $("child-parent-label").innerHTML = `${iconSvg("bolt", "agy-ic-sm agy-ic-accent")} Viewing subagent: ${escapeHtml(conv.title || conv.id)}`;
      }
    }
    persistActiveConvId(conv.id);
    state.messages = data.messages || [];
    state.hasMoreMessages = Boolean(data.has_more);
    state.oldestMsgId = data.oldest_id || (state.messages[0]?.id || null);
    state.totalMessages = Number(data.total_messages || state.messages.length);
    state.promptHistoryIdx = -1;
    state.queue = data.queue || [];
    state.turnGen = Number(data.gen || 0);
    state.artifacts = data.artifacts || [];
    state.selectedMcp = [...(conv.mcp_servers || [])];
    setSelectedWorkspace(conv.workspace);
    $("backend-select").value = conv.backend === "gemini" ? "gemini" : "primary";
    $("proxy-select").value = conv.proxy_mode || "lms2-proxy";
    $("persona-select").value = conv.persona_id || "default";
    $("toggle-lightweight").checked = Boolean(conv.lightweight);
    $("toggle-allow-all").checked = conv.allow_all_tools == null ? false : Boolean(conv.allow_all_tools);
    $("toggle-outside-reads").checked = conv.allow_outside_reads == null ? true : Boolean(conv.allow_outside_reads);
    $("toggle-review-edits").checked = conv.review_file_edits == null ? true : Boolean(conv.review_file_edits);
    renderApprovalModePill(
      conv.allow_all_tools && !(conv.review_file_edits == null ? true : Boolean(conv.review_file_edits)) ? "yolo" : "standard",
      {
        allow_all_tools: conv.allow_all_tools == null ? false : Boolean(conv.allow_all_tools),
        review_file_edits: conv.review_file_edits == null ? true : Boolean(conv.review_file_edits),
      }
    );
    Agy.renderMcpList?.();
    renderConversations();
    Agy.renderMessages?.();
    renderQueueBanner();
    Agy.updateContextPillFromMessages();
    Agy.startContextPolling();
    refreshStatus();
    Agy.refreshOrchBoard?.();
    Agy.refreshWorkflowPanel?.();
    $("btn-workflow-new")?.classList.toggle("hidden", !conv.id);
    state.attachments = [];
    state.contextConversations = [];
    Agy.renderAttachments?.();
    const inpSel = $("prompt-input");
    if (inpSel) { inpSel.value = ""; inpSel.style.height = "auto"; }
    restoreDraft(conv.id);
    saveBootCache();

    if (data.pending_approvals?.length) {
      data.pending_approvals.forEach((p) => Agy.showPendingApprovalInDock?.(p));
    }
    if (data.pending_questions?.length) {
      data.pending_questions.forEach((q) => Agy.showPendingQuestionInDock?.(q));
    }
    if (data.running) {
      Agy.reconnectLiveTurn?.(cid);
    }
    // Re-show the compaction summary toast if one was persisted for this conversation
    try {
      const raw = sessionStorage.getItem("agy_compaction_summary");
      if (raw) {
        const summary = JSON.parse(raw);
        // Only show if it's for this conversation and less than 5 minutes old
        if (summary.cid === cid && Date.now() - summary.ts < 300000) {
          showToast(summary.label, 4500);
        } else {
          sessionStorage.removeItem("agy_compaction_summary");
        }
      }
    } catch {}
    // v5.7.1: re-notify a persisted loop-detection notice for this conversation
    // (the inline timeline divider is restored by the live-turn replay /
    // renderMessages(); this restores the toast so the user can see roughly
    // when the loop was triggered).
    Agy.renotifyLoopNotice?.(cid);
  }

  async function syncActiveConvSettings(opts = {}) {
    if (!state.activeConvId) return;
    const ws = getSelectedWorkspace();
    $("active-workspace-pill").textContent = ws;
    const body = {
      workspace: ws,
      backend: $("backend-select").value,
      proxy_mode: $("proxy-select").value,
      persona_id: $("persona-select").value || "default",
      lightweight: $("toggle-lightweight").checked,
      allow_all_tools: $("toggle-allow-all").checked,
      allow_outside_reads: $("toggle-outside-reads").checked,
      review_file_edits: $("toggle-review-edits").checked,
      mcp_servers: state.selectedMcp,
    };
    if (opts && opts.model != null) body.model = opts.model;
    const targetCid = state.activeConvId;
    try {
      const data = await api(`/api/conversations/${encodeURIComponent(targetCid)}`, {
        method: "PATCH",
        body: JSON.stringify(body),
      });
      const idx = state.conversations.findIndex((c) => c.id === targetCid);
      if (idx >= 0) state.conversations[idx] = { ...state.conversations[idx], ...data.conversation };
      renderConversations();
      if (data.conversation && state.activeConvId === targetCid) {
        renderApprovalModePill(
          data.conversation.allow_all_tools && !(data.conversation.review_file_edits == null ? true : Boolean(data.conversation.review_file_edits)) ? "yolo" : "standard",
          {
            allow_all_tools: Boolean(data.conversation.allow_all_tools),
            review_file_edits: data.conversation.review_file_edits == null ? true : Boolean(data.conversation.review_file_edits),
          }
        );
      }
      refreshStatus();
    } catch (e) { showToast(e.message); }
  }

  Object.assign(Agy, {
    renderApprovalModePill,
    renderQueueBanner,
    applyProviderChrome,
    refreshStatus,
    getSelectedWorkspace,
    setSelectedWorkspace,
    syncTopbarTitle,
    markConvMetaUpdated,
    renderConvRow,
    renderConversations,
    loadConversations,
    createNewConversation,
    getInitialConvId,
    persistActiveConvId,
    clearActiveConversationState,
    saveBootCache,
    restoreBootCache,
    saveDraft,
    restoreDraft,
    downloadViaFetch,
    selectConversation,
    syncActiveConvSettings,
    getSelectConvSeq: () => _selectConvSeq,
    getActiveParentConvId: () => _activeParentConvId,
    openParentConversation: () => { if (_activeParentConvId) selectConversation(_activeParentConvId); },
  });
})();
