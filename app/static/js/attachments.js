/* File uploads, attachment badges, preview viewer modal & dropped conversation context */
(() => {
  "use strict";
  const Agy = window.Agy;
  const { state, $, api, iconSvg, escapeHtml, showToast } = Agy;

  function addContextConversation(convObj) {
    if (!convObj || !convObj.id) return false;
    if (convObj.id === state.activeConvId) {
      showToast("Drop a different conversation to reuse it as context");
      return false;
    }
    if (state.contextConversations.some((c) => c.id === convObj.id)) {
      showToast("Conversation already attached as context");
      return false;
    }
    if (state.contextConversations.length >= 5) {
      showToast("Up to 5 conversations can be attached at once");
      return false;
    }
    state.contextConversations.push({ id: convObj.id, title: convObj.title || "Conversation" });
    renderAttachments();
    showToast(`Attached context: ${convObj.title || convObj.id}`);
    return true;
  }

  function getUploadBadgeInfo(name) {
    const base = String(name || "").trim().split("/").pop().toLowerCase();
    const ext = base.includes(".") ? base.split(".").pop() : "";
    if (ext === "pdf") return { label: "PDF", cls: "ub-pdf", isImage: false };
    if (["doc", "docx", "odt", "rtf"].includes(ext)) return { label: "DOC", cls: "ub-doc", isImage: false };
    if (["xls", "xlsx", "ods"].includes(ext)) return { label: "XLS", cls: "ub-xls", isImage: false };
    if (["csv", "tsv"].includes(ext)) return { label: ext.toUpperCase(), cls: "ub-xls", isImage: false };
    if (["ppt", "pptx", "odp", "key"].includes(ext)) return { label: "PPT", cls: "ub-ppt", isImage: false };
    if (["png", "jpg", "jpeg", "webp", "gif", "bmp", "ico"].includes(ext)) return { label: "IMG", cls: "ub-default", isImage: true };
    if (["py", "pyi", "ipynb"].includes(ext)) return { label: "PY", cls: "ub-py", isImage: false };
    if (["js", "mjs", "cjs", "jsx"].includes(ext)) return { label: "JS", cls: "ub-js", isImage: false };
    if (["ts", "tsx"].includes(ext)) return { label: "TS", cls: "ub-ts", isImage: false };
    if (["html", "htm", "xml", "svg"].includes(ext)) return { label: ext === "svg" ? "SVG" : "HTML", cls: "ub-html", isImage: false };
    if (["css", "scss", "sass", "less"].includes(ext)) return { label: "CSS", cls: "ub-css", isImage: false };
    if (["json", "jsonc", "jsonl"].includes(ext)) return { label: "JSON", cls: "ub-json", isImage: false };
    if (["sh", "bash", "zsh", "fish", "ps1"].includes(ext)) return { label: "SH", cls: "ub-sh", isImage: false };
    if (["sql", "db", "sqlite", "sqlite3"].includes(ext)) return { label: "SQL", cls: "ub-sql", isImage: false };
    if (["yml", "yaml", "toml", "ini", "cfg", "conf", "env"].includes(ext) || base.startsWith(".env")) return { label: "YML", cls: "ub-cfg", isImage: false };
    if (base === "dockerfile" || base.startsWith("dockerfile.") || base.startsWith("docker-compose")) return { label: "DKR", cls: "ub-docker", isImage: false };
    if (["md", "mdx", "rst", "txt", "log"].includes(ext)) return { label: ext === "txt" ? "TXT" : "MD", cls: "ub-md", isImage: false };
    if (["go", "rs", "c", "cpp", "cc", "h", "hpp", "java", "kt", "rb", "php", "swift", "cs"].includes(ext)) return { label: ext.toUpperCase().slice(0, 4), cls: "ub-code", isImage: false };
    if (["zip", "tar", "gz", "tgz", "7z", "rar"].includes(ext)) return { label: "ZIP", cls: "ub-zip", isImage: false };
    return { label: (ext ? ext.toUpperCase().slice(0, 4) : "FILE"), cls: "ub-default", isImage: false };
  }

  let _activeUploadViewerUrl = "";
  let _activeUploadViewerName = "";

  async function openUploadViewer(fileMeta) {
    const modal = $("upload-viewer-modal");
    const body = $("uv-body");
    const badgeEl = $("uv-badge");
    const titleEl = $("uv-title");
    const metaEl = $("uv-meta");
    if (!modal || !body) return;

    const name = fileMeta.name || "Uploaded file";
    const info = getUploadBadgeInfo(name);
    if (badgeEl) {
      badgeEl.textContent = info.label;
      badgeEl.className = `upload-badge ${info.cls}`;
    }
    if (titleEl) titleEl.textContent = name;
    if (metaEl) metaEl.textContent = fileMeta.size ? (fileMeta.size >= 1048576 ? (fileMeta.size / 1048576).toFixed(1) + " MB" : Math.ceil(fileMeta.size / 1024) + " KB") : "";

    const storedName = fileMeta.stored_name || (fileMeta.path ? String(fileMeta.path).split("/").pop() : "");
    const directUrl = fileMeta.url || fileMeta.preview_url || (storedName ? `/api/uploads/${encodeURIComponent(storedName)}` : "");
    _activeUploadViewerUrl = directUrl;
    _activeUploadViewerName = name;

    body.innerHTML = '<div class="muted small" style="padding:18px;">Loading file preview…</div>';
    modal.classList.remove("hidden");

    let preview = null;
    if (storedName) {
      try {
        preview = await api(`/api/uploads/${encodeURIComponent(storedName)}/preview`);
      } catch {}
    }

    const isPdf = Boolean(preview?.is_pdf || fileMeta.is_pdf || info.label === "PDF");
    const isImage = Boolean(preview?.is_image || fileMeta.is_image || info.isImage);
    const url = preview?.url || directUrl;
    if (preview?.size && metaEl) {
      metaEl.textContent = preview.size >= 1048576 ? `${(preview.size / 1048576).toFixed(1)} MB` : `${Math.ceil(preview.size / 1024)} KB`;
    }
    if (url) _activeUploadViewerUrl = url;

    if (isPdf && url) {
      body.innerHTML = `<iframe class="uv-pdf-frame" src="${escapeHtml(url)}" title="${escapeHtml(name)}"></iframe>`;
    } else if (isImage && url) {
      body.innerHTML = `<img class="uv-img" src="${escapeHtml(url)}" alt="${escapeHtml(name)}" />`;
    } else {
      const content = (preview && typeof preview.content === "string" && preview.content) || fileMeta.text || "";
      if (content) {
        body.innerHTML = `<pre class="uv-code">${escapeHtml(content)}</pre>`;
      } else {
        body.innerHTML = `<div class="muted small" style="padding:20px;">Binary file preview unavailable. Click Download to view locally.</div>`;
      }
    }
  }

  function downloadActiveUpload() {
    if (_activeUploadViewerUrl) {
      Agy.downloadViaFetch(_activeUploadViewerUrl, _activeUploadViewerName || "download");
    }
  }

  function parseUserMessageAttachments(rawText) {
    let text = String(rawText || "");
    const files = [];
    text = text.replace(/\[Attached file:\s*([^\]]+?)\s*\(([^)]+)\)\]\s*```[\s\S]*?```/g, (_m, fname, fpath) => {
      const cleanPath = String(fpath || "").trim();
      const stored = cleanPath.split("/").pop() || "";
      files.push({
        name: String(fname || stored).trim(),
        path: cleanPath,
        stored_name: stored,
        url: stored ? `/api/uploads/${encodeURIComponent(stored)}` : "",
      });
      return "";
    });
    text = text.replace(/\[Attached binary file:\s*([^\]]+?)\s+saved at\s+([^\]]+)\]/g, (_m, fname, fpath) => {
      const cleanPath = String(fpath || "").trim();
      const stored = cleanPath.split("/").pop() || "";
      files.push({
        name: String(fname || stored).trim(),
        path: cleanPath,
        stored_name: stored,
        url: stored ? `/api/uploads/${encodeURIComponent(stored)}` : "",
      });
      return "";
    });
    return { cleanText: text.trim(), files };
  }

  function renderAttachments() {
    const box = $("attach-chips");
    box.innerHTML = "";
    const total = state.attachments.length + state.contextConversations.length;
    if (!total) { box.classList.add("hidden"); return; }
    box.classList.remove("hidden");
    state.contextConversations.forEach((c, idx) => {
      const chip = document.createElement("span");
      chip.className = "attach-chip conv-ctx-chip";
      chip.dataset.convContextId = c.id;
      chip.innerHTML = `<span>${iconSvg("message", "agy-ic-xs")} Context: ${escapeHtml(c.title)}</span><button type="button" title="Remove context">✕</button>`;
      chip.querySelector("button").addEventListener("click", () => {
        state.contextConversations.splice(idx, 1);
        renderAttachments();
      });
      box.appendChild(chip);
    });
    state.attachments.forEach((a, idx) => {
      const card = document.createElement("div");
      card.className = "attach-chip upload-card";
      const info = getUploadBadgeInfo(a.name);
      const badgeHtml = (a.is_image && (a.preview_url || a.url))
        ? `<img class="upload-card-thumb" src="${escapeHtml(a.preview_url || a.url)}" alt="" />`
        : `<span class="upload-badge ${info.cls}">${escapeHtml(info.label)}</span>`;
      card.innerHTML = `${badgeHtml}<span class="upload-card-name" title="${escapeHtml(a.name)}">${escapeHtml(a.name)}</span><button type="button" class="upload-card-remove" title="Remove" aria-label="Remove attachment">✕</button>`;
      card.addEventListener("click", (ev) => {
        if (ev.target.closest(".upload-card-remove")) return;
        openUploadViewer(a);
      });
      card.querySelector(".upload-card-remove").addEventListener("click", (ev) => {
        ev.stopPropagation();
        state.attachments.splice(idx, 1);
        renderAttachments();
      });
      box.appendChild(card);
    });
  }

  async function uploadAttachments(files) {
    for (const file of files) {
      const fd = new FormData();
      fd.append("file", file);
      try {
        const res = await api("/api/uploads", { method: "POST", body: fd });
        state.attachments.push(res);
      } catch (e) { showToast(`Upload failed (${file.name}): ${e.message}`); }
    }
    renderAttachments();
  }

  Object.assign(Agy, {
    addContextConversation,
    getUploadBadgeInfo,
    openUploadViewer,
    downloadActiveUpload,
    parseUserMessageAttachments,
    renderAttachments,
    uploadAttachments,
  });
})();
