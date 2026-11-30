(() => {
  "use strict";

  const state = {
    tree: null,
    openFolders: new Set(),
    convertingIds: new Set(),
    searchQuery: "",
  };

  // Références DOM
  const els = {
    syncFolderBadge: document.getElementById("syncFolderBadge"),
    userChip: document.getElementById("userChip"),
    userEmail: document.getElementById("userEmail"),
    logoutBtn: document.getElementById("logoutBtn"),
    openOutputBtn: document.getElementById("openOutputBtn"),
    refreshBtn: document.getElementById("refreshBtn"),
    refreshIcon: document.getElementById("refreshIcon"),
    authCard: document.getElementById("authCard"),
    missingCredsBlock: document.getElementById("missingCredsBlock"),
    credsPathBox: document.getElementById("credsPathBox"),
    recheckCredsBtn: document.getElementById("recheckCredsBtn"),
    readyToLoginBlock: document.getElementById("readyToLoginBlock"),
    loginBtn: document.getElementById("loginBtn"),
    loadingState: document.getElementById("loadingState"),
    loadingTitle: document.getElementById("loadingTitle"),
    errorCard: document.getElementById("errorCard"),
    errorMessage: document.getElementById("errorMessage"),
    retryTreeBtn: document.getElementById("retryTreeBtn"),
    explorerView: document.getElementById("explorerView"),
    searchInput: document.getElementById("searchInput"),
    statsLabel: document.getElementById("statsLabel"),
    expandAllBtn: document.getElementById("expandAllBtn"),
    collapseAllBtn: document.getElementById("collapseAllBtn"),
    treeContainer: document.getElementById("treeContainer"),
    emptySearchState: document.getElementById("emptySearchState"),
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

  function escapeHtml(str) {
    return String(str)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  async function apiFetch(url, options = {}) {
    const resp = await fetch(url, options);
    let data = null;
    try {
      data = await resp.json();
    } catch {
      data = null;
    }
    if (!resp.ok) {
      const msg = (data && data.detail) || `Erreur HTTP ${resp.status}`;
      const err = new Error(msg);
      err.status = resp.status;
      throw err;
    }
    return data;
  }

  // =========================================================================
  // Statut d'authentification & synchronisation
  // =========================================================================

  async function initApp() {
    try {
      const status = await apiFetch("/api/status");
      applyAuthStatus(status);
      if (status.authenticated) {
        await loadTree(false);
      }
    } catch (err) {
      showError(err.message);
    }
  }

  function applyAuthStatus(status) {
    if (status.sync_folder_name) {
      els.syncFolderBadge.textContent = status.is_mock
        ? status.sync_folder_name
        : `Mon Drive / ${status.sync_folder_name}`;
    }

    const authed = Boolean(status.authenticated);
    els.userChip.classList.toggle("hidden", !authed);
    els.refreshBtn.classList.toggle("hidden", !authed);
    els.openOutputBtn.classList.toggle("hidden", !authed);
    els.logoutBtn.classList.toggle("hidden", Boolean(status.is_mock));

    if (authed) {
      els.userEmail.textContent = status.user_email || "Connecté";
    } else {
      showView("auth");
      const hasCreds = Boolean(status.has_credentials_file);
      els.missingCredsBlock.classList.toggle("hidden", hasCreds);
      els.readyToLoginBlock.classList.toggle("hidden", !hasCreds);
      if (!hasCreds && status.credentials_path) {
        els.credsPathBox.textContent = status.credentials_path;
      }
    }
  }

  async function handleLogin() {
    els.loginBtn.disabled = true;
    els.loginBtn.innerHTML = `<span class="spinner" style="border-top-color:#fff;border-color:rgba(255,255,255,0.3)"></span><span>Autorisation dans le navigateur…</span>`;
    try {
      const status = await apiFetch("/api/auth/login", { method: "POST" });
      applyAuthStatus(status);
      if (status.authenticated) {
        showToast("Connecté à Google Drive !", "success");
        await loadTree(true);
      }
    } catch (err) {
      showToast(err.message, "error", 6000);
    } finally {
      els.loginBtn.disabled = false;
      els.loginBtn.innerHTML = `<span>Se connecter à Google Drive</span>`;
    }
  }

  async function handleLogout() {
    try {
      const status = await apiFetch("/api/auth/logout", { method: "POST" });
      state.tree = null;
      state.openFolders.clear();
      applyAuthStatus(status);
      showToast("Déconnecté de Google Drive.", "success");
    } catch (err) {
      showToast(err.message, "error");
    }
  }

  function showError(message) {
    els.errorMessage.textContent = message;
    showView("error");
  }

  async function loadTree(forceRefresh) {
    if (!state.tree) {
      els.loadingTitle.textContent = "Synchronisation avec Google Drive…";
      showView("loading");
    }
    els.refreshBtn.disabled = true;
    els.refreshIcon.classList.add("spinning");

    try {
      const tree = await apiFetch(`/api/tree?refresh=${forceRefresh ? "true" : "false"}`);
      const isFirstLoad = !state.tree;
      state.tree = tree;

      // Déplie les dossiers racine au premier chargement si peu nombreux (<= 6)
      if (isFirstLoad && tree.root_folders.length <= 6) {
        for (const f of tree.root_folders) {
          state.openFolders.add(f.id);
        }
      }

      renderExplorer();
      showView("explorer");

      if (forceRefresh) {
        const kb = Math.round((tree.stats.last_sync_bytes || 0) / 1024);
        showToast(
          kb > 0
            ? `Arborescence actualisée (${kb} Ko de métadonnées lues).`
            : "Arborescence déjà à jour (0 octet téléchargé).",
          "success"
        );
      }
    } catch (err) {
      if (err.status === 401) {
        const status = await apiFetch("/api/status");
        applyAuthStatus(status);
        return;
      }
      showError(err.message);
    } finally {
      els.refreshBtn.disabled = false;
      els.refreshIcon.classList.remove("spinning");
    }
  }

  // =========================================================================
  // Filtrage & Rendu de l'arborescence
  // =========================================================================

  function filterFolder(folder, query) {
    const titleMatch = folder.title.toLowerCase().includes(query);
    if (titleMatch) {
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
    const isOpen = isSearching ? Boolean(folder._forceOpen) : state.openFolders.has(folder.id);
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
      empty.style.padding = "6px 12px";
      empty.textContent = "Dossier vide";
      children.appendChild(empty);
    }

    block.appendChild(row);
    block.appendChild(children);
    return block;
  }

  function createNoteElement(note) {
    const isConverting = state.convertingIds.has(note.drive_id);
    const row = document.createElement("div");
    row.className = `note-row${isConverting ? " converting" : ""}`;
    row.dataset.driveId = note.drive_id;
    row.setAttribute("role", "treeitem");

    const typeLabel = note.has_embedded_pdf ? "PDF annoté" : "Carnet";
    const metaParts = [typeLabel];
    if (note.total_pages > 0) {
      metaParts.push(`${note.total_pages} p.`);
    }
    const sizeStr = formatBytes(note.size_bytes);
    if (sizeStr) metaParts.push(sizeStr);

    const iconClass = note.has_embedded_pdf ? "is-pdf" : "is-notebook";
    const iconSvg = note.has_embedded_pdf
      ? `<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/><line x1="16" y1="13" x2="8" y2="13"/><line x1="16" y1="17" x2="8" y2="17"/></svg>`
      : `<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 20h9"/><path d="M16.5 3.5a2.121 2.121 0 0 1 3 3L7 19l-4 1 1-4L16.5 3.5z"/></svg>`;

    const cacheHtml = note.is_cached_pdf
      ? `<span class="cache-badge" title="Déjà converti dans output/ — ouverture instantanée">En cache ⚡</span>`
      : "";

    const btnHtml = isConverting
      ? `<button class="convert-btn" disabled><span class="spinner"></span><span class="btn-label">Conversion…</span></button>`
      : `<button class="convert-btn" type="button">
           <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
             <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/>
             <polyline points="7 10 12 15 17 10"/>
             <line x1="12" y1="15" x2="12" y2="3"/>
           </svg>
           <span class="btn-label">PDF</span>
         </button>`;

    row.innerHTML = `
      <div class="note-icon ${iconClass}" aria-hidden="true">${iconSvg}</div>
      <div class="note-info">
        <div class="note-title" title="${escapeHtml(note.title)}">${escapeHtml(note.title)}</div>
        <div class="note-meta">${escapeHtml(metaParts.join(" · "))}</div>
      </div>
      <div class="note-actions">
        ${cacheHtml}
        ${btnHtml}
      </div>
    `;

    row.addEventListener("click", (ev) => {
      ev.stopPropagation();
      if (!state.convertingIds.has(note.drive_id)) {
        handleConvertNote(note);
      }
    });

    return row;
  }

  // =========================================================================
  // Conversion 1-clic -> Sauvegarde à plat + Ouverture immédiate du PDF
  // =========================================================================

  function renderLoadingPlaceholderInTab(tab, title) {
    try {
      tab.document.open();
      tab.document.write(`<!DOCTYPE html>
<html lang="fr"><head><meta charset="UTF-8"><title>Conversion — ${escapeHtml(title)}</title>
<style>
  body { margin:0; height:100vh; display:grid; place-items:center; font-family:system-ui,-apple-system,sans-serif; background:#f4f6fb; color:#0f172a; }
  .box { text-align:center; background:#fff; padding:32px 38px; border-radius:16px; border:1px solid #e5e8f0; box-shadow:0 8px 24px rgba(15,23,42,.08); max-width:420px; }
  .spin { width:34px; height:34px; border:3px solid rgba(59,91,253,.2); border-top-color:#3b5bfd; border-radius:50%; animation:s .75s linear infinite; margin:0 auto 16px; }
  h2 { margin:0 0 8px; font-size:17px; }
  p { margin:0; color:#64748b; font-size:13.5px; }
  @keyframes s { to { transform:rotate(360deg); } }
</style></head><body>
  <div class="box">
    <div class="spin"></div>
    <h2>${escapeHtml(title)}</h2>
    <p>Téléchargement depuis Google Drive et conversion en PDF…</p>
  </div>
</body></html>`);
      tab.document.close();
    } catch {
      // Ignore si le navigateur restreint l'accès au document temporaire
    }
  }

  function markNoteAsCachedInTree(driveId, filename) {
    let wasAlreadyCached = false;
    function walk(folders, notes) {
      for (const n of notes) {
        if (n.drive_id === driveId) {
          wasAlreadyCached = Boolean(n.is_cached_pdf);
          n.is_cached_pdf = true;
          n.cached_filename = filename;
        }
      }
      for (const f of folders) {
        walk(f.subfolders, f.notes);
      }
    }
    if (state.tree) {
      walk(state.tree.root_folders, state.tree.root_notes);
      if (!wasAlreadyCached) {
        state.tree.stats.cached_pdfs = (state.tree.stats.cached_pdfs || 0) + 1;
      }
    }
  }

  async function handleConvertNote(note) {
    // Ouvre l'onglet de manière synchrone pendant le clic pour éviter le bloqueur de pop-up
    const pdfTab = window.open("", "_blank");
    if (pdfTab && !note.is_cached_pdf) {
      renderLoadingPlaceholderInTab(pdfTab, note.title);
    }

    state.convertingIds.add(note.drive_id);
    renderExplorer();

    try {
      const encodedId = encodeURIComponent(note.drive_id);
      const data = await apiFetch(`/api/notes/${encodedId}/convert`, { method: "POST" });
      markNoteAsCachedInTree(note.drive_id, data.filename);

      const pdfUrl = `/api/notes/${encodedId}/pdf`;
      if (pdfTab && !pdfTab.closed) {
        pdfTab.location.replace(pdfUrl);
      } else {
        window.open(pdfUrl, "_blank");
      }

      const sec = data.duration_ms < 1000
        ? `${data.duration_ms} ms`
        : `${(data.duration_ms / 1000).toFixed(1).replace(".", ",")} s`;
      showToast(
        data.from_cache
          ? `⚡ ${data.filename} ouvert depuis le cache (${sec})`
          : `✓ ${data.filename} converti et enregistré dans output/ (${sec})`,
        "success"
      );
    } catch (err) {
      if (pdfTab && !pdfTab.closed) {
        pdfTab.close();
      }
      showToast(`Erreur de conversion : ${err.message}`, "error", 6000);
    } finally {
      state.convertingIds.delete(note.drive_id);
      renderExplorer();
    }
  }

  // =========================================================================
  // Événements globaux
  // =========================================================================

  function collectAllFolderIds(folders, acc = []) {
    for (const f of folders) {
      acc.push(f.id);
      collectAllFolderIds(f.subfolders, acc);
    }
    return acc;
  }

  els.recheckCredsBtn.addEventListener("click", initApp);
  els.loginBtn.addEventListener("click", handleLogin);
  els.logoutBtn.addEventListener("click", handleLogout);
  els.refreshBtn.addEventListener("click", () => loadTree(true));
  els.retryTreeBtn.addEventListener("click", () => loadTree(true));

  els.openOutputBtn.addEventListener("click", async () => {
    try {
      await apiFetch("/api/open-output-dir", { method: "POST" });
    } catch (err) {
      showToast(err.message, "error");
    }
  });

  els.searchInput.addEventListener("input", (ev) => {
    state.searchQuery = ev.target.value;
    renderExplorer();
  });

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

  document.addEventListener("keydown", (ev) => {
    if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === "k") {
      ev.preventDefault();
      els.searchInput.focus();
      els.searchInput.select();
    }
  });

  initApp();
})();
