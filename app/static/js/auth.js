/* Authentication (WebAuthn Passkeys), Web Push notifications & view lifecycle */
(() => {
  "use strict";
  const Agy = window.Agy;
  const { state, $, api, iconSvg, escapeHtml, showToast, playChime } = Agy;

  function b64uToBuf(b64u) {
    const pad = "=".repeat((4 - (b64u.length % 4)) % 4);
    const bin = atob(b64u.replace(/-/g, "+").replace(/_/g, "/") + pad);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out.buffer;
  }

  function bufToB64u(buf) {
    const bytes = new Uint8Array(buf);
    let bin = "";
    for (const b of bytes) bin += String.fromCharCode(b);
    return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  }

  async function registerPasskey() {
    if (!window.PublicKeyCredential) { showToast("Passkeys not supported on this browser"); return; }
    const devName = await Agy.promptText("Name this passkey device (e.g. Matt's iPhone Face ID):", navigator.platform || "Face ID / Passkey");
    if (!devName) return;
    const currentPassword = await Agy.promptPassword("Confirm your current password to register a passkey:");
    if (!currentPassword) return;
    const body = { current_password: currentPassword };
    if (state.totpEnabled) {
      const code = await Agy.promptText("Enter your 6-digit authenticator (2FA) code:", "", { placeholder: "123456" });
      if (!code || !code.trim()) return;
      body.totp_code = code.trim();
    }
    try {
      const opts = await Agy.typedApi("PasskeyRegBeginReq", "/api/auth/passkey/register/options", body, { method: "POST" });
      opts.challenge = b64uToBuf(opts.challenge);
      opts.user.id = b64uToBuf(opts.user.id);
      if (opts.excludeCredentials) {
        opts.excludeCredentials = opts.excludeCredentials.map((c) => ({ ...c, id: b64uToBuf(c.id) }));
      }
      const cred = await navigator.credentials.create({ publicKey: opts });
      if (!cred) return;
      const payload = {
        id: cred.id,
        rawId: bufToB64u(cred.rawId),
        type: cred.type,
        response: {
          attestationObject: bufToB64u(cred.response.attestationObject),
          clientDataJSON: bufToB64u(cred.response.clientDataJSON),
          transports: cred.response.getTransports ? cred.response.getTransports() : [],
        },
      };
      await api("/api/auth/passkey/register/verify", {
        method: "POST",
        body: JSON.stringify({ name: devName, credential: payload }),
      });
      showToast("Passkey registered! You can now sign in with Face ID / Touch ID.");
      loadPasskeys();
    } catch (e) {
      if (e.name !== "NotAllowedError") showToast(`Passkey error: ${e.message}`, 4500);
    }
  }

  async function loginWithPasskey() {
    if (!window.PublicKeyCredential) { showToast("Passkeys not supported on this browser"); return; }
    $("login-error").classList.add("hidden");
    const username = $("login-user").value.trim();
    try {
      const opts = await api("/api/auth/passkey/login/options", {
        method: "POST",
        body: JSON.stringify({ username }),
      });
      const challengeId = opts.challenge_id;
      delete opts.challenge_id;
      opts.challenge = b64uToBuf(opts.challenge);
      if (opts.allowCredentials) {
        opts.allowCredentials = opts.allowCredentials.map((c) => ({ ...c, id: b64uToBuf(c.id) }));
      }
      const cred = await navigator.credentials.get({ publicKey: opts });
      if (!cred) return;
      const payload = {
        id: cred.id,
        rawId: bufToB64u(cred.rawId),
        type: cred.type,
        response: {
          authenticatorData: bufToB64u(cred.response.authenticatorData),
          clientDataJSON: bufToB64u(cred.response.clientDataJSON),
          signature: bufToB64u(cred.response.signature),
          userHandle: cred.response.userHandle ? bufToB64u(cred.response.userHandle) : null,
        },
      };
      const res = await api("/api/auth/passkey/login/verify", {
        method: "POST",
        body: JSON.stringify({ username, challenge_id: challengeId, credential: payload }),
      });
      state.user = res.username || username || "admin";
      state.role = res.role || "user";
      state.isRoot = Boolean(res.is_root);
      try {
        const me = await api("/api/auth/me");
        if (me?.username) state.user = me.username;
        if (me?.role) state.role = me.role;
        if (typeof me?.is_root === "boolean") state.isRoot = me.is_root;
        if (typeof me?.totp_enabled === "boolean") state.totpEnabled = me.totp_enabled;
        if (typeof me?.gemini_configured === "boolean") state.geminiConfigured = me.gemini_configured;
      } catch {}
      await Agy.bootApp();
    } catch (e) {
      if (e.name !== "NotAllowedError") {
        $("login-error").textContent = e.message;
        $("login-error").classList.remove("hidden");
      }
    }
  }

  let _passkeysSeq = 0;
  async function loadPasskeys() {
    const list = $("passkeys-list");
    if (!list) return;
    const mySeq = ++_passkeysSeq;
    const epoch = Agy.getSessionEpoch?.();
    let data;
    try {
      data = await api("/api/security/passkeys");
    } catch (e) {
      if (mySeq === _passkeysSeq && (epoch == null || Agy.getSessionEpoch?.() === epoch)) {
        showToast(e?.message || "Failed to load passkeys", 4000);
      }
      return;
    }
    if (mySeq !== _passkeysSeq || !state.user || (epoch != null && Agy.getSessionEpoch?.() !== epoch)) return;
    list.innerHTML = "";
    const pks = data.passkeys || [];
    if (!pks.length) {
      list.innerHTML = '<div class="muted small">No passkeys registered yet. Click "+ Register this device" on your iPhone/Mac.</div>';
      return;
    }
    for (const p of pks) {
      const row = document.createElement("div");
      row.className = "session-row";
      row.innerHTML = `
        <div style="min-width:0">
          <div><strong>${iconSvg("lock", "agy-ic-sm")} ${escapeHtml(p.name)}</strong></div>
          <div class="muted small">Added ${new Date(p.created_at * 1000).toLocaleDateString()}${p.last_used_at ? ` · Last used ${new Date(p.last_used_at * 1000).toLocaleDateString()}` : ""}</div>
        </div>
        <button type="button" class="btn btn-danger btn-xs btn-del-pk" aria-label="Remove passkey ${escapeHtml(p.name)}">Remove</button>
      `;
      const delBtn = row.querySelector(".btn-del-pk");
      delBtn.addEventListener("click", async () => {
        delBtn.disabled = true;
        try {
          await api(`/api/security/passkeys/${encodeURIComponent(p.id)}`, { method: "DELETE" });
          showToast("Passkey removed");
          await loadPasskeys();
        } catch (e) {
          showToast(e.message || "Failed to remove passkey", 4500);
          delBtn.disabled = false;
        }
      });
      list.appendChild(row);
    }
  }

  let _statusPollTimer = null;
  let _syncPollTimer = null;
  let _sessionEpoch = 0;

  function teardownApp() {
    _sessionEpoch += 1;
    if (_statusPollTimer) { clearInterval(_statusPollTimer); _statusPollTimer = null; }
    if (_syncPollTimer) { clearInterval(_syncPollTimer); _syncPollTimer = null; }
    if (typeof Agy.stopContextPolling === "function") Agy.stopContextPolling();
    if (typeof Agy.stopOrchPoll === "function") Agy.stopOrchPoll();
    if (typeof Agy.stopOrchTick === "function") Agy.stopOrchTick();
    if (typeof Agy.stopWorkflowPoll === "function") Agy.stopWorkflowPoll();
    if (typeof Agy.stopSubagentInspectorStream === "function") Agy.stopSubagentInspectorStream();
    if (typeof Agy.stopApprovalHeartbeat === "function") Agy.stopApprovalHeartbeat();
    if (typeof Agy.stopStartupProgress === "function") Agy.stopStartupProgress();
    if (typeof Agy.stopCompactionProgress === "function") Agy.stopCompactionProgress(false);
    if (typeof Agy.hideSseReconnectOverlay === "function") Agy.hideSseReconnectOverlay();
    if (typeof Agy.stopLogStream === "function") Agy.stopLogStream();
    if (state.abortController) { try { state.abortController.abort(); } catch {} state.abortController = null; }
    if (typeof Agy.setStreamingUi === "function") Agy.setStreamingUi(false);
    else state.streaming = false;
    if (state.ptyWs) { try { state.ptyWs.close(); } catch {} state.ptyWs = null; }
    if (state.ptyTerm) { try { state.ptyTerm.dispose(); } catch {} state.ptyTerm = null; }
    state.ptyFit = null;
    state.goldenPrefillBusy = false;
    Agy.setGoldenBanner?.(null);
    if (state._llamaSlotsTimer) { clearInterval(state._llamaSlotsTimer); state._llamaSlotsTimer = null; }
  }

  function startAppPolls() {
    const myEpoch = _sessionEpoch;
    if (_statusPollTimer) clearInterval(_statusPollTimer);
    _statusPollTimer = setInterval(() => {
      if (_sessionEpoch !== myEpoch) return;
      if (!state.streaming) Agy.refreshStatus();
    }, 25000);

    if (_syncPollTimer) clearInterval(_syncPollTimer);
    _syncPollTimer = setInterval(() => {
      if (_sessionEpoch !== myEpoch) return;
      const pollCid = state.activeConvId;
      if (document.visibilityState !== "visible" || state.streaming || !pollCid) return;
      api(`/api/conversations/${encodeURIComponent(pollCid)}/approvals`).then((d) => {
        if (_sessionEpoch === myEpoch && state.activeConvId === pollCid && d && d.running && !state.streaming) {
          Agy.reconnectLiveTurn(pollCid);
        }
      }).catch(() => {});
    }, 6000);
  }

  function showLogin() {
    Agy.bumpSessionEpoch?.();
    Agy.dismissOpenDialogs?.();
    teardownApp();
    Agy.purgeSensitiveClientState?.();
    try { navigator.serviceWorker?.controller?.postMessage({ type: "PURGE_CACHE" }); } catch {}
    if ($("login-pass")) $("login-pass").value = "";
    if ($("login-totp")) $("login-totp").value = "";
    $("login-totp-wrap")?.classList.add("hidden");
    $("login-error")?.classList.add("hidden");
    if ($("login-error")) $("login-error").textContent = "";
    document.querySelectorAll(".modal-overlay").forEach((el) => el.classList.add("hidden"));
    ["workflow-list-pop", "floating-agent-pill", "templates-popover", "slash-popover", "tools-drawer", "file-preview", "artifact-viewer"].forEach((id) => {
      $(id)?.classList.add("hidden");
    });
    ["uv-body", "diff-review-body", "sessions-list", "passkeys-list", "totp-qr", "totp-secret-text", "admin-users-list", "admin-db-status-detail", "shared-skills-list", "mcp-table-body", "mcp-scan-dirs-list", "conn-profiles-list", "conn-test-result", "conn-model-datalist", "automations-summary", "automations-body", "docker-list", "preview-name", "preview-content", "artifact-title", "artifact-body", "wf-list-body", "wf-tpl-list", "wf-template-select", "templates-list", "subagents-runs-list", "topbar-conv-title"].forEach((id) => {
      const el = $(id);
      if (el) el.innerHTML = "";
    });
    try {
      if (typeof history !== "undefined" && history.replaceState && window.location?.search?.includes("cid=")) {
        const u = new URL(window.location.href);
        u.searchParams.delete("cid");
        history.replaceState({}, "", u.pathname + (u.search || "") + (u.hash || ""));
      }
    } catch {}
    ["conn-api-key", "conn-extra-headers", "conn-base-url", "conn-strata-host", "conn-lms2-url", "conn-lms-url", "conn-model", "gemini-key-input", "pw-current", "pw-new", "totp-disable-pw", "totp-disable-code", "totp-verify-input", "admin-new-password", "reg-pass", "reg-pass-confirm", "conv-search", "mcp-search", "preview-editor"].forEach((id) => {
      const el = $(id);
      if (el && "value" in el) el.value = "";
    });
    $("login-view").classList.remove("hidden");
    $("app-view").classList.add("hidden");
    $("login-form")?.classList.remove("hidden");
    $("register-form")?.classList.add("hidden");
    $("reg-error")?.classList.add("hidden");
    if ($("btn-toggle-register")) $("btn-toggle-register").textContent = "Create an account";
    $("login-mode-toggle-wrap")?.classList.add("hidden");
    api("/api/auth/config").then((cfg) => {
      const enabled = Boolean(cfg && cfg.registration_enabled);
      state.registrationEnabled = enabled;
      $("login-mode-toggle-wrap")?.classList.toggle("hidden", !enabled);
    }).catch(() => {});
    if (window.PublicKeyCredential) $("btn-passkey-login").classList.remove("hidden");
    $("login-pass")?.focus();
  }

  function showApp() {
    $("login-view").classList.add("hidden");
    $("app-view").classList.remove("hidden");
  }

  function openSidebar() {
    $("sidebar").classList.add("open");
    $("drawer-backdrop").classList.remove("hidden");
  }

  function closeSidebar() {
    $("sidebar").classList.remove("open");
    $("drawer-backdrop").classList.add("hidden");
  }

  function urlBase64ToUint8Array(base64String) {
    const padding = "=".repeat((4 - (base64String.length % 4)) % 4);
    const base64 = (base64String + padding).replace(/-/g, "+").replace(/_/g, "/");
    const rawData = atob(base64);
    return Uint8Array.from([...rawData].map((c) => c.charCodeAt(0)));
  }

  async function refreshPushSubscriptionState() {
    try {
      if ("serviceWorker" in navigator && "PushManager" in window) {
        const reg = await navigator.serviceWorker.ready;
        const sub = await reg.pushManager.getSubscription();
        state.pushSubscribed = Boolean(sub);
      }
    } catch {}
    return state.pushSubscribed;
  }

  async function syncPushUiState() {
    let subscribed = false;
    try {
      if ("serviceWorker" in navigator && "PushManager" in window) {
        const reg = await navigator.serviceWorker.ready;
        const sub = await reg.pushManager.getSubscription();
        subscribed = Boolean(sub);
      }
    } catch {}
    state.pushSubscribed = subscribed;
    const badge = $("push-status-badge");
    const toggleBtn = $("btn-push-toggle");
    if (badge) {
      badge.textContent = subscribed ? "Active" : (state.notifyEnabled ? "Local only" : "Off");
      badge.className = "badge " + (subscribed ? "badge-green" : "");
    }
    if (toggleBtn) {
      toggleBtn.innerHTML = subscribed ? `${iconSvg("bell-off")}Disable Push` : `${iconSvg("bell")}Enable Push`;
    }
    if (subscribed && !state.notifyEnabled) {
      state.notifyEnabled = true;
      localStorage.setItem("agy_notify", "1");
      updateNotifyButton();
    }
    return subscribed;
  }

  async function enableWebPush() {
    if (!("Notification" in window)) {
      showToast("Notifications not supported in this browser", 4000);
      return false;
    }
    const perm = Notification.permission === "granted" ? "granted" : await Notification.requestPermission();
    if (perm !== "granted") {
      showToast("Notification permission denied by browser", 4000);
      return false;
    }
    if ("serviceWorker" in navigator && "PushManager" in window) {
      try {
        const reg = await navigator.serviceWorker.ready;
        let sub = await reg.pushManager.getSubscription();
        if (!sub) {
          const { public_key } = await api("/api/push/vapid-public-key");
          sub = await reg.pushManager.subscribe({
            userVisibleOnly: true,
            applicationServerKey: urlBase64ToUint8Array(public_key),
          });
        }
        const subJson = sub.toJSON();
        await api("/api/push/subscribe", {
          method: "POST",
          body: JSON.stringify({ endpoint: subJson.endpoint, keys: subJson.keys }),
        });
        state.notifyEnabled = true;
        localStorage.setItem("agy_notify", "1");
        updateNotifyButton();
        await syncPushUiState();
        playChime();
        showToast("Push notifications enabled!");
        return true;
      } catch (e) {
        showToast(`Push subscribe fallback (${e.message})`, 4000);
      }
    }
    state.notifyEnabled = true;
    localStorage.setItem("agy_notify", "1");
    updateNotifyButton();
    await syncPushUiState();
    playChime();
    showToast("Browser notifications enabled");
    return true;
  }

  async function disableWebPush() {
    try {
      if ("serviceWorker" in navigator && "PushManager" in window) {
        const reg = await navigator.serviceWorker.ready;
        const sub = await reg.pushManager.getSubscription();
        if (sub) {
          await api("/api/push/unsubscribe", { method: "POST", body: JSON.stringify({ endpoint: sub.endpoint }) }).catch(() => {});
          await sub.unsubscribe().catch(() => {});
        }
      }
    } catch {}
    state.notifyEnabled = false;
    localStorage.setItem("agy_notify", "0");
    updateNotifyButton();
    await syncPushUiState();
    showToast("Push notifications disabled");
  }

  function updateNotifyButton() {
    const btn = $("btn-notify");
    btn.dataset.notifyState = state.notifyEnabled ? "on" : "off";
    btn.setAttribute("aria-pressed", state.notifyEnabled ? "true" : "false");
    btn.innerHTML = state.notifyEnabled ? iconSvg("bell", "agy-ic-md") : iconSvg("bell-off", "agy-ic-md");
    btn.classList.toggle("active", state.notifyEnabled);
  }

  Object.assign(Agy, {
    b64uToBuf,
    bufToB64u,
    registerPasskey,
    loginWithPasskey,
    loadPasskeys,
    teardownApp,
    startAppPolls,
    showLogin,
    showApp,
    openSidebar,
    closeSidebar,
    refreshPushSubscriptionState,
    syncPushUiState,
    enableWebPush,
    disableWebPush,
    updateNotifyButton,
  });
})();
