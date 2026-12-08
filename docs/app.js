import { DEFAULT_GOOGLE_CLIENT_ID, SYNC_FOLDER_NAME } from "./config.js";
import {
  clearPdfCache,
  getCachedPdf,
  getDriveIndex,
  getPdfCacheStats,
  saveCachedPdf,
} from "./cache_idb.js";
import {
  buildTreeFromIndex,
  clearStoredSession,
  downloadDriveFileWithProgress,
  getSavedClientId,
  getValidToken,
  isSessionValid,
  loadStoredSession,
  requestGoogleAccessToken,
  saveClientId,
  syncDriveAndSaveIndex,
} from "./drive_pwa.js";

(() => {
  "use strict";

  const state = {
    tree: null,
    openFolders: new Set(),
    convertingIds: new Map(), // drive_id -> progress label
    searchQuery: "",
    clientId: getSavedClientId(DEFAULT_GOOGLE_CLIENT_ID),
  };

  // =========================================================================
  // Web Worker (Rust Wasm + sql.js)
  // =========================================================================

  let worker = null;
  let nextTaskId = 1;
  const pendingWorkerTasks = new Map();

  function getWorker() {
    if (worker) return worker;
    worker = new Worker("./worker.js");
    worker.onmessage = (ev) => {
      const { id, ok, error, ...payload } = ev.data;
      const pending = pendingWorkerTasks.get(id);
      if (!pending) return;
      pendingWorkerTasks.delete(id);
      if (ok) pending.resolve(payload);
      else pending.reject(new Error(error || "Erreur Wasm Worker"));
    };
    worker.onerror = (ev) => {
      for (const pending of pendingWorkerTasks.values()) {
        pending.reject(new Error(ev.message || "Worker planté"));
      }
      pendingWorkerTasks.clear();
      worker = null;
    };
    return worker;
  }

  function runWorkerTask(type, msg, transfer = []) {
    return new Promise((resolve, reject) => {
      const id = nextTaskId++;
      pendingWorkerTasks.set(id, { resolve, reject });
      getWorker().postMessage({ id, type, ...msg }, transfer);
    });
  }

  async function inspectZipInWorker(arrayBuffer, mimeType) {
    const res = await runWorkerTask(
      "INSPECT_ZIP",
      { buffer: arrayBuffer, mimeType },
      [arrayBuffer]
    );
    return res.result;
  }

  async function convertDbfileInWorker(arrayBuffer, fileName, title) {
    return runWorkerTask(
      "CONVERT_DBFILE",
      { buffer: arrayBuffer, fileName, title },
      [arrayBuffer]
    );
  }

  // =========================================================================
  // Références DOM
  // =========================================================================

  const els = {
    syncFolderBadge: document.getElementById("syncFolderBadge"),
    userChip: document.getElementById("userChip"),
    onlineDot: document.getElementById("onlineDot"),
    userEmail: document.getElementById("userEmail"),
    logoutBtn: document.getElementById("logoutBtn"),
    settingsBtn: document.getElementById("settingsBtn"),
    refreshBtn: document.getElementById("refreshBtn"),
    refreshIcon: document.getElementById("refreshIcon"),
    offlineBanner: document.getElementById("offlineBanner"),
    reconnectBanner: document.getElementById("reconnectBanner"),
    bannerLoginBtn: document.getElementById("bannerLoginBtn"),
    authCard: document.getElementById("authCard"),
    missingClientIdBlock: document.getElementById("missingClientIdBlock"),
    currentOriginBox: document.getElementById("currentOriginBox"),
    clientIdForm: document.getElementById("clientIdForm"),
    clientIdInput: document.getElementById("clientIdInput"),
    readyToLoginBlock: document.getElementById("readyToLoginBlock"),
    loginBtn: document.getElementById("loginBtn"),
    loadingState: document.getElementById("loadingState"),
    loadingTitle: document.getElementById("loadingTitle"),
    errorCard: document.getElementById("errorCard"),
    errorMessage: document.getElementById("errorMessage"),
    retryTreeBtn: document.getElementById("retryTreeBtn"),
    errorAuthBtn: document.getElementById("errorAuthBtn"),
    explorerView: document.getElementById("explorerView"),
    searchInput: document.getElementById("searchInput"),
    statsLabel: document.getElementById("statsLabel"),
    expandAllBtn: document.getElementById("expandAllBtn"),
    collapseAllBtn: document.getElementById("collapseAllBtn"),
    treeContainer: document.getElementById("treeContainer"),
    emptySearchState: document.getElementById("emptySearchState"),
    settingsModal: document.getElementById("settingsModal"),
    closeSettingsBtn: document.getElementById("closeSettingsBtn"),
    modalClientIdInput: document.getElementById("modalClientIdInput"),
    modalOriginLabel: document.getElementById("modalOriginLabel"),
    cacheStatsText: document.getElementById("cacheStatsText"),
    clearCacheBtn: document.getElementById("clearCacheBtn"),
    saveSettingsBtn: document.getElementById("saveSettingsBtn"),
    toastContainer: document.getElementById("toastContainer"),
  };

  // =========================================================================
  // Utilitaires
  // =========================================================================

  function showView(viewName) {
    els.authCard.classList.toggle("hidden", viewName !== "auth");
    els.loadingState.classList.toggle("hidden", viewName !== "loading");
    els.errorCard.classList.toggle("hidden", viewName !== "error");
    els.explorerView.classList.toggle("hidden", viewName !== "explorer");
  }

  function showToast(message, type = "success", durationMs = 4200) {
    const toast = document.createElement("div");
    toast.className = `toast toast-${type}`;
    toast.textContent = message;
    els.toastContainer.appendChild(toast);
    setTimeout(() => {
      toast.style.opacity = "0";
      toast.style.transition = "opacity 0.25s ease";
      setTimeout(() => toast.remove(), 260);
    }, durationMs);
  }

  function formatBytes(bytes) {
    if (!bytes || bytes <= 0) return "";
    if (bytes < 1024 * 1024) return `${Math.max(1, Math.round(bytes / 1024))} Ko`;
    return `${(bytes / (1024 * 1024)).toFixed(1).replace(".", ",")} Mo`;
  }

  function sanitizeFilename(name, fallback = "notein_document") {
    const cleaned = String(name || "")
      .replace(/[<>:"/\\|?*\x00-\x1f]/g, "_")
      .replace(/^[.\s]+|[.\s]+$/g, "");
    return cleaned || fallback;
  }

  function escapeHtml(str) {
    return String(str)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function updateOnlineIndicators() {
    const online = navigator.onLine;
    els.offlineBanner.classList.toggle("hidden", online);
    els.onlineDot.classList.toggle("offline", !online);
  }

  function updateTopbarAuthState() {
    const session = loadStoredSession();
    const hasToken = isSessionValid(session);
    const hasEmail = Boolean(session?.email);

    els.userChip.classList.toggle("hidden", !hasToken && !hasEmail);
    els.refreshBtn.classList.toggle("hidden", !state.clientId);

    if (hasToken || hasEmail) {
      els.userEmail.textContent = session?.email || "Connecté";
    }
    els.reconnectBanner.classList.toggle(
      "hidden",
      !state.tree || hasToken || !navigator.onLine
    );
  }

  function renderAuthView() {
    const hasId = Boolean(state.clientId);
    els.missingClientIdBlock.classList.toggle("hidden", hasId);
    els.readyToLoginBlock.classList.toggle("hidden", !hasId);
    els.currentOriginBox.textContent = window.location.origin;
    showView("auth");
  }

  // =========================================================================
  // Initialisation & Synchronisation
  // =========================================================================

  async function initApp() {
    els.syncFolderBadge.textContent = `Mon Drive / ${SYNC_FOLDER_NAME}`;
    updateOnlineIndicators();
    updateTopbarAuthState();

    // Service Worker PWA
    if ("serviceWorker" in navigator) {
      navigator.serviceWorker.register("./sw.js").catch(() => {});
    }

    // Affichage instantané depuis le cache IndexedDB (< 15 ms)
    const cachedIndex = await getDriveIndex();
    if (cachedIndex && cachedIndex.items && Object.keys(cachedIndex.items).length > 0) {
      state.tree = await buildTreeFromIndex(cachedIndex);
      if (state.tree.root_folders.length <= 6) {
        for (const f of state.tree.root_folders) state.openFolders.add(f.id);
      }
      renderExplorer();
      showView("explorer");
      updateTopbarAuthState();

      // Si un jeton valide existe et qu'on est en ligne, rafraîchir en silence
      if (navigator.onLine && isSessionValid(loadStoredSession())) {
        syncLiveTree(false);
      }
      return;
    }

    if (!state.clientId) {
      renderAuthView();
      return;
    }

    if (isSessionValid(loadStoredSession()) && navigator.onLine) {
      await syncLiveTree(true);
    } else {
      renderAuthView();
    }
  }

  async function syncLiveTree(showSpinnerOnEmpty = true) {
    if (!state.clientId) {
      renderAuthView();
      return;
    }
    if (!state.tree && showSpinnerOnEmpty) {
      els.loadingTitle.textContent = "Synchronisation avec Google Drive…";
      showView("loading");
    }
    els.refreshBtn.disabled = true;
    els.refreshIcon.classList.add("spinning");

    try {
      const token = await getValidToken(state.clientId);
      const nextIndex = await syncDriveAndSaveIndex(token, inspectZipInWorker);
      const isFirstLoad = !state.tree;
      state.tree = await buildTreeFromIndex(nextIndex);

      if (isFirstLoad && state.tree.root_folders.length <= 6) {
        for (const f of state.tree.root_folders) state.openFolders.add(f.id);
      }

      renderExplorer();
      showView("explorer");
      updateTopbarAuthState();

      if (showSpinnerOnEmpty || nextIndex.last_sync_bytes > 0) {
        const kb = Math.round((nextIndex.last_sync_bytes || 0) / 1024);
        showToast(
          kb > 0
            ? `Arborescence actualisée (${kb} Ko de dossiers lus).`
            : "Arborescence à jour (0 octet téléchargé).",
          "success"
        );
      }
    } catch (err) {
      if (err?.code === "AUTH_EXPIRED") {
        updateTopbarAuthState();
        if (!state.tree) renderAuthView();
        else showToast(err.message, "error");
        return;
      }
      if (!state.tree) {
        els.errorMessage.textContent = err.message;
        showView("error");
      } else {
        showToast(err.message, "error", 5500);
      }
    } finally {
      els.refreshBtn.disabled = false;
      els.refreshIcon.classList.remove("spinning");
    }
  }

  async function handleInteractiveLogin() {
    if (!state.clientId) {
      renderAuthView();
      return;
    }
    els.loginBtn.disabled = true;
    els.bannerLoginBtn.disabled = true;
    els.loginBtn.innerHTML =
      `<span class="spinner" style="border-top-color:#fff;border-color:rgba(255,255,255,0.3)"></span>` +
      `<span>Connexion Google…</span>`;
    try {
      await requestGoogleAccessToken(state.clientId, true);
      updateTopbarAuthState();
      showToast("Connecté à Google Drive !", "success");
      await syncLiveTree(!state.tree);
    } catch (err) {
      showToast(err.message, "error", 6000);
    } finally {
      els.loginBtn.disabled = false;
      els.bannerLoginBtn.disabled = false;
      els.loginBtn.innerHTML = `<span>Se connecter à Google Drive</span>`;
    }
  }

  function handleLogout() {
    clearStoredSession();
    updateTopbarAuthState();
    showToast("Session Google déconnectée.", "success");
    if (!state.tree) renderAuthView();
  }

  // =========================================================================
  // Rendu de l'arborescence
  // =========================================================================

  function filterFolder(folder, query) {
    if (folder.title.toLowerCase().includes(query)) {
      return { ...folder, _forceOpen: true };
    }
    const matchingSubfolders = [];
    for (const sub of folder.subfolders) {
      const filtered = filterFolder(sub, query);
      if (filtered) matchingSubfolders.push(filtered);
    }
    const matchingNotes = folder.notes.filter((n) =>
      n.title.toLowerCase().includes(query)
    );
    if (matchingSubfolders.length > 0 || matchingNotes.length > 0) {
      return {
        ...folder,
        subfolders: matchingSubfolders,
        notes: matchingNotes,
        _forceOpen: true,
      };
    }
    return null;
  }

  function renderExplorer() {
    if (!state.tree) return;
    const { stats } = state.tree;
    const parts = [
      `${stats.total_folders} dossier${stats.total_folders > 1 ? "s" : ""}`,
      `${stats.total_notes} note${stats.total_notes > 1 ? "s" : ""}`,
    ];
    if (stats.cached_pdfs > 0) {
      parts.push(`${stats.cached_pdfs} en cache`);
    }
    els.statsLabel.textContent = parts.join(" · ");

    const q = state.searchQuery.trim().toLowerCase();
    let foldersToRender = state.tree.root_folders;
    let rootNotesToRender = state.tree.root_notes;

    if (q) {
      foldersToRender = state.tree.root_folders
        .map((f) => filterFolder(f, q))
        .filter(Boolean);
      rootNotesToRender = state.tree.root_notes.filter((n) =>
        n.title.toLowerCase().includes(q)
      );
    }

    els.treeContainer.innerHTML = "";
    const totalVisible = foldersToRender.length + rootNotesToRender.length;
    els.treeContainer.classList.toggle("hidden", totalVisible === 0);
    els.emptySearchState.classList.toggle("hidden", totalVisible > 0);
    if (totalVisible === 0) return;

    const frag = document.createDocumentFragment();
    for (const folder of foldersToRender) {
      frag.appendChild(createFolderElement(folder, Boolean(q)));
    }
    if (rootNotesToRender.length > 0) {
      if (foldersToRender.length > 0) {
        const div = document.createElement("div");
        div.className = "section-divider";
        div.textContent = "Notes à la racine";
        frag.appendChild(div);
      }
      for (const note of rootNotesToRender) {
        frag.appendChild(createNoteElement(note));
      }
    }
    els.treeContainer.appendChild(frag);
  }

  function createFolderElement(folder, isSearching) {
    const block = document.createElement("div");
    const isOpen = isSearching
      ? Boolean(folder._forceOpen)
      : state.openFolders.has(folder.id);
    block.className = `folder-block${isOpen ? " open" : ""}`;
    block.setAttribute("role", "treeitem");
    block.setAttribute("aria-expanded", String(isOpen));

    const row = document.createElement("div");
    row.className = "folder-row";
    row.innerHTML = `
      <svg class="chevron" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
        <polyline points="9 18 15 12 9 6" />
      </svg>
      <svg class="folder-icon-svg" viewBox="0 0 24 24" fill="${escapeHtml(folder.color_hex)}" aria-hidden="true">
        <path d="M2 6a2 2 0 0 1 2-2h5.2a2 2 0 0 1 1.56.75L12.3 6.5H20a2 2 0 0 1 2 2v9.5a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6z" />
      </svg>
      <span class="folder-title" title="${escapeHtml(folder.title)}">${escapeHtml(folder.title)}</span>
      <span class="folder-count">${folder.note_count}</span>
    `;

    row.addEventListener("click", () => {
      const nowOpen = !block.classList.contains("open");
      block.classList.toggle("open", nowOpen);
      block.setAttribute("aria-expanded", String(nowOpen));
      if (!isSearching) {
        if (nowOpen) state.openFolders.add(folder.id);
        else state.openFolders.delete(folder.id);
      }
    });

    const children = document.createElement("div");
    children.className = "folder-children";
    children.setAttribute("role", "group");

    for (const sub of folder.subfolders) {
      children.appendChild(createFolderElement(sub, isSearching));
    }
    for (const note of folder.notes) {
      children.appendChild(createNoteElement(note));
    }
    if (folder.subfolders.length === 0 && folder.notes.length === 0) {
      const empty = document.createElement("div");
      empty.className = "note-meta";
      empty.style.padding = "8px 12px";
      empty.textContent = "Dossier vide";
      children.appendChild(empty);
    }

    block.appendChild(row);
    block.appendChild(children);
    return block;
  }

  function createNoteElement(note) {
    const progressText = state.convertingIds.get(note.drive_id);
    const isConverting = progressText !== undefined;
    const row = document.createElement("div");
    row.className = `note-row${isConverting ? " converting" : ""}`;
    row.dataset.driveId = note.drive_id;
    row.setAttribute("role", "treeitem");

    const metaParts = ["Notein"];
    if (note.total_pages > 0) metaParts.push(`${note.total_pages} p.`);
    const sizeStr = formatBytes(note.size_bytes);
    if (sizeStr) metaParts.push(sizeStr);

    const iconClass = note.has_embedded_pdf ? "is-pdf" : "is-notebook";
    const iconSvg = `<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/><line x1="16" y1="13" x2="8" y2="13"/><line x1="16" y1="17" x2="8" y2="17"/></svg>`;

    const cacheHtml = note.is_cached_pdf
      ? `<span class="cache-badge">En cache ⚡</span>`
      : "";

    const btnHtml = isConverting
      ? `<button class="convert-btn" disabled><span class="spinner"></span><span>${escapeHtml(progressText)}</span></button>`
      : `<button class="convert-btn" type="button">
           <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
             <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/>
             <polyline points="7 10 12 15 17 10"/>
             <line x1="12" y1="15" x2="12" y2="3"/>
           </svg>
           <span>PDF</span>
         </button>`;

    const shareHtml =
      note.is_cached_pdf && typeof navigator.share === "function"
        ? `<button class="share-btn" type="button" title="Partager / Ouvrir avec…" aria-label="Partager le PDF">
             <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
               <circle cx="18" cy="5" r="3"/><circle cx="6" cy="12" r="3"/><circle cx="18" cy="19" r="3"/>
               <line x1="8.59" y1="13.51" x2="15.42" y2="17.49"/>
               <line x1="15.41" y1="6.51" x2="8.59" y2="10.49"/>
             </svg>
           </button>`
        : "";

    row.innerHTML = `
      <div class="note-icon ${iconClass}" aria-hidden="true">${iconSvg}</div>
      <div class="note-info">
        <div class="note-title" title="${escapeHtml(note.title)}">${escapeHtml(note.title)}</div>
        <div class="note-meta">${escapeHtml(metaParts.join(" · "))}</div>
      </div>
      <div class="note-actions">
        ${cacheHtml}
        ${shareHtml}
        ${btnHtml}
      </div>
    `;

    const shareBtn = row.querySelector(".share-btn");
    if (shareBtn) {
      shareBtn.addEventListener("click", (ev) => {
        ev.stopPropagation();
        handleNoteAction(note, true);
      });
    }

    row.addEventListener("click", (ev) => {
      ev.stopPropagation();
      if (!state.convertingIds.has(note.drive_id)) {
        handleNoteAction(note, false);
      }
    });

    return row;
  }

  // =========================================================================
  // Téléchargement / Conversion Wasm + Envoi vers lecteur PDF Android
  // =========================================================================

  function triggerPdfDownload(blob, filename) {
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = filename;
    document.body.appendChild(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 15_000);
  }

  async function trySharePdf(blob, filename) {
    const file = new File([blob], filename, { type: "application/pdf" });
    if (navigator.canShare && navigator.canShare({ files: [file] })) {
      await navigator.share({ files: [file], title: filename });
      return true;
    }
    return false;
  }

  function markNoteAsCachedInTree(driveId, filename) {
    let wasCached = false;
    function walk(folders, notes) {
      for (const n of notes) {
        if (n.drive_id === driveId) {
          wasCached = Boolean(n.is_cached_pdf);
          n.is_cached_pdf = true;
          n.cached_filename = filename;
        }
      }
      for (const f of folders) walk(f.subfolders, f.notes);
    }
    if (state.tree) {
      walk(state.tree.root_folders, state.tree.root_notes);
      if (!wasCached) {
        state.tree.stats.cached_pdfs = (state.tree.stats.cached_pdfs || 0) + 1;
      }
    }
  }

  function updateRowButtonText(driveId, label) {
    state.convertingIds.set(driveId, label);
    const row = els.treeContainer.querySelector(
      `.note-row[data-drive-id="${CSS.escape(driveId)}"]`
    );
    if (row) {
      const span = row.querySelector(".convert-btn span:last-child");
      if (span) span.textContent = label;
    }
  }

  async function handleNoteAction(note, preferShare = false) {
    const tStart = performance.now();
    state.convertingIds.set(note.drive_id, "Vérif…");
    renderExplorer();

    try {
      const cached = await getCachedPdf(note.drive_id);
      if (cached && cached.blob && cached.modified_time === note.modified_time) {
        if (preferShare) {
          const shared = await trySharePdf(cached.blob, cached.filename).catch(() => false);
          if (!shared) triggerPdfDownload(cached.blob, cached.filename);
        } else {
          triggerPdfDownload(cached.blob, cached.filename);
        }
        const ms = Math.max(1, Math.round(performance.now() - tStart));
        showToast(`⚡ ${cached.filename} prêt depuis le cache (${ms} ms)`, "success");
        return;
      }

      if (!navigator.onLine) {
        throw new Error("Appareil hors ligne : cette note n'est pas encore en cache.");
      }

      const token = await getValidToken(state.clientId);
      updateRowButtonText(note.drive_id, "0 %");

      const dbfileBuf = await downloadDriveFileWithProgress(
        token,
        note.drive_id,
        note.size_bytes,
        (loaded, total) => {
          if (total > 0) {
            const pct = Math.min(99, Math.round((loaded * 100) / total));
            updateRowButtonText(note.drive_id, `${pct} %`);
          } else {
            updateRowButtonText(note.drive_id, formatBytes(loaded));
          }
        }
      );

      updateRowButtonText(note.drive_id, "Wasm…");
      const conv = await convertDbfileInWorker(
        dbfileBuf,
        note.drive_name || "document.dbfile",
        note.title
      );

      const pdfBlob = new Blob([conv.pdfBytes], { type: "application/pdf" });
      const filename = `${sanitizeFilename(conv.title || note.title)}.pdf`;

      await saveCachedPdf({
        drive_id: note.drive_id,
        modified_time: note.modified_time,
        filename,
        title: conv.title || note.title,
        blob: pdfBlob,
        size_bytes: pdfBlob.size,
        converted_at: new Date().toISOString(),
      });

      markNoteAsCachedInTree(note.drive_id, filename);

      if (preferShare) {
        const shared = await trySharePdf(pdfBlob, filename).catch(() => false);
        if (!shared) triggerPdfDownload(pdfBlob, filename);
      } else {
        triggerPdfDownload(pdfBlob, filename);
      }

      const totalMs = Math.round(performance.now() - tStart);
      const durStr =
        totalMs < 1000
          ? `${totalMs} ms`
          : `${(totalMs / 1000).toFixed(1).replace(".", ",")} s`;
      showToast(
        `✓ ${filename} converti en Wasm (${conv.durationMs} ms · total ${durStr})`,
        "success"
      );
    } catch (err) {
      if (err?.code === "AUTH_EXPIRED") {
        updateTopbarAuthState();
      }
      showToast(err.message, "error", 6000);
    } finally {
      state.convertingIds.delete(note.drive_id);
      renderExplorer();
    }
  }

  // =========================================================================
  // Modale Réglages & Événements
  // =========================================================================

  async function openSettingsModal() {
    els.modalClientIdInput.value = state.clientId;
    els.modalOriginLabel.textContent = window.location.origin;
    const stats = await getPdfCacheStats();
    els.cacheStatsText.textContent = `${stats.count} PDF en cache · ${formatBytes(stats.totalBytes) || "0 Ko"}`;
    els.settingsModal.classList.remove("hidden");
  }

  function closeSettingsModal() {
    els.settingsModal.classList.add("hidden");
  }

  els.clientIdForm.addEventListener("submit", (ev) => {
    ev.preventDefault();
    const val = saveClientId(els.clientIdInput.value);
    if (!val) return;
    state.clientId = val;
    updateTopbarAuthState();
    renderAuthView();
    showToast("Client ID enregistré sur cet appareil.", "success");
  });

  els.settingsBtn.addEventListener("click", openSettingsModal);
  els.closeSettingsBtn.addEventListener("click", closeSettingsModal);
  els.settingsModal.addEventListener("click", (ev) => {
    if (ev.target === els.settingsModal) closeSettingsModal();
  });

  els.saveSettingsBtn.addEventListener("click", () => {
    state.clientId = saveClientId(els.modalClientIdInput.value);
    closeSettingsModal();
    updateTopbarAuthState();
    if (!state.tree) renderAuthView();
    showToast("Réglages enregistrés.", "success");
  });

  els.clearCacheBtn.addEventListener("click", async () => {
    await clearPdfCache();
    if (state.tree) {
      state.tree = await buildTreeFromIndex(await getDriveIndex());
      renderExplorer();
    }
    els.cacheStatsText.textContent = "0 PDF en cache · 0 Ko";
    showToast("Cache des PDF vidé.", "success");
  });

  els.loginBtn.addEventListener("click", handleInteractiveLogin);
  els.bannerLoginBtn.addEventListener("click", handleInteractiveLogin);
  els.logoutBtn.addEventListener("click", handleLogout);
  els.refreshBtn.addEventListener("click", () => syncLiveTree(true));
  els.retryTreeBtn.addEventListener("click", () => syncLiveTree(true));
  els.errorAuthBtn.addEventListener("click", () => {
    clearStoredSession();
    renderAuthView();
  });

  els.searchInput.addEventListener("input", (ev) => {
    state.searchQuery = ev.target.value;
    renderExplorer();
  });

  function collectAllFolderIds(folders, acc = []) {
    for (const f of folders) {
      acc.push(f.id);
      collectAllFolderIds(f.subfolders, acc);
    }
    return acc;
  }

  els.expandAllBtn.addEventListener("click", () => {
    if (!state.tree) return;
    for (const id of collectAllFolderIds(state.tree.root_folders)) {
      state.openFolders.add(id);
    }
    renderExplorer();
  });

  els.collapseAllBtn.addEventListener("click", () => {
    state.openFolders.clear();
    renderExplorer();
  });

  window.addEventListener("online", updateOnlineIndicators);
  window.addEventListener("offline", updateOnlineIndicators);

  document.addEventListener("keydown", (ev) => {
    if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === "k") {
      ev.preventDefault();
      els.searchInput.focus();
      els.searchInput.select();
    } else if (ev.key === "Escape" && !els.settingsModal.classList.contains("hidden")) {
      closeSettingsModal();
    }
  });

  initApp();
})();
