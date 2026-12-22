/* Composer prompt dispatch, slash commands, inline terminal output & autocomplete */
(() => {
  "use strict";
  const Agy = window.Agy;
  const {
    state,
    $,
    api,
    escapeHtml,
    SLASH_COMMANDS,
    showToast,
    notifyTurnDone,
    scrollToBottom,
    renderMessages,
    renderMessageNode,
    finalizeAssistantRow,
    renderAttachments,
    renderQueueBanner,
    createNewConversation,
    getSelectedWorkspace,
    syncActiveConvSettings,
    refreshStatus,
    updateContextPillFromMessages,
    refreshLiveContext,
    setStreamingUi,
    consumeSseResponse,
    reconnectLiveTurn,
  } = Agy;

  function appendTerminalOutput(cmdText, bodyText, statusTag = "ok") {
    const box = $("messages");
    $("empty-state").classList.add("hidden");
    const row = document.createElement("div");
    row.className = "msg-row assistant";
    row.innerHTML = `
      <div class="slash-output-card">
        <div class="slash-output-head">
          <span>$ ${escapeHtml(cmdText)}</span>
          <span class="small muted">${escapeHtml(statusTag)}</span>
        </div>
        <pre class="slash-output-body">${escapeHtml(bodyText)}</pre>
      </div>
    `;
    box.appendChild(row);
    scrollToBottom(true);
  }

  function hideSlashPopover() {
    $("slash-popover").classList.add("hidden");
    state.slashMatches = [];
    state.slashIdx = 0;
  }

  function renderSlashPopover(inputVal) {
    const pop = $("slash-popover");
    if (!inputVal.startsWith("/") || inputVal.includes("\n") || inputVal.includes(" ")) {
      hideSlashPopover();
      return;
    }
    const q = inputVal.toLowerCase();
    state.slashMatches = SLASH_COMMANDS.filter((c) => c.cmd.startsWith(q));
    if (!state.slashMatches.length) { hideSlashPopover(); return; }
    state.slashIdx = Math.min(state.slashIdx, state.slashMatches.length - 1);
    pop.setAttribute("role", "listbox");
    pop.innerHTML = "";
    state.slashMatches.forEach((c, idx) => {
      const el = document.createElement("div");
      const isSelected = idx === state.slashIdx;
      el.className = "slash-item" + (isSelected ? " selected" : "");
      el.setAttribute("role", "option");
      el.setAttribute("aria-selected", isSelected ? "true" : "false");
      el.innerHTML = `<span class="slash-cmd">${escapeHtml(c.cmd)}${c.args ? ` <span class="muted">${escapeHtml(c.args)}</span>` : ""}</span><span class="slash-desc">${escapeHtml(c.desc)}</span>`;
      const pick = (ev) => {
        ev.preventDefault();
        const inp = $("prompt-input");
        inp.value = c.args ? `${c.cmd} ` : c.cmd;
        hideSlashPopover();
        if (!c.args) $("composer").requestSubmit();
        else inp.focus();
      };
      el.addEventListener("mousedown", pick);
      el.addEventListener("click", pick);
      pop.appendChild(el);
    });
    pop.classList.remove("hidden");
  }

  async function handleSlashCommand(raw) {
    const trimmed = raw.trim();
    if (!trimmed.startsWith("/") && !trimmed.startsWith("!")) return false;
    hideSlashPopover();

    if (trimmed.startsWith("!")) {
      const shellCmd = trimmed.slice(1).trim();
      if (!shellCmd) return true;
      appendTerminalOutput(`!${shellCmd}`, "Running on host…", "running");
      const lastPre = $("messages").lastElementChild?.querySelector(".slash-output-body");
      const lastTag = $("messages").lastElementChild?.querySelector(".slash-output-head span:last-child");
      try {
        const res = await api("/api/terminal/run", {
          method: "POST",
          body: JSON.stringify({ command: shellCmd, cwd: getSelectedWorkspace() }),
        });
        const out = [res.stdout, res.stderr ? `[stderr]\n${res.stderr}` : ""].filter(Boolean).join("\n") || "(no output)";
        if (lastPre) lastPre.textContent = out;
        if (lastTag) lastTag.textContent = `exit ${res.exit_code}`;
      } catch (e) {
        if (lastPre) lastPre.textContent = `Error: ${e.message}`;
        if (lastTag) lastTag.textContent = "error";
      }
      return true;
    }

    const spIdx = trimmed.indexOf(" ");
    const cmd = (spIdx >= 0 ? trimmed.slice(0, spIdx) : trimmed).toLowerCase();
    const arg = spIdx >= 0 ? trimmed.slice(spIdx + 1).trim() : "";

    if (cmd === "/help") {
      const lines = SLASH_COMMANDS.map((c) => `${(c.cmd + (c.args ? " " + c.args : "")).padEnd(24)} ${c.desc}`);
      lines.push("", "!<command>               Run a shell command directly and show output inline", "Ctrl+K / ⌘K              Open Command Palette");
      appendTerminalOutput("/help", lines.join("\n"), "commands");
      return true;
    }

    if (cmd === "/status") {
      const st = await refreshStatus({ force: true });
      if (!st) { appendTerminalOutput("/status", "Failed to query status.", "error"); return true; }
      const ptype = st.provider_type || "strata";
      const engineState = !st.desktop_reachable ? (st.auth_error ? "AUTH ERROR" : "OFFLINE") : st.loading ? "LOADING" : st.sleeping ? "SLEEPING" : st.loaded ? "LOADED" : "STANDBY";
      const lines = [
        `Provider:  ${st.provider_label || st.engine || ptype} (${engineState})`,
        `Mode:      ${st.engine_mode || "unknown"}${st.latency_ms ? ` · ${st.latency_ms}ms` : ""}`,
        `Endpoint:  ${st.base_url || `${st.host}:${st.port}`}`,
        `Model:     ${st.model || "n/a"}${Array.isArray(st.loaded_models) && st.loaded_models.length ? ` (loaded: ${st.loaded_models.join(", ")})` : ""}`,
        `Context:   ${st.context_native ? st.context_native.toLocaleString() + " tokens" : "n/a"}`,
        `Host Exec: ${st.host_exec ? "enabled (nsenter)" : "container-only"}`,
        `Idle Auto: ${st.idle_unload_minutes ? st.idle_unload_minutes + " min" : "off"}`,
      ];
      if (st.vram_used_mib) lines.push(`VRAM:      ${Math.round(st.vram_used_mib)} MiB`);
      if (st.kv_cache_usage_pct != null) lines.push(`KV Cache:  ${st.kv_cache_usage_pct}% used`);
      if (st.gpu) {
        lines.push(`GPU:       ${st.gpu.name} (${Math.round(st.gpu.used_mib)}/${Math.round(st.gpu.total_mib)} MiB, ${st.gpu.temp_c}°C, ${st.gpu.util_pct}% util)`);
      }
      if (Array.isArray(st.reasoning_levels) && st.reasoning_levels.length) {
        lines.push(`Reasoning: ${st.reasoning_levels.join(", ")}${st.default_reasoning_level ? ` (default: ${st.default_reasoning_level})` : ""}`);
      }
      const capKeys = st.capabilities && typeof st.capabilities === "object"
        ? Object.entries(st.capabilities).filter(([, v]) => v === true).map(([k]) => k)
        : [];
      if (capKeys.length) lines.push(`Caps:      ${capKeys.join(", ")}`);
      if (ptype === "strata") {
        lines.push(`Proxies:   lms2-proxy=${st.proxies?.["lms2-proxy"]?.reachable ? "up" : "down"} | lms-proxy=${st.proxies?.["lms-proxy"]?.reachable ? "up" : "down"}`);
      } else if (st.models?.length) {
        lines.push(`Models:    ${st.models.slice(0, 8).join(", ")}${st.models.length > 8 ? "…" : ""}`);
      }
      if (st.error) lines.push(`Error:     ${st.error}`);
      appendTerminalOutput("/status", lines.join("\n"), st.desktop_reachable ? (st.loaded ? "online" : "standby") : "offline");
      return true;
    }

    if (cmd === "/context") {
      let live = null;
      if (state.activeConvId) {
        try { live = await api(`/api/conversations/${encodeURIComponent(state.activeConvId)}/context`); } catch {}
      }
      const last = [...state.messages].reverse().find((m) => m.usage && m.usage.prompt_tokens);
      const used = live ? Number(live.prompt_tokens ?? live.tokens_used ?? 0) : (last ? Number(last.usage.prompt_tokens || 0) : 0);
      const ctx = Number(live?.context_native || live?.context_size || last?.usage?.context_native || state.contextNative || 262144);
      const pct = ((used / ctx) * 100).toFixed(2);
      const cacheVal = live?.cache_n || last?.usage?.cache_n || 0;
      const cache = cacheVal && used ? `${Number(cacheVal).toLocaleString()} (${Math.round((cacheVal / used) * 100)}%)` : "n/a";
      const speed = last && last.usage.predicted_per_second ? `${Number(last.usage.predicted_per_second).toFixed(1)} tok/s` : "n/a";
      const barFill = Math.round((Math.min(100, Number(pct)) / 100) * 30);
      const bar = "[" + "█".repeat(barFill) + "░".repeat(30 - barFill) + `] ${pct}%`;
      const thresh = Number(state.compactionThreshold || state.connection?.compaction_token_threshold || 96000);
      const lines = [
        `Usage:      ${bar}`,
        `Prompt:     ${used.toLocaleString()} / ${ctx.toLocaleString()} tokens${live?.source ? ` (source: ${live.source})` : ""}`,
        `KV Cache:   ${cache}`,
        `Speed:      ${speed}`,
        `Messages:   ${state.messages.length} in current conversation`,
        `Compaction: auto at ${thresh.toLocaleString()} tokens`,
      ];
      if (live?.kv_cache_usage_pct != null) lines.push(`Engine KV:  ${live.kv_cache_usage_pct}% used`);
      if (live?.vram_used_mib) lines.push(`Engine VRAM:${Math.round(live.vram_used_mib)} MiB`);
      appendTerminalOutput("/context", lines.join("\n"), `${pct}%`);
      return true;
    }

    if (cmd === "/config" || cmd === "/settings") {
      const lines = [
        `Workspace:        ${getSelectedWorkspace()}`,
        `Backend:          ${$("backend-select").value}`,
        `Proxy:            ${$("proxy-select").value}`,
        `Persona:          ${$("persona-select").value}`,
        `Lightweight:      ${$("toggle-lightweight").checked}`,
        `Auto-approve:     ${$("toggle-allow-all").checked}`,
        `Read outside:     ${$("toggle-outside-reads").checked}`,
        `Review edits:     ${$("toggle-review-edits").checked}`,
        `MCP Servers:      ${state.selectedMcp.length ? state.selectedMcp.join(", ") : "none"}`,
        `Idle unload:      ${$("idle-unload-select").value} min`,
      ];
      appendTerminalOutput(cmd, lines.join("\n"), "session");
      return true;
    }

    if (cmd === "/model") {
      if (!arg) {
        appendTerminalOutput("/model", `Current backend: ${$("backend-select").value}\nUsage: /model strata  or  /model gemini`, "info");
        return true;
      }
      if (arg === "strata" || arg === "primary" || arg === "gemini") {
        $("backend-select").value = arg === "gemini" ? "gemini" : "primary";
        await syncActiveConvSettings();
        appendTerminalOutput(`/model ${arg}`, `Switched active conversation backend to: ${arg}`, "updated");
      } else {
        appendTerminalOutput(`/model ${arg}`, `Unknown backend "${arg}". Choose: strata | gemini`, "error");
      }
      return true;
    }

    if (cmd === "/agents") {
      $("tools-drawer")?.classList.remove("hidden");
      Agy.selectDrawerTab?.("subagents");
      const runs = Agy.getOrchRunsCache?.() || [];
      if (runs.length) Agy.inspectSubagentRun?.(runs[0].id);
      return true;
    }

    if (cmd === "/diff") {
      const ws = getSelectedWorkspace();
      try {
        const data = await api(`/api/git/diff?path=${encodeURIComponent(ws)}`);
        if (!data.is_git_repo) {
          appendTerminalOutput("/diff", `${ws} is not a Git repository.`, "info");
        } else {
          const body = [data.status ? `--- git status ---\n${data.status}` : "", data.diff || "(working tree clean)"].filter(Boolean).join("\n\n");
          appendTerminalOutput(`/diff (${ws})`, body, data.diff ? "changes" : "clean");
        }
      } catch (e) {
        appendTerminalOutput("/diff", `Diff failed: ${e.message}`, "error");
      }
      return true;
    }

    if (cmd === "/wake") {
      try {
        const res = await api("/api/strata/wake", { method: "POST" });
        appendTerminalOutput("/wake", `Wake-on-LAN magic packet sent to ${res.mac}\nTargets: ${(res.sent_to || []).join(", ")}`, "sent");
      } catch (e) {
        appendTerminalOutput("/wake", `Wake failed: ${e.message}`, "error");
      }
      return true;
    }

    if (cmd === "/load") {
      appendTerminalOutput("/load", arg ? `Loading model "${arg}"…` : "Loading/waking model…", "loading");
      const lastPre = $("messages").lastElementChild?.querySelector(".slash-output-body");
      const lastTag = $("messages").lastElementChild?.querySelector(".slash-output-head span:last-child");
      try {
        const res = await api("/api/strata/load", {
          method: "POST",
          body: JSON.stringify(arg ? { model: arg } : {}),
        });
        await refreshStatus({ force: true });
        if (res.ok === false) {
          if (lastPre) lastPre.textContent = `Load failed: ${res.error || "Unknown error"}`;
          if (lastTag) lastTag.textContent = "error";
        } else if (res.unsupported) {
          if (lastPre) lastPre.textContent = res.note || "Engine manages loading automatically.";
          if (lastTag) lastTag.textContent = "info";
        } else {
          const mdl = res.model || res.status?.model || "ready";
          if (lastPre) lastPre.textContent = res.already_loaded ? `Model already loaded: ${mdl}` : `Loaded model: ${mdl}`;
          if (lastTag) lastTag.textContent = "loaded";
        }
      } catch (e) {
        if (lastPre) lastPre.textContent = `Load failed: ${e.message}`;
        if (lastTag) lastTag.textContent = "error";
      }
      return true;
    }

    if (cmd === "/unload") {
      try {
        const res = await api("/api/strata/unload", {
          method: "POST",
          body: JSON.stringify(arg ? { model: arg } : {}),
        });
        await refreshStatus({ force: true });
        if (res.ok === false) {
          appendTerminalOutput("/unload", `Unload failed: ${res.error || "Unknown error"}`, "error");
        } else if (res.unsupported) {
          appendTerminalOutput("/unload", res.note || "This engine does not support unloading.", "info");
        } else if (res.sleeping) {
          appendTerminalOutput("/unload", `Engine entered sleep mode${res.level ? ` (level ${res.level})` : ""}.`, "sleeping");
        } else {
          const list = Array.isArray(res.unloaded) && res.unloaded.length ? `Unloaded: ${res.unloaded.join(", ")}` : (res.note || "Model unloaded.");
          appendTerminalOutput("/unload", list, "unloaded");
        }
      } catch (e) {
        appendTerminalOutput("/unload", `Unload failed: ${e.message}`, "error");
      }
      return true;
    }

    if (cmd === "/clear" || cmd === "/new") {
      await createNewConversation();
      appendTerminalOutput(cmd, "Started a new conversation.", "new");
      return true;
    }

    if (cmd === "/goal") {
      if (!arg) { appendTerminalOutput("/goal", "Usage: /goal <task description>", "error"); return true; }
      return { rewrittenPrompt: `[GOAL MODE — be extra thorough, verify every step end-to-end, and do not stop until the goal is completely achieved]\n\n${arg}` };
    }

    if (cmd === "/plan") {
      if (!arg) { appendTerminalOutput("/plan", "Usage: /plan <task description>", "error"); return true; }
      return { rewrittenPrompt: `[PLAN MODE — explore the workspace first and present a clear, step-by-step implementation plan for review BEFORE making any edits]\n\n${arg}` };
    }

    if (cmd === "/compact") {
      const note = arg ? `\n\nAfter compacting, continue with: ${arg}` : "";
      return { rewrittenPrompt: `[AGY_COMPACT]\nSummarize our entire conversation so far into a concise, durable State Snapshot preserving all exact file paths, identifiers, decisions, errors, and open work.${note}`, forceCompact: true };
    }

    appendTerminalOutput(trimmed, `Unknown slash command: ${cmd}\nType /help to see all available commands.`, "unknown");
    return true;
  }

  let _preSendInFlight = false;
  async function sendPrompt(rawPrompt) {
    let prompt = rawPrompt.trim();
    if (!prompt && !state.attachments.length && !state.contextConversations.length) return;
    if (_preSendInFlight) return;

    const targetCidBeforeAwait = state.activeConvId;
    const prevDraftRaw = rawPrompt;
    // v5.10.0: golden-prefill gate. When the active provider is llama.cpp and
    // the blocking pre-flight is ON, hold the first message until the golden
    // slot is baked/restored (banner + progress bar) so the turn never races a
    // cold KV slot. Non-llama providers and a disabled toggle skip this.
    const ls = state.llamaSlots || {};
    const activeConv = state.conversations.find((c) => c.id === state.activeConvId);
    const activeBackend = activeConv?.backend || $("backend-select")?.value || "primary";
    const isLlama = activeBackend !== "gemini" && (state.connection?.type || "") === "llama_cpp";
    const hasPriorMsgs = Array.isArray(state.messages) && state.messages.length > 0;
    if (isLlama && ls.enabled && ls.golden_blocking && !ls.golden_ready_this_run && !hasPriorMsgs && !ls.active_slot_conversation) {
      _preSendInFlight = true;
      try {
        await Agy.runGoldenPrefillEnsure?.({ label: "Preparing cached system prompt…" });
      } finally {
        _preSendInFlight = false;
      }
      if (state.activeConvId !== targetCidBeforeAwait) return;
    }

    let forceCompact = false;
    if (prompt) {
      const slashRes = await handleSlashCommand(prompt);
      if (slashRes === true) return;
      if (slashRes && typeof slashRes === "object") {
        if (slashRes.rewrittenPrompt) prompt = slashRes.rewrittenPrompt;
        if (slashRes.forceCompact) forceCompact = true;
      }
    }
    if (prompt.startsWith("[AGY_COMPACT]")) {
      prompt = prompt.slice("[AGY_COMPACT]".length).replace(/^\n+/, "");
    }

    const prevAttachments = [...state.attachments];
    const prevContexts = [...state.contextConversations];
    const restoreComposer = () => {
      if (state.activeConvId !== targetCidBeforeAwait) {
        if (targetCidBeforeAwait && prevDraftRaw) Agy.saveDraft?.(targetCidBeforeAwait, prevDraftRaw);
        return;
      }
      if (!state.attachments.length && prevAttachments.length) state.attachments = prevAttachments;
      if (!state.contextConversations.length && prevContexts.length) state.contextConversations = prevContexts;
      renderAttachments();
      const inp = $("prompt-input");
      if (inp && !inp.value) {
        inp.value = prevDraftRaw;
        Agy.saveDraft?.(state.activeConvId, prevDraftRaw);
      }
    };

    const contextConvIds = state.contextConversations.map((c) => c.id);
    if (state.attachments.length) {
      const blocks = state.attachments.map((a) => {
        if (a.text && a.text.trim()) {
          const runs = a.text.match(/`+/g) || [];
          const maxTicks = runs.reduce((m, s) => Math.max(m, s.length), 2);
          const fence = "`".repeat(maxTicks + 1);
          return `[Attached file: ${a.name} (${a.path})]\n${fence}\n${a.text}\n${fence}`;
        }
        return `[Attached binary file: ${a.name} saved at ${a.path}]`;
      });
      prompt = (prompt ? prompt + "\n\n" : "") + blocks.join("\n\n");
      state.attachments = [];
    }
    if (contextConvIds.length) {
      state.contextConversations = [];
      if (!prompt) prompt = "Continue from the referenced conversation context.";
    }
    renderAttachments();

    if (!state.activeConvId) {
      try {
        await createNewConversation();
      } catch (e) {
        restoreComposer();
        showToast(e.message || "Failed to create conversation", 4500);
        return;
      }
    }
    const cid = state.activeConvId;

    if (state.streaming) {
      try {
        const res = await api(`/api/conversations/${encodeURIComponent(cid)}/chat`, {
          method: "POST",
          body: JSON.stringify({ prompt, force_compact: forceCompact, context_conversation_ids: contextConvIds }),
        });
        if (res && res.queued) {
          state.queue = res.queue || [];
          if (res.gen != null) state.turnGen = Number(res.gen);
          renderQueueBanner();
          showToast("Follow-up queued");
        }
      } catch (e) {
        restoreComposer();
        showToast(`Steer/queue failed: ${e.message}`, 4500);
      }
      return;
    }

    const userMsg = { id: "u-tmp", role: "user", content: prompt };
    const asstMsg = { id: "a-tmp", role: "assistant", content: "", thoughts: "", tools: [], segments: [], usage: {}, status: "streaming" };
    state.autoScroll = true;
    state.messages.push(userMsg, asstMsg);

    const box = $("messages");
    $("empty-state").classList.add("hidden");
    const userRow = renderMessageNode(userMsg, state.messages.length - 2);
    let asstRow = renderMessageNode(asstMsg, state.messages.length - 1);
    box.appendChild(userRow);
    box.appendChild(asstRow);
    scrollToBottom(true);

    const ac = new AbortController();
    state.abortController = ac;
    setStreamingUi(true, "Connecting…");
    let handingOffToQueue = false;
    let streamStarted = false;

    try {
      const res = await fetch(`/api/conversations/${encodeURIComponent(cid)}/chat`, {
        method: "POST",
        credentials: "same-origin",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ prompt, force_compact: forceCompact, context_conversation_ids: contextConvIds }),
        signal: ac.signal,
      });
      if (res.status === 401) { Agy.showLogin(); return; }
      if (!res.ok || !res.body) {
        let detail = `HTTP ${res.status}`;
        try {
          const ct = res.headers?.get?.("content-type") || "";
          if (ct.includes("application/json")) {
            const j = await res.json();
            detail = j.detail || j.message || detail;
          } else {
            const t = (await res.text()).trim();
            if (t) detail = t.slice(0, 200);
          }
        } catch {}
        throw new Error(detail);
      }
      streamStarted = true;

      let term = null;
      let streamErr = null;
      try {
        term = await consumeSseResponse(res, cid, asstMsg, userMsg, asstRow);
      } catch (e) {
        if (e.name === "AbortError") throw e;
        streamErr = e;
      }

      if (!term && state.activeConvId === cid && !ac.signal.aborted) {
        for (let attempt = 1; attempt <= 3 && !term && !ac.signal.aborted; attempt++) {
          await new Promise((r) => setTimeout(r, 900 * attempt));
          if (state.activeConvId !== cid || ac.signal.aborted) break;
          try {
            let resetArmed = false;
            const resetOnFirstFrame = () => {
              if (resetArmed) return null;
              resetArmed = true;
              asstMsg.content = ""; asstMsg.thoughts = ""; asstMsg.tools = []; asstMsg.segments = []; asstMsg.status = "streaming";
              const freshRow = renderMessageNode(asstMsg, state.messages.length - 1);
              if (asstRow && asstRow.isConnected) {
                asstRow.replaceWith(freshRow);
              } else if (state.activeConvId === cid) {
                $("empty-state")?.classList.add("hidden");
                $("messages")?.appendChild(freshRow);
              }
              asstRow = freshRow;
              asstRow.dataset.replaced = "1";
              return freshRow;
            };
            const r2 = await fetch(`/api/conversations/${encodeURIComponent(cid)}/stream?gen=${encodeURIComponent(state.turnGen)}`, { credentials: "same-origin", signal: ac.signal });
            if (state.activeConvId !== cid || ac.signal.aborted) break;
            if (r2.status === 401) { Agy.showLogin(); return; }
            if (r2.ok && r2.body) {
              term = await consumeSseResponse(r2, cid, asstMsg, null, asstRow, resetOnFirstFrame);
              if (state.activeConvId !== cid || ac.signal.aborted) break;
              if (term === "idle" || term === "stale" || term === "resync") {
                const synced = await api(`/api/conversations/${encodeURIComponent(cid)}`, { signal: ac.signal }).catch(() => null);
                if (state.activeConvId !== cid || ac.signal.aborted) break;
                if (synced?.messages) {
                  state.messages = synced.messages;
                  state.turnGen = Number(synced.gen || state.turnGen);
                  state.queue = synced.queue || [];
                  renderQueueBanner();
                  renderMessages();
                }
                if (term === "resync" && synced?.running) {
                  handingOffToQueue = true;
                  reconnectLiveTurn(cid);
                  return;
                }
              } else if (term) {
                asstMsg.status = term === "error" ? "error" : (term === "cancelled" ? "cancelled" : "done");
                finalizeAssistantRow(asstRow, asstMsg, state.messages.length - 1);
              }
              streamErr = null;
              break;
            }
          } catch (re) {
            if (re.name === "AbortError") throw re;
            streamErr = re;
          }
        }
        if (!term) {
          if (streamErr) throw streamErr;
          throw new Error("Stream disconnected and reconnect attempts failed.");
        }
      } else {
        asstMsg.status = term === "error" ? "error" : (term === "cancelled" ? "cancelled" : "done");
        if (state.activeConvId === cid && !ac.signal.aborted) {
          finalizeAssistantRow(asstRow, asstMsg, state.messages.length - 1);
        }
      }

      if (!ac.signal.aborted && state.activeConvId === cid) {
        updateContextPillFromMessages();
        refreshLiveContext(true);
        if (term !== "cancelled") notifyTurnDone(asstMsg.content);
        refreshStatus();
      }

      if (state.activeConvId === cid && !ac.signal.aborted && term !== "cancelled") {
        let check = null;
        for (let i = 0; i < 3; i++) {
          check = await api(`/api/conversations/${encodeURIComponent(cid)}`, { signal: ac.signal }).catch(() => null);
          if (state.activeConvId !== cid || ac.signal.aborted) break;
          if (check && (check.running || !check.queue?.length)) break;
          await new Promise((r) => setTimeout(r, 400));
          if (state.activeConvId !== cid || ac.signal.aborted) break;
        }
        if (check && state.activeConvId === cid && !ac.signal.aborted) {
          state.queue = check.queue || [];
          if (check.gen != null) state.turnGen = check.gen;
          renderQueueBanner();
          if (check.running) {
            handingOffToQueue = true;
            state.messages = check.messages || [];
            renderMessages();
            reconnectLiveTurn(cid);
          }
        }
      }
    } catch (e) {
      if (e.name !== "AbortError") {
        if (!streamStarted) restoreComposer();
        const errDelta = (asstMsg.content ? "\n\n" : "") + `**Error:** ${e.message}`;
        asstMsg.content += errDelta;
        if (Array.isArray(asstMsg.segments) && asstMsg.segments.length > 0) {
          asstMsg.segments.push({ type: "text", text: errDelta });
        }
        asstMsg.status = "error";
        if (state.activeConvId === cid) {
          const freshRow = renderMessageNode(asstMsg, state.messages.length - 1);
          if (asstRow.isConnected) asstRow.replaceWith(freshRow);
        }
        showToast(e.message, 4500);
      }
    } finally {
      if (!handingOffToQueue && state.abortController === ac) {
        state.abortController = null;
        setStreamingUi(false);
      }
    }
  }

  Object.assign(Agy, {
    appendTerminalOutput,
    hideSlashPopover,
    renderSlashPopover,
    handleSlashCommand,
    sendPrompt,
  });
})();
