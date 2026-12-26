/* Settings modal (LLM connection, MCP servers, security/sessions/passkeys, auto-resume, shared skills) */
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
    refreshStatus,
    loadPasskeys,
    syncPushUiState,
  } = Agy;

  function renderMcpList() {
    const badge = $("mcp-enabled-badge");
    if (!badge) return;
    const enabledCount = (state.mcpCatalog || []).filter((s) => s.enabled).length;
    badge.textContent = `${enabledCount} enabled`;
    badge.className = "badge " + (enabledCount > 0 ? "badge-green" : "");
  }

  function renderMcpTable() {
    const tbody = $("mcp-table-body");
    if (!tbody) return;
    const q = ($("mcp-search")?.value || "").trim().toLowerCase();
    const filter = $("mcp-filter")?.value || "all";
    const list = (state.mcpCatalog || []).filter((s) => {
      if (filter === "enabled" && !s.enabled) return false;
      if (filter === "disabled" && s.enabled) return false;
      if (!q) return true;
      const hay = `${s.id} ${s.name} ${s.description || ""} ${s.command || ""} ${(s.args || []).join(" ")} ${s.url || ""} ${s.source_path || ""}`.toLowerCase();
      return hay.includes(q);
    });
    tbody.innerHTML = "";
    if (!list.length) {
      tbody.innerHTML = `<tr><td colspan="6" class="muted small" style="text-align:center; padding:14px;">No MCP servers match. Click <strong>${iconSvg("search", "agy-ic-sm")} Scan Now</strong> or <strong>+ Add / Import</strong>.</td></tr>`;
      return;
    }
    for (const s of list) {
      const tr = document.createElement("tr");
      const endpoint = s.transport === "http" ? (s.url || "") : `${s.command || ""} ${(s.args || []).join(" ")}`.trim();
      tr.innerHTML = `
        <td><input type="checkbox" class="mcp-enable-chk" ${s.enabled ? "checked" : ""} /></td>
        <td>
          <div><strong>${escapeHtml(s.name || s.id)}</strong> <span class="muted tiny mono">${escapeHtml(s.id)}</span></div>
          ${s.description ? `<div class="muted tiny truncate" style="max-width:220px">${escapeHtml(s.description)}</div>` : ""}
        </td>
        <td><span class="badge">${escapeHtml(s.transport || "stdio")}</span></td>
        <td><code class="mcp-cmd mono tiny" title="${escapeHtml(endpoint)}">${escapeHtml(endpoint || "—")}</code></td>
        <td><span class="muted tiny">${escapeHtml(s.source || "manual")}</span></td>
        <td><button type="button" class="icon-btn btn-mcp-del" title="Remove" aria-label="Remove MCP server ${escapeHtml(s.name || s.id)}">✕</button></td>
      `;
      tr.querySelector(".mcp-enable-chk").addEventListener("change", async (ev) => {
        try {
          const res = await api(`/api/mcp/servers/${encodeURIComponent(s.id)}`, {
            method: "PATCH",
            body: JSON.stringify({ enabled: ev.target.checked }),
          });
          state.mcpCatalog = res.servers || state.mcpCatalog;
          renderMcpList();
          showToast(`${s.name || s.id} ${ev.target.checked ? "enabled" : "disabled"}`);
          Agy.refreshGoldenPrefillPanel?.();
        } catch (e) {
          ev.target.checked = !ev.target.checked;
          showToast(e.message, 4000);
        }
      });
      tr.querySelector(".btn-mcp-del").addEventListener("click", async () => {
        if (!(await Agy.confirmDialog(`Remove MCP server "${s.name || s.id}"?`, { danger: true, okLabel: "Remove" }))) return;
        try {
          const res = await api(`/api/mcp/servers/${encodeURIComponent(s.id)}`, { method: "DELETE" });
          state.mcpCatalog = res.servers || [];
          renderMcpList();
          renderMcpTable();
          showToast("MCP server removed");
          Agy.refreshGoldenPrefillPanel?.();
        } catch (e) { showToast(e.message || "Failed to remove MCP server", 4000); }
      });
      tbody.appendChild(tr);
    }
  }

  function renderMcpScanDirs() {
    const box = $("mcp-scan-dirs-list");
    if (!box) return;
    box.innerHTML = "";
    for (const d of state.mcpScanDirs || []) {
      const chip = document.createElement("span");
      chip.className = "mcp-dir-chip";
      chip.innerHTML = `<span>${escapeHtml(d)}</span><button type="button" title="Remove directory" aria-label="Remove scan directory ${escapeHtml(d)}">✕</button>`;
      chip.querySelector("button").addEventListener("click", async () => {
        try {
          const next = (state.mcpScanDirs || []).filter((x) => x !== d);
          const res = await api("/api/mcp/scan-dirs", { method: "PUT", body: JSON.stringify({ dirs: next }) });
          state.mcpScanDirs = res.scan_dirs || [];
          renderMcpScanDirs();
        } catch (e) { showToast(e.message || "Failed to remove directory", 4000); }
      });
      box.appendChild(chip);
    }
  }

  async function loadMcpSettings(runScan = false) {
    try {
      const data = await api("/api/mcp/servers");
      state.mcpCatalog = data.servers || [];
      state.mcpScanDirs = data.scan_dirs || [];
      if (runScan) {
        const sc = await api("/api/mcp/scan", { method: "POST" });
        state.mcpCatalog = sc.servers || state.mcpCatalog;
        if ($("mcp-scan-status")) {
          $("mcp-scan-status").textContent = sc.added_count > 0
            ? `Imported ${sc.added_count} new MCP${sc.added_count > 1 ? "s" : ""}`
            : `Scanned ${sc.scanned_dirs?.length || 0} dirs (${sc.found_count || 0} found)`;
        }
        if (sc.added_count > 0) showToast(`Imported ${sc.added_count} new MCP server(s)!`);
      }
      renderMcpList();
      renderMcpTable();
      renderMcpScanDirs();
    } catch (e) {
      showToast(e.message, 4000);
    }
  }

  function switchSettingsTab(tabName) {
    document.querySelectorAll(".settings-tab").forEach((b) => b.classList.toggle("active", b.dataset.stab === tabName));
    document.querySelectorAll(".settings-pane").forEach((p) => p.classList.toggle("hidden", p.id !== `stab-${tabName}`));
  }

  const CONN_HINTS = {
    llama_cpp: {
      urlPlaceholder: "http://host.docker.internal:8080/v1",
      urlHint: "Default llama-server port is 8080. Use host.docker.internal for host services from Docker.",
      keyLabel: "API Key (optional — for llama-server --api-key)",
      keyReq: false,
      showUrl: true,
      showStrata: false,
      showHeaders: true,
    },
    ollama: {
      urlPlaceholder: "http://host.docker.internal:11434/v1",
      urlHint: "Ollama OpenAI-compatible endpoint (usually port 11434). Run `OLLAMA_HOST=0.0.0.0` on host.",
      keyLabel: "API Key (optional)",
      keyReq: false,
      showUrl: true,
      showStrata: false,
      showHeaders: false,
    },
    lm_studio: {
      urlPlaceholder: "http://host.docker.internal:1234/v1",
      urlHint: "Enable 'Local Server' & 'Serve on Local Network' in LM Studio (default port 1234).",
      keyLabel: "API Key (optional)",
      keyReq: false,
      showUrl: true,
      showStrata: false,
      showHeaders: false,
    },
    vllm: {
      urlPlaceholder: "http://host.docker.internal:8000/v1",
      urlHint: "vLLM or SGLang OpenAI-compatible server (default port 8000). Enable VLLM_SERVER_DEV_MODE=1 for /sleep & /wake_up.",
      keyLabel: "API Key (optional)",
      keyReq: false,
      showUrl: true,
      showStrata: false,
      showHeaders: true,
    },
    openai_compat: {
      urlPlaceholder: "https://openrouter.ai/api/v1  or  https://api.openai.com/v1  or  http://host:8000/v1",
      urlHint: "Works with OpenAI, OpenRouter, vLLM, SGLang, Groq, DeepSeek, Together, LiteLLM, or any /v1 server.",
      keyLabel: "API Key (Bearer token)",
      keyReq: true,
      showUrl: true,
      showStrata: false,
      showHeaders: true,
    },
    strata: {
      urlPlaceholder: "http://192.168.1.50:1234/v1",
      urlHint: "",
      keyLabel: "Strata API Key",
      keyReq: false,
      showUrl: false,
      showStrata: true,
      showHeaders: false,
    },
    gemini: {
      urlPlaceholder: "",
      urlHint: "",
      keyLabel: "Google Gemini API Key (GEMINI_API_KEY)",
      keyReq: true,
      showUrl: false,
      showStrata: false,
      showHeaders: false,
    },
  };

  function applyConnectionTypeUI(ptype, autoSwapUrl = false) {
    const meta = CONN_HINTS[ptype] || CONN_HINTS.openai_compat;
    $("conn-base-url-group").classList.toggle("hidden", !meta.showUrl);
    $("conn-strata-group").classList.toggle("hidden", !meta.showStrata);
    $("conn-headers-group").classList.toggle("hidden", !meta.showHeaders);
    $("conn-base-url").placeholder = meta.urlPlaceholder;
    $("conn-base-url-hint").textContent = meta.urlHint;
    $("conn-api-key-label").innerHTML = meta.keyLabel + (meta.keyReq ? ' <span class="req">*</span>' : "");

    if (autoSwapUrl && state.providerPresets[ptype]?.default_base_url) {
      const cur = $("conn-base-url").value.trim();
      const presetUrls = Object.values(state.providerPresets).map((p) => p.default_base_url).filter(Boolean);
      if (!cur || presetUrls.includes(cur)) {
        $("conn-base-url").value = state.providerPresets[ptype].default_base_url;
      }
    }
    const badge = $("conn-active-badge");
    if (badge) badge.textContent = state.providerPresets[ptype]?.label || ptype;
  }

  function populateConnectionForm(conn) {
    if (!conn) return;
    const ptype = conn.type || "llama_cpp";
    $("conn-type").value = ptype;
    $("conn-base-url").value = conn.base_url || "";
    $("conn-api-key").value = "";
    $("conn-clear-key").checked = false;
    const kb = $("conn-key-badge");
    kb.textContent = conn.has_api_key ? "Configured" : "Not set";
    kb.className = "badge " + (conn.has_api_key ? "badge-green" : "");
    $("conn-model").value = conn.model || "auto";
    $("conn-compaction").value = String(conn.compaction_token_threshold || 96000);
    $("conn-extra-headers").value = conn.extra_headers && Object.keys(conn.extra_headers).length
      ? JSON.stringify(conn.extra_headers)
      : "";
    $("conn-strata-host").value = conn.strata_host || "";
    $("conn-strata-port").value = String(conn.strata_port || 1234);
    $("conn-strata-proxy-mode").value = conn.proxy_mode || "direct";
    $("conn-strata-mac").value = conn.strata_mac || "";
    $("conn-lms2-url").value = conn.lms2_proxy_url || "";
    $("conn-lms-url").value = conn.lms_proxy_url || "";
    $("conn-wol-enabled").checked = Boolean(conn.wol_enabled);
    $("conn-wol-broadcasts").value = (conn.wol_broadcasts || ["255.255.255.255"]).join(", ");
    $("conn-test-result").classList.add("hidden");
    applyConnectionTypeUI(ptype, false);
  }

  function collectConnectionPayload() {
    const ptype = $("conn-type").value;
    const meta = CONN_HINTS[ptype] || CONN_HINTS.openai_compat;
    let extraHeaders = {};
    if (meta.showHeaders) {
      const rawHeaders = $("conn-extra-headers").value.trim();
      if (rawHeaders) {
        try {
          const parsed = JSON.parse(rawHeaders);
          if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) throw new Error("Must be a JSON object");
          extraHeaders = parsed;
        } catch (e) {
          throw new Error(`Invalid Extra Headers JSON: ${e.message}`);
        }
      }
    }
    const payload = {
      type: ptype,
      base_url: meta.showUrl ? $("conn-base-url").value.trim() : "",
      api_key: $("conn-api-key").value.trim() || null,
      clear_api_key: $("conn-clear-key").checked,
      model: $("conn-model").value.trim() || "auto",
      extra_headers: extraHeaders,
      compaction_token_threshold: Math.max(4000, parseInt($("conn-compaction").value, 10) || 96000),
    };
    if (ptype === "strata") {
      payload.strata_host = $("conn-strata-host").value.trim();
      payload.strata_port = parseInt($("conn-strata-port").value, 10) || 1234;
      payload.strata_mac = $("conn-strata-mac").value.trim();
      payload.wol_enabled = $("conn-wol-enabled").checked;
      payload.wol_broadcasts = $("conn-wol-broadcasts").value.split(",").map((s) => s.trim()).filter(Boolean);
      payload.proxy_mode = $("conn-strata-proxy-mode").value;
      payload.lms2_proxy_url = $("conn-lms2-url").value.trim();
      payload.lms_proxy_url = $("conn-lms-url").value.trim();
    }
    return payload;
  }

  async function runConnectionTest(populateOnly = false) {
    const box = $("conn-test-result");
    let payload;
    try { payload = collectConnectionPayload(); } catch (e) {
      box.className = "conn-test-result err";
      box.textContent = e.message;
      box.classList.remove("hidden");
      return;
    }
    box.className = "conn-test-result";
    box.textContent = populateOnly ? "Fetching models…" : "Testing connection…";
    box.classList.remove("hidden");
    try {
      const res = await api("/api/settings/connection/test", { method: "POST", body: JSON.stringify(payload) });
      const dl = $("conn-model-datalist");
      dl.innerHTML = "";
      for (const m of res.models || []) {
        const opt = document.createElement("option");
        opt.value = m;
        dl.appendChild(opt);
      }
      if (res.ok) {
        const ctxNote = res.context_native ? ` · Context: ${res.context_native.toLocaleString()} tok` : "";
        const latNote = res.latency_ms ? ` (${res.latency_ms}ms)` : "";
        const modeNote = res.engine_mode && res.engine_mode !== "unknown" ? ` · ${res.engine_mode}` : "";
        const loadedCount = Array.isArray(res.loaded_models) ? res.loaded_models.length : 0;
        const totalCount = Array.isArray(res.models) ? res.models.length : 0;
        const countLabel = loadedCount > 0 ? `${loadedCount}/${totalCount} loaded` : `${totalCount}`;
        const modelsNote = totalCount
          ? `Models (${countLabel}): ${res.models.slice(0, 6).join(", ")}${totalCount > 6 ? "…" : ""}`
          : (res.sleeping ? "Engine sleeping (wakes on request)" : "Connected (no models listed)");
        const reasNote = Array.isArray(res.reasoning_levels) && res.reasoning_levels.length
          ? ` · Reasoning: ${res.reasoning_levels.join("/")}`
          : "";
        box.className = "conn-test-result ok";
        box.textContent = `✓ Connected${latNote}${modeNote}${ctxNote}${reasNote} — ${modelsNote}`;
        if (populateOnly && res.models?.length && (!$("conn-model").value.trim() || $("conn-model").value.trim() === "auto")) {
          $("conn-model").value = res.models[0];
        }
      } else {
        box.className = "conn-test-result err";
        box.textContent = `✕ ${res.error || "Connection failed"}`;
      }
    } catch (e) {
      box.className = "conn-test-result err";
      box.textContent = `✕ ${e.message}`;
    }
  }

  async function saveConnectionSettings() {
    let payload;
    try { payload = collectConnectionPayload(); } catch (e) { showToast(e.message, 4500); return; }
    try {
      const res = await api("/api/settings/connection", { method: "PUT", body: JSON.stringify(payload) });
      state.connection = res.connection;
      populateConnectionForm(res.connection);
      const dl = $("conn-model-datalist");
      if (dl && Array.isArray(res.models?.models)) {
        dl.innerHTML = "";
        for (const m of res.models.models) {
          const opt = document.createElement("option");
          opt.value = m;
          dl.appendChild(opt);
        }
      }
      await refreshStatus({ force: true });
      Agy.renderModelSheetList?.();
      Agy.refreshLiveContext?.(true);
      showToast(`Saved ${res.connection.label} connection`);
    } catch (e) {
      showToast(e.message, 4500);
    }
  }

  async function openSecurityModal(defaultTab = "conn") {
    const epoch = Agy.getSessionEpoch?.();
    $("security-modal").classList.remove("hidden");
    $("totp-setup-box").classList.add("hidden");
    switchSettingsTab(defaultTab);
    let me;
    let connData;
    try {
      [me, connData] = await Promise.all([
        api("/api/auth/me"),
        api("/api/settings/connection").catch(() => null),
      ]);
    } catch (e) {
      if (state.user && (epoch == null || Agy.getSessionEpoch?.() === epoch)) {
        showToast(e?.message || "Failed to load settings");
      }
      return;
    }
    if (!state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return;
    api("/api/build").then((b) => {
      if (!state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return;
      const badge = $("settings-build-badge");
      if (badge) {
        badge.textContent = `v${b.version}` + (b.build_id && b.build_id !== "unknown" ? ` · ${b.build_id}` : "");
        badge.title = `Running build: ${b.version} (${b.build_id})`;
      }
    }).catch(() => {});
    state.totpEnabled = Boolean(me.totp_enabled);
    state.geminiConfigured = Boolean(me.gemini_configured);
    state.role = me.role || "user";
    state.isRoot = Boolean(me.is_root);
    state.registrationEnabled = Boolean(me.registration_enabled);
    $("stab-btn-users")?.classList.toggle("hidden", !state.isRoot);
    if (connData) {
      state.providerPresets = connData.presets || state.providerPresets;
      state.connection = connData.connection;
      populateConnectionForm(connData.connection);
      const dl = $("conn-model-datalist");
      if (dl && !dl.children.length && Array.isArray(state.availableModels) && state.availableModels.length) {
        for (const m of state.availableModels) {
          const opt = document.createElement("option");
          opt.value = m;
          dl.appendChild(opt);
        }
      }
    }
    updateSecurityBadges();
    const tasks = [loadSessions(), loadPasskeys(), loadMcpSettings(false), syncPushUiState()];
    if (state.isRoot) {
      tasks.push(loadAdminUsers(), loadAdminDbStatus());
    }
    await Promise.allSettled(tasks);
  }

  async function loadAdminUsers() {
    const list = $("admin-users-list");
    const toggle = $("toggle-allow-registration");
    const badge = $("registration-status-badge");
    if (!list) return;
    try {
      const data = await api("/api/admin/users");
      const regOn = Boolean(data.registration_enabled);
      state.registrationEnabled = regOn;
      if (toggle) toggle.checked = regOn;
      if (badge) {
        badge.textContent = regOn ? "Enabled" : "Disabled";
        badge.className = "badge " + (regOn ? "badge-green" : "");
      }
      list.innerHTML = "";
      const users = data.users || [];
      if (!users.length) {
        list.innerHTML = '<p class="muted small">No users found.</p>';
        return;
      }
      for (const u of users) {
        const isSelf = String(u.username || "").toLowerCase() === String(state.user || "").toLowerCase();
        const isRootRole = u.role === "root";
        const row = document.createElement("div");
        row.className = "session-row";
        const lastLogin = u.last_login_at ? `Last login ${new Date(u.last_login_at * 1000).toLocaleString()}` : "Never logged in";
        row.innerHTML = `
          <div style="min-width:0;flex:1;">
            <div class="small">
              <strong>${escapeHtml(u.username)}</strong>
              ${u.display_name && u.display_name !== u.username ? `<span class="muted"> (${escapeHtml(u.display_name)})</span>` : ""}
              <span class="badge ${isRootRole ? "badge-indigo" : ""}">${isRootRole ? "Root" : "User"}</span>
              ${u.disabled ? '<span class="badge badge-red">Disabled</span>' : '<span class="badge badge-green">Active</span>'}
              ${u.totp_enabled ? '<span class="badge">2FA</span>' : ""}
              ${isSelf ? '<span class="badge">You</span>' : ""}
            </div>
            <div class="muted tiny truncate">${escapeHtml(lastLogin)}</div>
          </div>
          <div class="inline-row" style="gap:6px;flex-wrap:wrap;">
            <button type="button" class="btn btn-ghost btn-xs btn-u-pw">Password</button>
            ${isSelf ? "" : `<button type="button" class="btn btn-ghost btn-xs btn-u-role">${isRootRole ? "Make User" : "Make Root"}</button>`}
            ${isSelf ? "" : `<button type="button" class="btn btn-ghost btn-xs btn-u-toggle">${u.disabled ? "Enable" : "Disable"}</button>`}
            ${isSelf ? "" : '<button type="button" class="btn btn-danger btn-xs btn-u-del">Delete</button>'}
          </div>
        `;
        row.querySelector(".btn-u-pw")?.addEventListener("click", async () => {
          const pw = await (Agy.promptPassword ? Agy.promptPassword(`New password for "${u.username}" (min 8 characters):`, { autocomplete: "new-password" }) : prompt(`New password for "${u.username}" (min 8 characters):`));
          if (!pw) return;
          try {
            await api(`/api/admin/users/${encodeURIComponent(u.username)}`, {
              method: "PATCH",
              body: JSON.stringify({ password: pw }),
            });
            showToast(`Updated password for ${u.username}`);
          } catch (e) { showToast(e.message || "Failed to update password", 4500); }
        });
        row.querySelector(".btn-u-role")?.addEventListener("click", async () => {
          const nextRole = isRootRole ? "user" : "root";
          try {
            await api(`/api/admin/users/${encodeURIComponent(u.username)}`, {
              method: "PATCH",
              body: JSON.stringify({ role: nextRole }),
            });
            showToast(`Set ${u.username} role to ${nextRole}`);
            await loadAdminUsers();
          } catch (e) { showToast(e.message || "Failed to update role", 4500); }
        });
        row.querySelector(".btn-u-toggle")?.addEventListener("click", async () => {
          try {
            await api(`/api/admin/users/${encodeURIComponent(u.username)}`, {
              method: "PATCH",
              body: JSON.stringify({ disabled: !u.disabled }),
            });
            showToast(`${u.disabled ? "Enabled" : "Disabled"} ${u.username}`);
            await loadAdminUsers();
          } catch (e) { showToast(e.message || "Failed to update user status", 4500); }
        });
        row.querySelector(".btn-u-del")?.addEventListener("click", async () => {
          if (!(await Agy.confirmDialog(`Delete user "${u.username}" and revoke their sessions?`, { danger: true, okLabel: "Delete" }))) return;
          try {
            await api(`/api/admin/users/${encodeURIComponent(u.username)}`, { method: "DELETE" });
            showToast(`Deleted user ${u.username}`);
            await loadAdminUsers();
          } catch (e) { showToast(e.message || "Failed to delete user", 4500); }
        });
        list.appendChild(row);
      }
    } catch (e) {
      list.innerHTML = `<p class="muted small">${escapeHtml(e.message || "Unable to load users")}</p>`;
    }
  }

  async function loadAdminDbStatus() {
    const badge = $("admin-db-mode-badge");
    const detail = $("admin-db-status-detail");
    if (!badge || !detail) return;
    try {
      const s = await api("/api/admin/db-status");
      if (s.pg_reachable) {
        badge.textContent = "Postgres";
        badge.className = "badge badge-green";
      } else {
        badge.textContent = "Postgres (Unreachable)";
        badge.className = "badge badge-red";
      }
      const counts = s.table_counts || {};
      const totalRows = Object.values(counts).reduce((a, b) => a + (Number(b) || 0), 0);
      detail.textContent = `engine=postgres · schema=${s.schema || "public"} · reachable=${Boolean(s.pg_reachable)} · rows=${totalRows}`;
    } catch {
      detail.textContent = "";
    }
  }

  function updateSecurityBadges() {
    const badge = $("totp-badge");
    badge.textContent = state.totpEnabled ? "Enabled" : "Off";
    badge.className = "badge " + (state.totpEnabled ? "badge-green" : "");
    $("totp-off-panel").classList.toggle("hidden", state.totpEnabled);
    $("totp-on-panel").classList.toggle("hidden", !state.totpEnabled);

    const gb = $("gemini-badge");
    gb.textContent = state.geminiConfigured ? "Configured" : "Not configured";
    gb.className = "badge " + (state.geminiConfigured ? "badge-green" : "");
  }

  let _sessionsSeq = 0;
  async function loadSessions() {
    const list = $("sessions-list");
    if (!list) return;
    const mySeq = ++_sessionsSeq;
    const epoch = Agy.getSessionEpoch?.();
    let data;
    try {
      data = await api("/api/security/sessions");
    } catch (e) {
      if (mySeq === _sessionsSeq && (epoch == null || Agy.getSessionEpoch?.() === epoch)) {
        showToast(e?.message || "Failed to load sessions", 4000);
      }
      return;
    }
    if (mySeq !== _sessionsSeq || !state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return;
    list.innerHTML = "";
    for (const s of data.sessions || []) {
      const row = document.createElement("div");
      row.className = "session-row";
      row.innerHTML = `
        <div style="min-width:0">
          <div><strong>${escapeHtml(s.ip || "local")}</strong> ${s.is_current ? '<span class="badge badge-green">This device</span>' : ""}</div>
          <div class="muted small truncate">${escapeHtml((s.user_agent || "Unknown").slice(0, 48))} · ${new Date(s.last_seen * 1000).toLocaleString()}</div>
        </div>
        ${s.is_current ? "" : '<button type="button" class="btn btn-danger btn-xs btn-rev">Revoke</button>'}
      `;
      const rev = row.querySelector(".btn-rev");
      if (rev) rev.addEventListener("click", async () => {
        try {
          await api(`/api/security/sessions/${encodeURIComponent(s.id)}`, { method: "DELETE" });
          showToast("Session revoked");
          loadSessions();
        } catch (e) { showToast(e.message || "Failed to revoke session", 4000); }
      });
      list.appendChild(row);
    }
  }

  async function loadAutoResumeSetting() {
    const toggle = $("toggle-auto-resume");
    const badge = $("auto-resume-badge");
    if (!toggle) return;
    try {
      const res = await api("/api/settings/auto-resume");
      toggle.checked = Boolean(res.enabled);
      if (badge) badge.textContent = toggle.checked ? "On" : "Off";
    } catch {}
  }

  async function loadSharedSkills() {
    const list = $("shared-skills-list");
    const dirEl = $("shared-skills-dir");
    if (!list) return;
    try {
      const res = await api("/api/skills");
      if (dirEl) dirEl.textContent = res.directory || "";
      const items = res.skills || [];
      if (!items.length) {
        list.innerHTML = '<p class="muted small">No shared skills yet. Add one below to reuse it across every project.</p>';
        return;
      }
      list.innerHTML = "";
      for (const sk of items) {
        const row = document.createElement("div");
        row.className = "session-row";
        row.innerHTML = `
          <div style="min-width:0;flex:1;">
            <div class="small"><strong>${escapeHtml(sk.name)}</strong> ${sk.enabled ? '<span class="badge">Active</span>' : '<span class="badge">Off</span>'}</div>
            <div class="muted tiny truncate">${escapeHtml(sk.description || sk.path)}</div>
          </div>
          <div class="inline-row" style="gap:6px;">
            <button type="button" class="btn btn-ghost btn-xs skill-toggle">${sk.enabled ? "Disable" : "Enable"}</button>
            <button type="button" class="btn btn-ghost btn-xs skill-del" title="Delete skill" aria-label="Delete skill ${escapeHtml(sk.name)}">✕</button>
          </div>
        `;
        row.querySelector(".skill-toggle")?.addEventListener("click", async () => {
          try {
            await api(`/api/skills/${encodeURIComponent(sk.name)}`, {
              method: "PATCH",
              body: JSON.stringify({ enabled: !sk.enabled }),
            });
            await loadSharedSkills();
          } catch (e) { showToast(e.message || "Failed to toggle skill", 4000); }
        });
        row.querySelector(".skill-del")?.addEventListener("click", async () => {
          try {
            await api(`/api/skills/${encodeURIComponent(sk.name)}`, { method: "DELETE" });
            await loadSharedSkills();
            showToast(`Deleted skill: ${sk.name}`);
          } catch (e) { showToast(e.message || "Failed to delete skill", 4000); }
        });
        list.appendChild(row);
      }
    } catch (e) {
      list.innerHTML = `<p class="muted small">${escapeHtml(e.message)}</p>`;
    }
  }

  Object.assign(Agy, {
    renderMcpList,
    renderMcpTable,
    renderMcpScanDirs,
    loadMcpSettings,
    switchSettingsTab,
    CONN_HINTS,
    applyConnectionTypeUI,
    populateConnectionForm,
    collectConnectionPayload,
    runConnectionTest,
    saveConnectionSettings,
    openSecurityModal,
    updateSecurityBadges,
    loadSessions,
    loadAutoResumeSetting,
    loadSharedSkills,
    loadAdminUsers,
    loadAdminDbStatus,
  });
})();
