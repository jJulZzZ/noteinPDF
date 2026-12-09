import { DEFAULT_GOOGLE_CLIENT_ID, SYNC_FOLDER_NAME } from "./config.js";
import {
  clearPdfCache,
  getCachedPdf,
  getDriveIndex,
  getPdfCacheStats,
  saveCachedPdf,
} from "./cache_idb.js";
import {
  loadStudyDocSynced,
  onAppDataSyncStatus,
  saveStudyDocSynced,
  syncAllAppDataFromDrive,
} from "./appdata_sync.js";
import {
  buildTreeFromIndex,
  clearStoredSession,
  collectCourseFiles,
  downloadDriveFileWithProgress,
  findNoteInTree,
  getSavedClientId,
  getValidToken,
  isSessionValid,
  loadStoredSession,
  requestGoogleAccessToken,
  saveClientId,
  syncDriveAndSaveIndex,
} from "./drive_pwa.js";
import {
  fetchAvailableModels,
  getCachedModelsList,
  getGeminiApiKey,
  pickDefaultChatModel,
  pickDefaultSommaireModel,
  saveGeminiApiKey,
} from "./gemini_client.js";
import { renderMarkdownWithKatex } from "./markdown_katex.js";
import { createPdfPreviewController } from "./pdf_preview_modal.js";
import {
  computeCourseStaleness,
  formatSommaireAsMarkdown,
  loadStudyConfig,
  saveStudyConfig,
  shouldAutoUpdateCourse,
  sommaireKey,
  updateCourseSommaire,
} from "./sommaire_engine.js";
import {
  buildStudySystemInstruction,
  compactThread,
  createEmptyThread,
  loadCourseChats,
  runAgentChatTurn,
  saveCourseChats,
} from "./study_agent.js";
import {
  emptyRevisionsDoc,
  generateLastLessonRecap,
  generateQuizFromCourse,
  generateRevisionPlan,
  generateStudySheetAndFlashcards,
  loadCourseRevisions,
  recordMasteryResult,
  saveCourseRevisions,
} from "./study_widgets.js";

(() => {
  "use strict";

  const state = {
    activeTab: "files",
    revSubTab: "quiz",
    tree: null,
    openFolders: new Set(),
    convertingIds: new Map(),
    searchQuery: "",
    clientId: getSavedClientId(DEFAULT_GOOGLE_CLIENT_ID),
    geminiKey: getGeminiApiKey(),
    models: getCachedModelsList()?.models || [],
    studyConfig: { schema_version: 1, pinned_courses: [], default_sommaire_model: "", default_chat_model: "" },
    activeCourseId: "",
    sommairesByCourse: {},
    chatsByCourse: {},
    activeThreadByCourse: {},
    revisionsByCourse: {},
    isUpdatingSommaire: false,
    chatAbortCtrl: null,
    isChatStreaming: false,
    showExtraCourses: false,
    flashcardIdx: 0,
    flashcardFlipped: false,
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

  const inspectZipInWorker = (arrayBuffer, mimeType) =>
    runWorkerTask("INSPECT_ZIP", { buffer: arrayBuffer, mimeType }, [arrayBuffer]).then((r) => r.result);

  const convertDbfileInWorker = (arrayBuffer, fileName, title) =>
    runWorkerTask("CONVERT_DBFILE", { buffer: arrayBuffer, fileName, title }, [arrayBuffer]);

  const inspectDbfilePagesInWorker = (arrayBuffer, fileName, title) =>
    runWorkerTask("INSPECT_DBFILE_PAGES", { buffer: arrayBuffer, fileName, title }, [arrayBuffer]);

  const extractPdfSubsetInWorker = (arrayBuffer, fileName, title, pageIndices) =>
    runWorkerTask(
      "EXTRACT_PDF_SUBSET",
      { buffer: arrayBuffer, fileName, title, pageIndices },
      [arrayBuffer]
    );

  // =========================================================================
  // DOM Refs
  // =========================================================================

  const els = {
    syncFolderBadge: document.getElementById("syncFolderBadge"),
    cloudSyncPill: document.getElementById("cloudSyncPill"),
    desktopNav: document.getElementById("desktopNav"),
    mobileBottomNav: document.getElementById("mobileBottomNav"),
    sommaireBadgeNav: document.getElementById("sommaireBadgeNav"),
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

    tabFilesView: document.getElementById("tabFilesView"),
    searchInput: document.getElementById("searchInput"),
    statsLabel: document.getElementById("statsLabel"),
    expandAllBtn: document.getElementById("expandAllBtn"),
    collapseAllBtn: document.getElementById("collapseAllBtn"),
    treeContainer: document.getElementById("treeContainer"),
    emptySearchState: document.getElementById("emptySearchState"),

    tabSommairesView: document.getElementById("tabSommairesView"),
    sommairesEmptyCourses: document.getElementById("sommairesEmptyCourses"),
    goToFilesPinBtn: document.getElementById("goToFilesPinBtn"),
    sommairesWorkspace: document.getElementById("sommairesWorkspace"),
    sommaireCourseSelect: document.getElementById("sommaireCourseSelect"),
    sommaireStalenessBadge: document.getElementById("sommaireStalenessBadge"),
    autoUpdateHoursSelect: document.getElementById("autoUpdateHoursSelect"),
    updateSommaireBtn: document.getElementById("updateSommaireBtn"),
    exportSommaireMdBtn: document.getElementById("exportSommaireMdBtn"),
    unpinCourseBtn: document.getElementById("unpinCourseBtn"),
    sommaireProgressBox: document.getElementById("sommaireProgressBox"),
    sommaireProgressText: document.getElementById("sommaireProgressText"),
    sommaireTreeContainer: document.getElementById("sommaireTreeContainer"),

    tabChatView: document.getElementById("tabChatView"),
    chatNoCourseCard: document.getElementById("chatNoCourseCard"),
    chatGoToFilesBtn: document.getElementById("chatGoToFilesBtn"),
    chatWorkspace: document.getElementById("chatWorkspace"),
    chatCourseSelect: document.getElementById("chatCourseSelect"),
    chatModelSelect: document.getElementById("chatModelSelect"),
    multiCourseToggleBtn: document.getElementById("multiCourseToggleBtn"),
    extraCoursesPanel: document.getElementById("extraCoursesPanel"),
    chatThreadSelect: document.getElementById("chatThreadSelect"),
    newThreadBtn: document.getElementById("newThreadBtn"),
    contextMeterPill: document.getElementById("contextMeterPill"),
    compactThreadBtn: document.getElementById("compactThreadBtn"),
    chatMessagesContainer: document.getElementById("chatMessagesContainer"),
    chatToolStatusBar: document.getElementById("chatToolStatusBar"),
    chatToolStatusText: document.getElementById("chatToolStatusText"),
    chatInputForm: document.getElementById("chatInputForm"),
    chatTextarea: document.getElementById("chatTextarea"),
    chatStopBtn: document.getElementById("chatStopBtn"),
    chatSendBtn: document.getElementById("chatSendBtn"),

    tabRevisionsView: document.getElementById("tabRevisionsView"),
    revNoCourseCard: document.getElementById("revNoCourseCard"),
    revWorkspace: document.getElementById("revWorkspace"),
    revCourseSelect: document.getElementById("revCourseSelect"),
    revModelSelect: document.getElementById("revModelSelect"),
    weakTopicsStrip: document.getElementById("weakTopicsStrip"),
    revSubQuiz: document.getElementById("revSubQuiz"),
    revSubSheets: document.getElementById("revSubSheets"),
    revSubRecap: document.getElementById("revSubRecap"),
    revSubPlan: document.getElementById("revSubPlan"),

    settingsModal: document.getElementById("settingsModal"),
    closeSettingsBtn: document.getElementById("closeSettingsBtn"),
    modalGeminiKeyInput: document.getElementById("modalGeminiKeyInput"),
    refreshModelsBtn: document.getElementById("refreshModelsBtn"),
    modalReferrerLabel: document.getElementById("modalReferrerLabel"),
    modalSommaireModelSelect: document.getElementById("modalSommaireModelSelect"),
    modalClientIdInput: document.getElementById("modalClientIdInput"),
    modalOriginLabel: document.getElementById("modalOriginLabel"),
    cloudSyncStatusText: document.getElementById("cloudSyncStatusText"),
    forceCloudSyncBtn: document.getElementById("forceCloudSyncBtn"),
    cacheStatsText: document.getElementById("cacheStatsText"),
    clearCacheBtn: document.getElementById("clearCacheBtn"),
    saveSettingsBtn: document.getElementById("saveSettingsBtn"),
    toastContainer: document.getElementById("toastContainer"),
  };

  // =========================================================================
  // Utilitaires
  // =========================================================================

  const getToken = () => getValidToken(state.clientId);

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

  function showScreen(screenName) {
    els.authCard.classList.toggle("hidden", screenName !== "auth");
    els.loadingState.classList.toggle("hidden", screenName !== "loading");
    els.errorCard.classList.toggle("hidden", screenName !== "error");

    const inApp = screenName === "app";
    els.desktopNav.classList.toggle("hidden", !inApp);
    els.mobileBottomNav.classList.toggle("hidden", !inApp);
    els.tabFilesView.classList.toggle("hidden", !inApp || state.activeTab !== "files");
    els.tabSommairesView.classList.toggle("hidden", !inApp || state.activeTab !== "sommaires");
    els.tabChatView.classList.toggle("hidden", !inApp || state.activeTab !== "chat");
    els.tabRevisionsView.classList.toggle("hidden", !inApp || state.activeTab !== "revisions");
  }

  function switchTab(tabName) {
    state.activeTab = tabName;
    for (const btn of document.querySelectorAll(".nav-tab, .bottom-nav-btn")) {
      btn.classList.toggle("active", btn.dataset.tab === tabName);
    }
    showScreen("app");
    if (tabName === "files") renderExplorer();
    else if (tabName === "sommaires") renderSommairesTab();
    else if (tabName === "chat") renderChatTab();
    else if (tabName === "revisions") renderRevisionsTab();
  }

  function getActiveCourse() {
    const pinned = state.studyConfig.pinned_courses || [];
    if (pinned.length === 0) return null;
    return pinned.find((c) => c.folder_id === state.activeCourseId) || pinned[0];
  }

  async function ensureCourseDataLoaded(courseId) {
    if (!courseId) return;
    if (!state.sommairesByCourse[courseId]) {
      state.sommairesByCourse[courseId] = await loadStudyDocSynced(getToken, sommaireKey(courseId));
    }
    if (!state.chatsByCourse[courseId]) {
      state.chatsByCourse[courseId] = await loadCourseChats(getToken, courseId);
    }
    if (!state.revisionsByCourse[courseId]) {
      state.revisionsByCourse[courseId] = await loadCourseRevisions(getToken, courseId);
    }
  }

  function getModelLimit(modelId) {
    const m = state.models.find((item) => item.id === modelId);
    return Number(m?.inputTokenLimit || 1048576);
  }

  function populateModelSelectElement(selectEl, selectedId, fallbackPicker) {
    if (!selectEl) return;
    selectEl.innerHTML = "";
    if (state.models.length === 0) {
      const opt = document.createElement("option");
      opt.value = selectedId || "";
      opt.textContent = selectedId || "Configurez clé API Gemini (Réglages)";
      selectEl.appendChild(opt);
      return;
    }
    const chosen =
      selectedId && state.models.some((m) => m.id === selectedId)
        ? selectedId
        : fallbackPicker(state.models);
    for (const m of state.models) {
      const opt = document.createElement("option");
      opt.value = m.id;
      opt.textContent = m.displayName ? `${m.displayName} (${m.id})` : m.id;
      if (m.id === chosen) opt.selected = true;
      selectEl.appendChild(opt);
    }
  }

  function refreshAllModelSelectors() {
    populateModelSelectElement(
      els.modalSommaireModelSelect,
      state.studyConfig.default_sommaire_model,
      pickDefaultSommaireModel
    );
    populateModelSelectElement(
      els.chatModelSelect,
      state.studyConfig.default_chat_model,
      pickDefaultChatModel
    );
    populateModelSelectElement(
      els.revModelSelect,
      state.studyConfig.default_chat_model,
      pickDefaultChatModel
    );
  }

  function populateCourseSelectors() {
    const pinned = state.studyConfig.pinned_courses || [];
    const active = getActiveCourse();
    if (active) state.activeCourseId = active.folder_id;

    for (const sel of [els.sommaireCourseSelect, els.chatCourseSelect, els.revCourseSelect]) {
      sel.innerHTML = "";
      for (const c of pinned) {
        const opt = document.createElement("option");
        opt.value = c.folder_id;
        opt.textContent = c.title;
        if (c.folder_id === state.activeCourseId) opt.selected = true;
        sel.appendChild(opt);
      }
    }
  }

  function updateStalenessNavIndicator() {
    if (!state.tree) return;
    let anyStale = false;
    for (const c of state.studyConfig.pinned_courses || []) {
      const files = collectCourseFiles(state.tree, c.folder_id);
      const st = computeCourseStaleness(files, state.sommairesByCourse[c.folder_id]);
      if (st.isStale) {
        anyStale = true;
        break;
      }
    }
    els.sommaireBadgeNav.classList.toggle("hidden", !anyStale);
  }

  // =========================================================================
  // Modale PDF.js pour citations cliquables & téléchargement PDF complet
  // =========================================================================

  async function ensureNotePdfBytes(note, onStatus) {
    const cached = await getCachedPdf(note.drive_id);
    if (cached && cached.blob && cached.modified_time === note.modified_time) {
      return new Uint8Array(await cached.blob.arrayBuffer());
    }
    if (!navigator.onLine) {
      throw new Error("Hors ligne : ce document n'est pas encore en cache.");
    }
    if (onStatus) onStatus(`Téléchargement de « ${note.title} »…`);
    const token = await getToken();
    const buf = await downloadDriveFileWithProgress(token, note.drive_id, note.size_bytes, (l, t) => {
      if (onStatus && t > 0) onStatus(`Téléchargement (${Math.round((l * 100) / t)} %)…`);
    });
    if (onStatus) onStatus("Génération PDF WebAssembly…");
    const conv = await convertDbfileInWorker(
      buf,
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
    if (state.activeTab === "files") renderExplorer();
    return conv.pdfBytes;
  }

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

  const pdfPreview = createPdfPreviewController({
    getPdfBytesForNote: ensureNotePdfBytes,
    onDownloadFull: (note) => handleNoteAction(note, false),
  });

  document.body.addEventListener("click", (ev) => {
    const citeBtn = ev.target.closest(".cite-pill[data-drive-id]");
    if (!citeBtn) return;
    ev.stopPropagation();
    const driveId = citeBtn.dataset.driveId;
    const pageNum = Number(citeBtn.dataset.page || 1);
    const note = findNoteInTree(state.tree, driveId);
    if (!note) {
      showToast("Document introuvable dans l'arborescence actuelle.", "error");
      return;
    }
    pdfPreview.openCitation({ note, targetPage: pageNum });
  });

  // =========================================================================
  // Auth, Init & Synchronisation Cloud
  // =========================================================================

  onAppDataSyncStatus((st) => {
    els.cloudSyncPill.classList.toggle("hidden", !state.tree);
    els.cloudSyncPill.classList.toggle("is-synced", st === "synced");
    els.cloudSyncPill.classList.toggle("is-syncing", st === "syncing");
    const labels = {
      idle: "Cloud",
      syncing: "Sync…",
      synced: "Cloud ✓",
      offline: "Hors ligne",
      error: "Sync !",
    };
    els.cloudSyncPill.textContent = labels[st] || "Cloud";
    els.cloudSyncStatusText.textContent = labels[st] || "Inactif";
  });

  function updateOnlineIndicators() {
    const online = navigator.onLine;
    els.offlineBanner.classList.toggle("hidden", online);
    els.onlineDot.classList.toggle("offline", !online);
  }

  function updateTopbarAuthState() {
    const session = loadStoredSession();
    const valid = isSessionValid(session);
    const hasEmail = Boolean(session?.email);
    els.userChip.classList.toggle("hidden", !valid && !hasEmail);
    els.refreshBtn.classList.toggle("hidden", !state.clientId);
    if (valid || hasEmail) {
      els.userEmail.textContent = session?.email || "Connecté";
    }
    els.reconnectBanner.classList.toggle("hidden", !state.tree || valid || !navigator.onLine);
  }

  function renderAuthView() {
    const hasId = Boolean(state.clientId);
    els.missingClientIdBlock.classList.toggle("hidden", hasId);
    els.readyToLoginBlock.classList.toggle("hidden", !hasId);
    els.currentOriginBox.textContent = window.location.origin;
    showScreen("auth");
  }

  async function hydrateModelsIfKeyPresent(force = false) {
    if (!state.geminiKey) return;
    try {
      state.models = await fetchAvailableModels(state.geminiKey, force);
      refreshAllModelSelectors();
    } catch {
      // Silencieux au démarrage
    }
  }

  async function initApp() {
    els.syncFolderBadge.textContent = `Mon Drive / ${SYNC_FOLDER_NAME}`;
    updateOnlineIndicators();
    updateTopbarAuthState();
    refreshAllModelSelectors();

    if ("serviceWorker" in navigator) {
      navigator.serviceWorker.register("./sw.js").catch(() => {});
    }

    state.studyConfig = await loadStudyConfig(getToken);
    for (const c of state.studyConfig.pinned_courses) {
      await ensureCourseDataLoaded(c.folder_id);
    }

    const cachedIndex = await getDriveIndex();
    if (cachedIndex?.items && Object.keys(cachedIndex.items).length > 0) {
      state.tree = await buildTreeFromIndex(cachedIndex);
      if (state.tree.root_folders.length <= 6) {
        for (const f of state.tree.root_folders) state.openFolders.add(f.id);
      }
      populateCourseSelectors();
      updateStalenessNavIndicator();
      renderExplorer();
      showScreen("app");
      updateTopbarAuthState();

      if (navigator.onLine && isSessionValid(loadStoredSession())) {
        await Promise.all([
          syncLiveTree(false),
          syncCloudStudySpace(),
          hydrateModelsIfKeyPresent(false),
        ]);
      } else {
        hydrateModelsIfKeyPresent(false);
      }
      return;
    }

    hydrateModelsIfKeyPresent(false);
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

  async function syncCloudStudySpace() {
    if (!navigator.onLine || !isSessionValid(loadStoredSession())) return;
    try {
      await syncAllAppDataFromDrive(getToken);
      state.studyConfig = await loadStudyConfig(getToken);
      for (const c of state.studyConfig.pinned_courses) {
        state.sommairesByCourse[c.folder_id] = await loadStudyDocSynced(getToken, sommaireKey(c.folder_id));
        state.chatsByCourse[c.folder_id] = await loadCourseChats(getToken, c.folder_id);
        state.revisionsByCourse[c.folder_id] = await loadCourseRevisions(getToken, c.folder_id);
      }
      populateCourseSelectors();
      refreshAllModelSelectors();
      updateStalenessNavIndicator();
      if (state.activeTab === "sommaires") renderSommairesTab();
      else if (state.activeTab === "chat") renderChatTab();
      else if (state.activeTab === "revisions") renderRevisionsTab();
      else if (state.activeTab === "files") renderExplorer();

      // Mise à jour auto des Sommaires si activée (auto_update_hours > 0)
      if (state.geminiKey && !state.isUpdatingSommaire) {
        const somModel =
          state.studyConfig.default_sommaire_model || pickDefaultSommaireModel(state.models);
        for (const c of state.studyConfig.pinned_courses) {
          const files = collectCourseFiles(state.tree, c.folder_id);
          const somDoc = state.sommairesByCourse[c.folder_id];
          const st = computeCourseStaleness(files, somDoc);
          if (shouldAutoUpdateCourse(c, somDoc, st) && somModel) {
            runSommaireUpdateForCourse(c, true).catch(() => {});
            break;
          }
        }
      }
    } catch {
      // Garde les données locales intactes
    }
  }

  async function syncLiveTree(showSpinnerOnEmpty = true) {
    if (!state.clientId) {
      renderAuthView();
      return;
    }
    if (!state.tree && showSpinnerOnEmpty) {
      els.loadingTitle.textContent = "Synchronisation avec Google Drive…";
      showScreen("loading");
    }
    els.refreshBtn.disabled = true;
    els.refreshIcon.classList.add("spinning");

    try {
      const token = await getToken();
      const nextIndex = await syncDriveAndSaveIndex(token, inspectZipInWorker);
      const isFirstLoad = !state.tree;
      state.tree = await buildTreeFromIndex(nextIndex);
      if (isFirstLoad && state.tree.root_folders.length <= 6) {
        for (const f of state.tree.root_folders) state.openFolders.add(f.id);
      }
      populateCourseSelectors();
      updateStalenessNavIndicator();
      showScreen("app");
      switchTab(state.activeTab);
      updateTopbarAuthState();
    } catch (err) {
      if (err?.code === "AUTH_EXPIRED") {
        updateTopbarAuthState();
        if (!state.tree) renderAuthView();
        else showToast(err.message, "error");
        return;
      }
      if (!state.tree) {
        els.errorMessage.textContent = err.message;
        showScreen("error");
      } else {
        showToast(err.message, "error", 5500);
      }
    } finally {
      els.refreshBtn.disabled = false;
      els.refreshIcon.classList.remove("spinning");
    }
  }

  async function handleInteractiveLogin() {
    if (!state.clientId) return renderAuthView();
    els.loginBtn.disabled = true;
    els.bannerLoginBtn.disabled = true;
    try {
      await requestGoogleAccessToken(state.clientId, true);
      updateTopbarAuthState();
      showToast("Connecté à Google Drive (lecture + espace Study AI) !", "success");
      await Promise.all([syncLiveTree(!state.tree), syncCloudStudySpace()]);
    } catch (err) {
      showToast(err.message, "error", 6000);
    } finally {
      els.loginBtn.disabled = false;
      els.bannerLoginBtn.disabled = false;
    }
  }

  function handleLogout() {
    clearStoredSession();
    updateTopbarAuthState();
    showToast("Session Google déconnectée.", "success");
    if (!state.tree) renderAuthView();
  }

  // =========================================================================
  // Onglet 1 : Fichiers + Épinglage des Cours
  // =========================================================================

  function isFolderPinned(folderId) {
    return (state.studyConfig.pinned_courses || []).some((c) => c.folder_id === folderId);
  }

  async function togglePinCourse(folder) {
    const pinned = state.studyConfig.pinned_courses || [];
    const idx = pinned.findIndex((c) => c.folder_id === folder.id);
    if (idx >= 0) {
      pinned.splice(idx, 1);
      showToast(`« ${folder.title} » retiré de vos cours suivis.`, "success");
    } else {
      pinned.push({
        folder_id: folder.id,
        title: folder.title,
        color_hex: folder.color_hex || "#3b5bfd",
        auto_update_hours: 0,
        exam_date: "",
      });
      state.activeCourseId = folder.id;
      showToast(`★ « ${folder.title} » épinglé comme cours !`, "success");
    }
    state.studyConfig.pinned_courses = pinned;
    await saveStudyConfig(getToken, state.studyConfig, true);
    if (idx < 0) await ensureCourseDataLoaded(folder.id);
    populateCourseSelectors();
    updateStalenessNavIndicator();
    renderExplorer();
  }

  function filterFolder(folder, query) {
    if (folder.title.toLowerCase().includes(query)) return { ...folder, _forceOpen: true };
    const matchingSubfolders = [];
    for (const sub of folder.subfolders) {
      const f = filterFolder(sub, query);
      if (f) matchingSubfolders.push(f);
    }
    const matchingNotes = folder.notes.filter((n) => n.title.toLowerCase().includes(query));
    if (matchingSubfolders.length > 0 || matchingNotes.length > 0) {
      return { ...folder, subfolders: matchingSubfolders, notes: matchingNotes, _forceOpen: true };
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
    if (stats.cached_pdfs > 0) parts.push(`${stats.cached_pdfs} en cache`);
    els.statsLabel.textContent = parts.join(" · ");

    const q = state.searchQuery.trim().toLowerCase();
    let folders = state.tree.root_folders;
    let notes = state.tree.root_notes;
    if (q) {
      folders = folders.map((f) => filterFolder(f, q)).filter(Boolean);
      notes = notes.filter((n) => n.title.toLowerCase().includes(q));
    }

    els.treeContainer.innerHTML = "";
    const totalVisible = folders.length + notes.length;
    els.treeContainer.classList.toggle("hidden", totalVisible === 0);
    els.emptySearchState.classList.toggle("hidden", totalVisible > 0);
    if (totalVisible === 0) return;

    const frag = document.createDocumentFragment();
    for (const f of folders) frag.appendChild(createFolderElement(f, Boolean(q)));
    if (notes.length > 0) {
      for (const n of notes) frag.appendChild(createNoteElement(n));
    }
    els.treeContainer.appendChild(frag);
  }

  function createFolderElement(folder, isSearching) {
    const block = document.createElement("div");
    const isOpen = isSearching ? Boolean(folder._forceOpen) : state.openFolders.has(folder.id);
    block.className = `folder-block${isOpen ? " open" : ""}`;
    const pinned = isFolderPinned(folder.id);

    const row = document.createElement("div");
    row.className = "folder-row";
    row.innerHTML = `
      <svg class="chevron" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"><polyline points="9 18 15 12 9 6" /></svg>
      <svg class="folder-icon-svg" viewBox="0 0 24 24" fill="${escapeHtml(folder.color_hex)}"><path d="M2 6a2 2 0 0 1 2-2h5.2a2 2 0 0 1 1.56.75L12.3 6.5H20a2 2 0 0 1 2 2v9.5a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6z" /></svg>
      <span class="folder-title" title="${escapeHtml(folder.title)}">${escapeHtml(folder.title)}</span>
      <button class="pin-course-btn ${pinned ? "pinned" : ""}" type="button" title="${pinned ? "Retirer des cours suivis" : "Épingler comme cours IA"}">${pinned ? "★" : "☆"}</button>
      <span class="folder-count">${folder.note_count}</span>
    `;

    row.querySelector(".pin-course-btn").addEventListener("click", (ev) => {
      ev.stopPropagation();
      togglePinCourse(folder);
    });
    row.addEventListener("click", () => {
      const nowOpen = !block.classList.contains("open");
      block.classList.toggle("open", nowOpen);
      if (!isSearching) {
        if (nowOpen) state.openFolders.add(folder.id);
        else state.openFolders.delete(folder.id);
      }
    });

    const children = document.createElement("div");
    children.className = "folder-children";
    for (const sub of folder.subfolders) children.appendChild(createFolderElement(sub, isSearching));
    for (const n of folder.notes) children.appendChild(createNoteElement(n));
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

    const metaParts = ["Notein"];
    const sizeStr = formatBytes(note.size_bytes);
    if (sizeStr) metaParts.push(sizeStr);

    const cacheHtml = note.is_cached_pdf ? `<span class="cache-badge">En cache ⚡</span>` : "";
    const btnHtml = isConverting
      ? `<button class="convert-btn" disabled><span class="spinner"></span><span>${escapeHtml(progressText)}</span></button>`
      : `<button class="convert-btn" type="button"><span>PDF</span></button>`;
    const shareHtml =
      note.is_cached_pdf && typeof navigator.share === "function"
        ? `<button class="share-btn" type="button" title="Partager">↗</button>`
        : "";

    row.innerHTML = `
      <div class="note-icon is-notebook" aria-hidden="true">📄</div>
      <div class="note-info">
        <div class="note-title" title="${escapeHtml(note.title)}">${escapeHtml(note.title)}</div>
        <div class="note-meta">${escapeHtml(metaParts.join(" · "))}</div>
      </div>
      <div class="note-actions">${cacheHtml}${shareHtml}${btnHtml}</div>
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
      if (!state.convertingIds.has(note.drive_id)) handleNoteAction(note, false);
    });
    return row;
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
      if (!wasCached) state.tree.stats.cached_pdfs = (state.tree.stats.cached_pdfs || 0) + 1;
    }
  }

  function updateRowButtonText(driveId, label) {
    state.convertingIds.set(driveId, label);
    const row = els.treeContainer.querySelector(`.note-row[data-drive-id="${CSS.escape(driveId)}"]`);
    const span = row?.querySelector(".convert-btn span:last-child");
    if (span) span.textContent = label;
  }

  async function handleNoteAction(note, preferShare = false) {
    const t0 = performance.now();
    state.convertingIds.set(note.drive_id, "Vérif…");
    renderExplorer();
    try {
      const cached = await getCachedPdf(note.drive_id);
      if (cached?.blob && cached.modified_time === note.modified_time) {
        const file = new File([cached.blob], cached.filename, { type: "application/pdf" });
        if (preferShare && navigator.canShare?.({ files: [file] })) {
          await navigator.share({ files: [file], title: cached.filename });
        } else {
          triggerPdfDownload(cached.blob, cached.filename);
        }
        showToast(`⚡ ${cached.filename} (${Math.max(1, Math.round(performance.now() - t0))} ms)`);
        return;
      }
      if (!navigator.onLine) throw new Error("Hors ligne : note absente du cache.");
      const token = await getToken();
      updateRowButtonText(note.drive_id, "0 %");
      const dbBuf = await downloadDriveFileWithProgress(token, note.drive_id, note.size_bytes, (l, tot) => {
        updateRowButtonText(note.drive_id, tot > 0 ? `${Math.min(99, Math.round((l * 100) / tot))} %` : formatBytes(l));
      });
      updateRowButtonText(note.drive_id, "Wasm…");
      const conv = await convertDbfileInWorker(dbBuf, note.drive_name || "doc.dbfile", note.title);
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
      triggerPdfDownload(pdfBlob, filename);
      showToast(`✓ ${filename} (${conv.durationMs} ms Wasm)`);
    } catch (err) {
      showToast(err.message, "error", 6000);
    } finally {
      state.convertingIds.delete(note.drive_id);
      renderExplorer();
    }
  }

  // =========================================================================
  // Onglet 2 : Sommaires Incrémentaux
  // =========================================================================

  async function runSommaireUpdateForCourse(course, silent = false) {
    if (state.isUpdatingSommaire || !state.tree) return;
    if (!state.geminiKey) {
      if (!silent) showToast("Ajoutez votre clé API Gemini dans Réglages.", "error");
      return;
    }
    const modelId =
      state.studyConfig.default_sommaire_model || pickDefaultSommaireModel(state.models);
    if (!modelId) {
      if (!silent) showToast("Chargez les modèles Gemini dans Réglages.", "error");
      return;
    }

    state.isUpdatingSommaire = true;
    els.updateSommaireBtn.disabled = true;
    els.sommaireProgressBox.classList.remove("hidden");
    els.sommaireProgressText.textContent = "Préparation de l'analyse incrémentale…";

    try {
      const courseFiles = collectCourseFiles(state.tree, course.folder_id);
      const updated = await updateCourseSommaire({
        course,
        courseFiles,
        sommaireDoc: state.sommairesByCourse[course.folder_id],
        getToken,
        apiKey: state.geminiKey,
        modelId,
        inspectDbfilePages: inspectDbfilePagesInWorker,
        extractPdfSubset: extractPdfSubsetInWorker,
        onProgress: (info) => {
          els.sommaireProgressText.textContent = `[${info.current}/${info.total}] ${info.detail}`;
        },
      });
      state.sommairesByCourse[course.folder_id] = updated;
      updateStalenessNavIndicator();
      if (!silent) showToast(`Sommaire de « ${course.title} » mis à jour !`);
      if (state.activeTab === "sommaires") renderSommairesTab();
    } catch (err) {
      if (!silent) showToast(`Erreur Sommaire : ${err.message}`, "error", 6500);
    } finally {
      state.isUpdatingSommaire = false;
      els.updateSommaireBtn.disabled = false;
      els.sommaireProgressBox.classList.add("hidden");
    }
  }

  async function renderSommairesTab() {
    const course = getActiveCourse();
    els.sommairesEmptyCourses.classList.toggle("hidden", Boolean(course));
    els.sommairesWorkspace.classList.toggle("hidden", !course);
    if (!course) return;

    await ensureCourseDataLoaded(course.folder_id);
    els.autoUpdateHoursSelect.value = String(course.auto_update_hours || 0);

    const files = collectCourseFiles(state.tree, course.folder_id);
    const somDoc = state.sommairesByCourse[course.folder_id];
    const st = computeCourseStaleness(files, somDoc);

    els.sommaireStalenessBadge.classList.toggle("stale", st.isStale);
    els.sommaireStalenessBadge.textContent = st.isStale
      ? `${st.dirtyCount} fichier(s) à indexer`
      : "À jour ✓";

    const indexedFiles = Object.values(somDoc?.files || {});
    indexedFiles.sort((a, b) => `${a.folder_path}/${a.title}`.localeCompare(`${b.folder_path}/${b.title}`));

    els.sommaireTreeContainer.innerHTML = "";
    if (indexedFiles.length === 0) {
      els.sommaireTreeContainer.innerHTML = `<div class="center-card" style="margin-top:12px"><h2>Sommaire vide</h2><p class="muted">${files.length} fichier(s) détecté(s) dans ce cours. Cliquez sur <strong>Mettre à jour</strong> pour lancer l'indexation incrémentale.</p></div>`;
      return;
    }

    for (const f of indexedFiles) {
      const card = document.createElement("div");
      card.className = "sommaire-file-card";
      card.innerHTML = `
        <div class="sommaire-file-header">
          <div>
            <div class="sommaire-file-title">${escapeHtml(f.title)}</div>
            <div class="sommaire-file-path">${escapeHtml(f.folder_path || "Racine")} · ${f.page_count} pages</div>
          </div>
          <button type="button" class="cite-pill" data-drive-id="${escapeHtml(f.drive_id)}" data-page="1">Aperçu p.1</button>
        </div>
        <div class="sommaire-sections">
          ${f.summary ? `<p class="muted" style="margin:0 0 4px;font-size:13px">${escapeHtml(f.summary)}</p>` : ""}
        </div>
      `;
      const secWrap = card.querySelector(".sommaire-sections");
      for (const sec of f.sections || []) {
        const range =
          sec.start_page === sec.end_page
            ? `p. ${sec.start_page}`
            : `p. ${sec.start_page}–${sec.end_page}`;
        const row = document.createElement("div");
        row.className = "sommaire-sec-row";
        row.innerHTML = `
          <div class="sommaire-sec-top">
            <span class="sommaire-sec-title">${escapeHtml(sec.title)}</span>
            <button type="button" class="cite-pill" data-drive-id="${escapeHtml(f.drive_id)}" data-page="${sec.start_page}">${escapeHtml(range)}</button>
          </div>
          ${sec.concepts?.length ? `<div class="concepts-row">${sec.concepts.map((c) => `<span class="concept-chip">${escapeHtml(c)}</span>`).join("")}</div>` : ""}
          ${sec.has_user_notes ? `<div class="user-note-callout">📝 Notes perso${sec.user_notes_summary ? ` : ${escapeHtml(sec.user_notes_summary)}` : ""}</div>` : ""}
        `;
        secWrap.appendChild(row);
      }
      els.sommaireTreeContainer.appendChild(card);
    }
  }

  // =========================================================================
  // Onglet 3 : Harness Chat IA
  // =========================================================================

  function getActiveThreadForCourse(courseId) {
    let chatsDoc = state.chatsByCourse[courseId];
    if (!chatsDoc) {
      chatsDoc = { schema_version: 1, course_id: courseId, threads: [] };
      state.chatsByCourse[courseId] = chatsDoc;
    }
    if (chatsDoc.threads.length === 0) {
      const defModel = state.studyConfig.default_chat_model || pickDefaultChatModel(state.models);
      chatsDoc.threads.push(createEmptyThread(courseId, defModel));
    }
    const tid = state.activeThreadByCourse[courseId];
    const found = chatsDoc.threads.find((t) => t.id === tid) || chatsDoc.threads[0];
    state.activeThreadByCourse[courseId] = found.id;
    return { chatsDoc, thread: found };
  }

  function updateContextMeter(thread) {
    const used = Number(thread?.last_usage?.prompt_tokens || 0);
    const limit = Number(thread?.last_usage?.limit || getModelLimit(els.chatModelSelect.value));
    const pct = limit > 0 ? Math.round((used * 100) / limit) : 0;
    const fmt = (n) => (n >= 1000 ? `${(n / 1000).toFixed(1)}k` : `${n}`);
    els.contextMeterPill.textContent = `${fmt(used)} / ${fmt(limit)} (${pct}%)`;
    els.contextMeterPill.classList.toggle("warn", pct >= 60 && pct < 80);
    els.contextMeterPill.classList.toggle("danger", pct >= 80);
  }

  async function renderChatTab() {
    const course = getActiveCourse();
    els.chatNoCourseCard.classList.toggle("hidden", Boolean(course));
    els.chatWorkspace.classList.toggle("hidden", !course);
    if (!course) return;

    await ensureCourseDataLoaded(course.folder_id);
    const { chatsDoc, thread } = getActiveThreadForCourse(course.folder_id);

    els.chatThreadSelect.innerHTML = "";
    for (const t of chatsDoc.threads) {
      const opt = document.createElement("option");
      opt.value = t.id;
      opt.textContent = t.title || "Session";
      if (t.id === thread.id) opt.selected = true;
      els.chatThreadSelect.appendChild(opt);
    }
    if (thread.model && state.models.some((m) => m.id === thread.model)) {
      els.chatModelSelect.value = thread.model;
    }

    // Extra courses checkboxes
    const others = (state.studyConfig.pinned_courses || []).filter((c) => c.folder_id !== course.folder_id);
    els.multiCourseToggleBtn.classList.toggle("hidden", others.length === 0);
    els.extraCoursesPanel.innerHTML = "";
    for (const oc of others) {
      const checked = (thread.extra_course_ids || []).includes(oc.folder_id);
      const lbl = document.createElement("label");
      lbl.className = "inline-label";
      lbl.innerHTML = `<input type="checkbox" ${checked ? "checked" : ""} /> <span>${escapeHtml(oc.title)}</span>`;
      lbl.querySelector("input").addEventListener("change", async (ev) => {
        const set = new Set(thread.extra_course_ids || []);
        if (ev.target.checked) {
          set.add(oc.folder_id);
          await ensureCourseDataLoaded(oc.folder_id);
        } else {
          set.delete(oc.folder_id);
        }
        thread.extra_course_ids = [...set];
        saveCourseChats(getToken, chatsDoc);
      });
      els.extraCoursesPanel.appendChild(lbl);
    }

    updateContextMeter(thread);
    renderChatMessages(thread);
  }

  function renderChatMessages(thread) {
    const wrap = els.chatMessagesContainer;
    wrap.innerHTML = "";

    if (thread.compacted_summary) {
      const ban = document.createElement("div");
      ban.className = "chat-compacted-banner";
      ban.textContent = "Session compactée — mémoire précédente conservée dans le contexte.";
      wrap.appendChild(ban);
    }

    if ((thread.messages || []).length === 0) {
      const empty = document.createElement("div");
      empty.className = "center-card";
      empty.style.marginTop = "16px";
      empty.innerHTML = `<h2 style="font-size:16px">Assistant prêt sur « ${escapeHtml(getActiveCourse()?.title || "")} »</h2><p class="muted" style="margin-bottom:0">Pose une question sur une formule, une page manuscrite ou demande une fiche / un QCM. L'IA lit les pages exactes à la demande.</p>`;
      wrap.appendChild(empty);
      return;
    }

    for (const msg of thread.messages) {
      if (msg.role === "user") {
        if (!msg.display_text) continue;
        const div = document.createElement("div");
        div.className = "chat-bubble user";
        div.textContent = msg.display_text;
        wrap.appendChild(div);
      } else if (msg.role === "function" && msg.tool_summary) {
        const log = document.createElement("div");
        log.className = "chat-tool-log";
        log.textContent = `🔧 ${msg.tool_summary}`;
        wrap.appendChild(log);
      } else if (msg.role === "model" && msg.display_text) {
        const div = document.createElement("div");
        div.className = "chat-bubble model";
        div.innerHTML = renderMarkdownWithKatex(msg.display_text);
        wrap.appendChild(div);
      }
    }
    wrap.scrollTop = wrap.scrollHeight;
  }

  async function handleSendChatMessage(ev) {
    ev.preventDefault();
    if (state.isChatStreaming) return;
    const course = getActiveCourse();
    if (!course) return;
    const text = els.chatTextarea.value.trim();
    if (!text) return;
    if (!state.geminiKey) {
      showToast("Ajoutez votre clé API Gemini dans Réglages.", "error");
      return;
    }

    const { chatsDoc, thread } = getActiveThreadForCourse(course.folder_id);
    for (const exId of thread.extra_course_ids || []) await ensureCourseDataLoaded(exId);

    const extraCourses = (thread.extra_course_ids || [])
      .map((id) => state.studyConfig.pinned_courses.find((c) => c.folder_id === id))
      .filter(Boolean);
    const revDoc = state.revisionsByCourse[course.folder_id] || emptyRevisionsDoc(course.folder_id);
    const systemInstruction = buildStudySystemInstruction({
      activeCourse: course,
      extraCourses,
      sommairesByCourseId: state.sommairesByCourse,
      revisionsDoc: revDoc,
    });

    const modelId = els.chatModelSelect.value || pickDefaultChatModel(state.models);
    els.chatTextarea.value = "";
    state.isChatStreaming = true;
    state.chatAbortCtrl = new AbortController();
    els.chatSendBtn.disabled = true;
    els.chatStopBtn.classList.remove("hidden");

    try {
      await runAgentChatTurn({
        thread,
        userText: text,
        apiKey: state.geminiKey,
        modelId,
        modelLimit: getModelLimit(modelId),
        systemInstruction,
        tree: state.tree,
        sommairesByCourseId: state.sommairesByCourse,
        getToken,
        extractPdfSubset: extractPdfSubsetInWorker,
        onSaveSheet: async (args) => {
          const sheet = { id: `sheet_${Date.now()}`, created_at: new Date().toISOString(), ...args };
          revDoc.sheets.unshift(sheet);
          state.revisionsByCourse[course.folder_id] = await saveCourseRevisions(getToken, revDoc);
          showToast(`Fiche « ${sheet.title} » enregistrée dans Révisions.`);
          return sheet;
        },
        onCreateQuiz: async (args) => {
          const quiz = { id: `qcm_${Date.now()}`, created_at: new Date().toISOString(), user_answers: [], ...args };
          revDoc.quizzes.unshift(quiz);
          state.revisionsByCourse[course.folder_id] = await saveCourseRevisions(getToken, revDoc);
          showToast(`QCM « ${quiz.title} » prêt dans Révisions.`);
          return quiz;
        },
        onUpdatePlan: async (args) => {
          revDoc.revision_plan = {
            exam_date: args.exam_date || "",
            generated_at: new Date().toISOString(),
            overview_md: args.overview_md || "",
            days: (args.days || []).map((d, di) => ({
              ...d,
              tasks: (d.tasks || []).map((t, ti) => ({ id: `t_${Date.now()}_${di}_${ti}`, ...t, done: false })),
            })),
          };
          state.revisionsByCourse[course.folder_id] = await saveCourseRevisions(getToken, revDoc);
          showToast("Plan de révision mis à jour dans Révisions.");
        },
        onRenderUpdate: (th) => {
          updateContextMeter(th);
          renderChatMessages(th);
        },
        onToolStatus: (statusTxt) => {
          els.chatToolStatusBar.classList.toggle("hidden", !statusTxt);
          els.chatToolStatusText.textContent = statusTxt || "";
        },
        signal: state.chatAbortCtrl.signal,
      });

      await saveCourseChats(getToken, chatsDoc, false);
    } catch (err) {
      if (err.name !== "AbortError") {
        showToast(err.message, "error", 6500);
      }
    } finally {
      state.isChatStreaming = false;
      state.chatAbortCtrl = null;
      els.chatSendBtn.disabled = false;
      els.chatStopBtn.classList.add("hidden");
      els.chatToolStatusBar.classList.add("hidden");
      renderChatMessages(thread);
      updateContextMeter(thread);
    }
  }

  // =========================================================================
  // Onglet 4 : Révisions (QCM, Fiches & Flashcards, Dernier cours, Plan)
  // =========================================================================

  async function renderRevisionsTab() {
    const course = getActiveCourse();
    els.revNoCourseCard.classList.toggle("hidden", Boolean(course));
    els.revWorkspace.classList.toggle("hidden", !course);
    if (!course) return;

    await ensureCourseDataLoaded(course.folder_id);
    const revDoc = state.revisionsByCourse[course.folder_id] || emptyRevisionsDoc(course.folder_id);
    state.revisionsByCourse[course.folder_id] = revDoc;

    // Bandeau points à renforcer
    const weak = revDoc.mastery.weak_topics || [];
    els.weakTopicsStrip.classList.toggle("hidden", weak.length === 0);
    if (weak.length > 0) {
      els.weakTopicsStrip.innerHTML =
        `<strong>Points à renforcer :</strong>` +
        weak
          .slice(0, 6)
          .map((w) => `<span class="weak-chip">${escapeHtml(w.topic)} (${w.misses})</span>`)
          .join("");
    }

    for (const btn of document.querySelectorAll(".subtab-btn")) {
      btn.classList.toggle("active", btn.dataset.revtab === state.revSubTab);
    }
    els.revSubQuiz.classList.toggle("hidden", state.revSubTab !== "quiz");
    els.revSubSheets.classList.toggle("hidden", state.revSubTab !== "sheets");
    els.revSubRecap.classList.toggle("hidden", state.revSubTab !== "recap");
    els.revSubPlan.classList.toggle("hidden", state.revSubTab !== "plan");

    if (state.revSubTab === "quiz") renderQuizSubtab(course, revDoc);
    else if (state.revSubTab === "sheets") renderSheetsSubtab(course, revDoc);
    else if (state.revSubTab === "recap") renderRecapSubtab(course, revDoc);
    else if (state.revSubTab === "plan") renderPlanSubtab(course, revDoc);
  }

  function renderQuizSubtab(course, revDoc) {
    const somFiles = Object.values(state.sommairesByCourse[course.folder_id]?.files || {});
    const wrap = els.revSubQuiz;
    wrap.innerHTML = `
      <div class="rev-card">
        <h3 style="margin:0 0 10px;font-size:15px">Générer un QCM ciblé</h3>
        <div style="display:flex;gap:8px;flex-wrap:wrap;align-items:center">
          <select id="quizFileFilter" class="select-input select-sm">
            <option value="">Tout le cours (${somFiles.length} fichiers)</option>
            ${somFiles.map((f) => `<option value="${escapeHtml(f.drive_id)}">${escapeHtml(f.title)}</option>`).join("")}
          </select>
          <select id="quizCountSelect" class="select-input select-sm">
            <option value="5">5 questions</option>
            <option value="10">10 questions</option>
            <option value="15">15 questions</option>
          </select>
          <select id="quizDiffSelect" class="select-input select-sm">
            <option value="Révision rapide">Révision rapide</option>
            <option value="Partiel" selected>Partiel</option>
            <option value="Difficile">Difficile</option>
          </select>
          <button id="genQuizBtn" class="btn btn-primary btn-xs" type="button">Générer le QCM</button>
        </div>
      </div>
    `;

    wrap.querySelector("#genQuizBtn").addEventListener("click", async (ev) => {
      const btn = ev.currentTarget;
      const fid = wrap.querySelector("#quizFileFilter").value;
      const count = Number(wrap.querySelector("#quizCountSelect").value || 5);
      const diff = wrap.querySelector("#quizDiffSelect").value;
      const modelId = els.revModelSelect.value || pickDefaultChatModel(state.models);
      btn.disabled = true;
      btn.textContent = "Génération…";
      try {
        await generateQuizFromCourse({
          course,
          sommaireDoc: state.sommairesByCourse[course.folder_id],
          revDoc,
          selectedDriveIds: fid ? [fid] : [],
          questionCount: count,
          difficulty: diff,
          apiKey: state.geminiKey,
          modelId,
          tree: state.tree,
          getToken,
          extractPdfSubset: extractPdfSubsetInWorker,
        });
        await saveCourseRevisions(getToken, revDoc, false);
        showToast("QCM généré !");
        renderRevisionsTab();
      } catch (err) {
        showToast(err.message, "error", 6000);
        btn.disabled = false;
        btn.textContent = "Générer le QCM";
      }
    });

    for (const quiz of revDoc.quizzes || []) {
      const card = document.createElement("div");
      card.className = "rev-card";
      const answeredCount = (quiz.questions || []).filter((_, i) => quiz.user_answers?.[i] !== undefined).length;
      const scoreCount = (quiz.questions || []).filter((q, i) => quiz.user_answers?.[i] === q.correct_index).length;
      card.innerHTML = `
        <div style="display:flex;justify-content:space-between;align-items:center;margin-bottom:8px">
          <strong>${escapeHtml(quiz.title)}</strong>
          <span class="status-pill">${answeredCount === quiz.questions.length ? `Score : ${scoreCount}/${quiz.questions.length}` : `${answeredCount}/${quiz.questions.length}`}</span>
        </div>
      `;

      (quiz.questions || []).forEach((q, qIdx) => {
        const qBox = document.createElement("div");
        qBox.style.marginTop = "12px";
        qBox.style.paddingTop = "10px";
        qBox.style.borderTop = "1px solid var(--border)";
        const userAns = quiz.user_answers?.[qIdx];
        const answered = userAns !== undefined;

        qBox.innerHTML = `<div style="font-weight:600;margin-bottom:6px">${qIdx + 1}. ${renderMarkdownWithKatex(q.question_md)}</div>`;

        (q.choices || []).forEach((ch, cIdx) => {
          const b = document.createElement("button");
          b.type = "button";
          b.className = "quiz-choice-btn";
          if (answered) {
            if (cIdx === q.correct_index) b.classList.add("correct");
            else if (cIdx === userAns) b.classList.add("wrong");
            b.disabled = true;
          }
          b.innerHTML = renderMarkdownWithKatex(ch);
          b.addEventListener("click", async () => {
            if (!Array.isArray(quiz.user_answers)) quiz.user_answers = [];
            quiz.user_answers[qIdx] = cIdx;
            recordMasteryResult(revDoc, {
              topic: q.topic,
              isCorrect: cIdx === q.correct_index,
              citeDriveId: q.cite_drive_id || "",
              citePage: q.cite_page || 1,
            });
            await saveCourseRevisions(getToken, revDoc, false);
            renderRevisionsTab();
          });
          qBox.appendChild(b);
        });

        if (answered) {
          const exp = document.createElement("div");
          exp.className = "user-note-callout";
          const citeHtml = q.cite_drive_id
            ? ` <button type="button" class="cite-pill" data-drive-id="${escapeHtml(q.cite_drive_id)}" data-page="${q.cite_page || 1}">Voir p. ${q.cite_page || 1}</button>`
            : "";
          exp.innerHTML = `${renderMarkdownWithKatex(q.explanation_md)}${citeHtml}`;
          qBox.appendChild(exp);
        }
        card.appendChild(qBox);
      });
      wrap.appendChild(card);
    }
  }

  function renderSheetsSubtab(course, revDoc) {
    const wrap = els.revSubSheets;
    wrap.innerHTML = `
      <div class="rev-card">
        <h3 style="margin:0 0 8px;font-size:15px">Créer une Fiche + Flashcards</h3>
        <div style="display:flex;gap:8px;flex-wrap:wrap">
          <input id="sheetTopicInput" type="text" class="text-input" style="flex:1;min-width:180px;padding:7px 11px" placeholder="Thème optionnel (ex: Équation de Langevin)…" />
          <button id="genSheetBtn" class="btn btn-primary btn-xs" type="button">Générer Fiche + Cartes</button>
        </div>
      </div>
    `;

    wrap.querySelector("#genSheetBtn").addEventListener("click", async (ev) => {
      const btn = ev.currentTarget;
      const topic = wrap.querySelector("#sheetTopicInput").value.trim();
      const modelId = els.revModelSelect.value || pickDefaultChatModel(state.models);
      btn.disabled = true;
      btn.textContent = "Génération…";
      try {
        await generateStudySheetAndFlashcards({
          course,
          sommaireDoc: state.sommairesByCourse[course.folder_id],
          revDoc,
          focusTopic: topic,
          apiKey: state.geminiKey,
          modelId,
          tree: state.tree,
          getToken,
          extractPdfSubset: extractPdfSubsetInWorker,
        });
        await saveCourseRevisions(getToken, revDoc, false);
        showToast("Fiche & flashcards ajoutées !");
        renderRevisionsTab();
      } catch (err) {
        showToast(err.message, "error", 6000);
        btn.disabled = false;
        btn.textContent = "Générer Fiche + Cartes";
      }
    });

    // Flashcards Deck
    const cards = revDoc.flashcards || [];
    if (cards.length > 0) {
      state.flashcardIdx = state.flashcardIdx % cards.length;
      const fc = cards[state.flashcardIdx];
      const deckCard = document.createElement("div");
      deckCard.className = "rev-card";
      deckCard.innerHTML = `
        <div style="display:flex;justify-content:space-between;align-items:center">
          <strong>Flashcards (${state.flashcardIdx + 1}/${cards.length}) · ${escapeHtml(fc.topic || "")}</strong>
          <span class="concept-chip">${escapeHtml(fc.status || "new")}</span>
        </div>
        <div class="flashcard-box">
          <div style="font-weight:600">${renderMarkdownWithKatex(fc.front_md)}</div>
          ${state.flashcardFlipped ? `<hr style="border:none;border-top:1px solid var(--border);margin:12px 0"><div>${renderMarkdownWithKatex(fc.back_md)}</div>` : ""}
        </div>
        <div style="display:flex;gap:8px;justify-content:space-between;flex-wrap:wrap;margin-top:10px">
          <button id="flipCardBtn" class="btn btn-secondary btn-xs" type="button">${state.flashcardFlipped ? "Masquer réponse" : "Révéler la réponse"}</button>
          <div style="display:flex;gap:6px">
            <button id="cardReviewBtn" class="btn btn-ghost btn-xs" type="button">À revoir</button>
            <button id="cardMasterBtn" class="btn btn-primary btn-xs" type="button">Maîtrisé ✓</button>
          </div>
        </div>
      `;
      deckCard.querySelector("#flipCardBtn").addEventListener("click", () => {
        state.flashcardFlipped = !state.flashcardFlipped;
        renderRevisionsTab();
      });
      deckCard.querySelector("#cardReviewBtn").addEventListener("click", async () => {
        fc.status = "review";
        recordMasteryResult(revDoc, { topic: fc.topic, isCorrect: false, citeDriveId: fc.cite_drive_id, citePage: fc.cite_page });
        state.flashcardIdx = (state.flashcardIdx + 1) % cards.length;
        state.flashcardFlipped = false;
        await saveCourseRevisions(getToken, revDoc, false);
        renderRevisionsTab();
      });
      deckCard.querySelector("#cardMasterBtn").addEventListener("click", async () => {
        fc.status = "mastered";
        recordMasteryResult(revDoc, { topic: fc.topic, isCorrect: true });
        state.flashcardIdx = (state.flashcardIdx + 1) % cards.length;
        state.flashcardFlipped = false;
        await saveCourseRevisions(getToken, revDoc, false);
        renderRevisionsTab();
      });
      wrap.appendChild(deckCard);
    }

    // Fiches interactives pliables
    for (const sheet of revDoc.sheets || []) {
      const sCard = document.createElement("div");
      sCard.className = "rev-card";
      sCard.innerHTML = `<h3 style="margin:0 0 10px">${escapeHtml(sheet.title)}</h3>`;
      for (const sec of sheet.sections || []) {
        const det = document.createElement("details");
        det.open = true;
        det.style.marginBottom = "8px";
        det.innerHTML = `
          <summary style="font-weight:600;cursor:pointer">${escapeHtml(sec.title)}</summary>
          <div style="padding:6px 0">${renderMarkdownWithKatex(sec.body_md)}</div>
          ${sec.hidden_details_md ? `<details style="background:var(--bg);padding:8px 10px;border-radius:8px;margin-top:4px"><summary style="cursor:pointer;font-size:12.5px;font-weight:600;color:var(--primary)">Révéler formule / démonstration</summary><div style="margin-top:6px">${renderMarkdownWithKatex(sec.hidden_details_md)}</div></details>` : ""}
        `;
        sCard.appendChild(det);
      }
      wrap.appendChild(sCard);
    }
  }

  function renderRecapSubtab(course, revDoc) {
    const wrap = els.revSubRecap;
    wrap.innerHTML = `
      <div class="rev-card" style="display:flex;justify-content:space-between;align-items:center;flex-wrap:wrap;gap:10px">
        <div>
          <strong>Résumé du dernier cours</strong>
          <div class="muted small" style="margin-top:2px">Analyse les derniers fichiers modifiés dans « ${escapeHtml(course.title)} ».</div>
        </div>
        <button id="genRecapBtn" class="btn btn-primary btn-xs" type="button">Générer le rappel</button>
      </div>
    `;

    wrap.querySelector("#genRecapBtn").addEventListener("click", async (ev) => {
      const btn = ev.currentTarget;
      const modelId = els.revModelSelect.value || pickDefaultChatModel(state.models);
      btn.disabled = true;
      btn.textContent = "Analyse…";
      try {
        await generateLastLessonRecap({
          course,
          courseFiles: collectCourseFiles(state.tree, course.folder_id),
          sommaireDoc: state.sommairesByCourse[course.folder_id],
          revDoc,
          apiKey: state.geminiKey,
          modelId,
          tree: state.tree,
          getToken,
          extractPdfSubset: extractPdfSubsetInWorker,
        });
        await saveCourseRevisions(getToken, revDoc, false);
        renderRevisionsTab();
      } catch (err) {
        showToast(err.message, "error", 6000);
        btn.disabled = false;
        btn.textContent = "Générer le rappel";
      }
    });

    if (revDoc.last_recap?.recap_md) {
      const card = document.createElement("div");
      card.className = "rev-card";
      card.innerHTML = renderMarkdownWithKatex(revDoc.last_recap.recap_md);
      wrap.appendChild(card);
    }
  }

  function renderPlanSubtab(course, revDoc) {
    const wrap = els.revSubPlan;
    const prevDate = revDoc.revision_plan?.exam_date || "";
    const prevHours = revDoc.revision_plan?.hours_per_day || 2;
    wrap.innerHTML = `
      <div class="rev-card">
        <h3 style="margin:0 0 10px;font-size:15px">Planificateur de révisions</h3>
        <div style="display:flex;gap:8px;flex-wrap:wrap;align-items:center">
          <input id="planExamDate" type="date" class="select-input select-sm" value="${escapeHtml(prevDate)}" />
          <input id="planHoursInput" type="number" min="1" max="12" value="${prevHours}" class="select-input select-sm" style="width:80px" title="Heures par jour" />
          <span class="muted small" style="margin:0">h / jour</span>
          <button id="genPlanBtn" class="btn btn-primary btn-xs" type="button">Générer le plan</button>
        </div>
      </div>
    `;

    wrap.querySelector("#genPlanBtn").addEventListener("click", async (ev) => {
      const btn = ev.currentTarget;
      const examDate = wrap.querySelector("#planExamDate").value;
      const hoursPerDay = Number(wrap.querySelector("#planHoursInput").value || 2);
      const modelId = els.revModelSelect.value || pickDefaultChatModel(state.models);
      btn.disabled = true;
      btn.textContent = "Planification…";
      try {
        await generateRevisionPlan({
          course,
          sommaireDoc: state.sommairesByCourse[course.folder_id],
          revDoc,
          examDate,
          hoursPerDay,
          apiKey: state.geminiKey,
          modelId,
        });
        await saveCourseRevisions(getToken, revDoc, false);
        renderRevisionsTab();
      } catch (err) {
        showToast(err.message, "error", 6000);
        btn.disabled = false;
        btn.textContent = "Générer le plan";
      }
    });

    const plan = revDoc.revision_plan;
    if (plan) {
      const ov = document.createElement("div");
      ov.className = "rev-card";
      ov.innerHTML = renderMarkdownWithKatex(plan.overview_md || "");
      wrap.appendChild(ov);

      for (const day of plan.days || []) {
        const dCard = document.createElement("div");
        dCard.className = "rev-card";
        dCard.innerHTML = `<div style="font-weight:700;margin-bottom:8px">${escapeHtml(day.day_label)} — ${escapeHtml(day.focus_topic)}</div>`;
        for (const t of day.tasks || []) {
          const row = document.createElement("div");
          row.className = `plan-task-row${t.done ? " done" : ""}`;
          row.innerHTML = `
            <input type="checkbox" ${t.done ? "checked" : ""} id="${escapeHtml(t.id)}" />
            <label for="${escapeHtml(t.id)}" style="flex:1;cursor:pointer">${escapeHtml(t.label)}</label>
            ${t.drive_id ? `<button type="button" class="cite-pill" data-drive-id="${escapeHtml(t.drive_id)}" data-page="${t.start_page || 1}">p. ${t.start_page || 1}</button>` : ""}
          `;
          row.querySelector("input").addEventListener("change", async (e) => {
            t.done = e.target.checked;
            await saveCourseRevisions(getToken, revDoc, false);
            renderRevisionsTab();
          });
          dCard.appendChild(row);
        }
        wrap.appendChild(dCard);
      }
    }
  }

  // =========================================================================
  // Modale Réglages & Événements globaux
  // =========================================================================

  async function openSettingsModal() {
    els.modalClientIdInput.value = state.clientId;
    els.modalGeminiKeyInput.value = state.geminiKey;
    els.modalOriginLabel.textContent = window.location.origin;
    els.modalReferrerLabel.textContent = `${window.location.origin}/*`;
    refreshAllModelSelectors();
    const stats = await getPdfCacheStats();
    els.cacheStatsText.textContent = `${stats.count} PDF en cache · ${formatBytes(stats.totalBytes) || "0 Ko"}`;
    els.settingsModal.classList.remove("hidden");
  }

  const closeSettingsModal = () => els.settingsModal.classList.add("hidden");

  els.refreshModelsBtn.addEventListener("click", async () => {
    const key = saveGeminiApiKey(els.modalGeminiKeyInput.value);
    state.geminiKey = key;
    if (!key) return showToast("Saisissez une clé API Gemini d'abord.", "error");
    els.refreshModelsBtn.disabled = true;
    try {
      state.models = await fetchAvailableModels(key, true);
      refreshAllModelSelectors();
      showToast(`${state.models.length} modèles Gemini chargés !`);
    } catch (err) {
      showToast(err.message, "error", 6000);
    } finally {
      els.refreshModelsBtn.disabled = false;
    }
  });

  els.saveSettingsBtn.addEventListener("click", async () => {
    state.clientId = saveClientId(els.modalClientIdInput.value);
    state.geminiKey = saveGeminiApiKey(els.modalGeminiKeyInput.value);
    state.studyConfig.default_sommaire_model = els.modalSommaireModelSelect.value || "";
    if (state.geminiKey && state.models.length === 0) {
      await hydrateModelsIfKeyPresent(true);
    }
    refreshAllModelSelectors();
    await saveStudyConfig(getToken, state.studyConfig, true);
    closeSettingsModal();
    updateTopbarAuthState();
    showToast("Réglages enregistrés.");
  });

  els.forceCloudSyncBtn.addEventListener("click", async () => {
    await syncCloudStudySpace();
    showToast("Synchronisation appDataFolder terminée.");
  });

  els.clearCacheBtn.addEventListener("click", async () => {
    await clearPdfCache();
    if (state.tree) {
      state.tree = await buildTreeFromIndex(await getDriveIndex());
      renderExplorer();
    }
    els.cacheStatsText.textContent = "0 PDF en cache · 0 Ko";
    showToast("Cache PDF vidé.");
  });

  els.clientIdForm.addEventListener("submit", (ev) => {
    ev.preventDefault();
    const val = saveClientId(els.clientIdInput.value);
    if (!val) return;
    state.clientId = val;
    updateTopbarAuthState();
    renderAuthView();
  });

  for (const btn of document.querySelectorAll(".nav-tab, .bottom-nav-btn")) {
    btn.addEventListener("click", () => switchTab(btn.dataset.tab));
  }
  els.goToFilesPinBtn.addEventListener("click", () => switchTab("files"));
  els.chatGoToFilesBtn.addEventListener("click", () => switchTab("files"));

  for (const sel of [els.sommaireCourseSelect, els.chatCourseSelect, els.revCourseSelect]) {
    sel.addEventListener("change", async (ev) => {
      state.activeCourseId = ev.target.value;
      populateCourseSelectors();
      await ensureCourseDataLoaded(state.activeCourseId);
      if (state.activeTab === "sommaires") renderSommairesTab();
      else if (state.activeTab === "chat") renderChatTab();
      else if (state.activeTab === "revisions") renderRevisionsTab();
    });
  }

  els.autoUpdateHoursSelect.addEventListener("change", async (ev) => {
    const course = getActiveCourse();
    if (!course) return;
    course.auto_update_hours = Number(ev.target.value || 0);
    await saveStudyConfig(getToken, state.studyConfig, false);
    showToast("Fréquence de mise à jour enregistrée.");
  });

  els.updateSommaireBtn.addEventListener("click", () => {
    const course = getActiveCourse();
    if (course) runSommaireUpdateForCourse(course, false);
  });

  els.exportSommaireMdBtn.addEventListener("click", () => {
    const course = getActiveCourse();
    if (!course) return;
    const md = formatSommaireAsMarkdown(course, state.sommairesByCourse[course.folder_id]);
    triggerPdfDownload(
      new Blob([md], { type: "text/markdown;charset=utf-8" }),
      `Sommaire_${sanitizeFilename(course.title)}.md`
    );
  });

  els.unpinCourseBtn.addEventListener("click", async () => {
    const course = getActiveCourse();
    if (!course) return;
    await togglePinCourse({ id: course.folder_id, title: course.title });
    renderSommairesTab();
  });

  els.multiCourseToggleBtn.addEventListener("click", () => {
    state.showExtraCourses = !state.showExtraCourses;
    els.extraCoursesPanel.classList.toggle("hidden", !state.showExtraCourses);
  });

  els.chatThreadSelect.addEventListener("change", (ev) => {
    const course = getActiveCourse();
    if (course) {
      state.activeThreadByCourse[course.folder_id] = ev.target.value;
      renderChatTab();
    }
  });

  els.newThreadBtn.addEventListener("click", async () => {
    const course = getActiveCourse();
    if (!course) return;
    const chatsDoc = state.chatsByCourse[course.folder_id];
    const th = createEmptyThread(course.folder_id, els.chatModelSelect.value);
    chatsDoc.threads.unshift(th);
    state.activeThreadByCourse[course.folder_id] = th.id;
    await saveCourseChats(getToken, chatsDoc, false);
    renderChatTab();
  });

  els.compactThreadBtn.addEventListener("click", async () => {
    const course = getActiveCourse();
    if (!course || state.isChatStreaming) return;
    const { chatsDoc, thread } = getActiveThreadForCourse(course.folder_id);
    const modelId = els.chatModelSelect.value || pickDefaultChatModel(state.models);
    const revDoc = state.revisionsByCourse[course.folder_id];
    const sysInst = buildStudySystemInstruction({
      activeCourse: course,
      sommairesByCourseId: state.sommairesByCourse,
      revisionsDoc: revDoc,
    });
    els.compactThreadBtn.disabled = true;
    try {
      await compactThread({
        thread,
        apiKey: state.geminiKey,
        modelId,
        modelLimit: getModelLimit(modelId),
        systemInstruction: sysInst,
      });
      await saveCourseChats(getToken, chatsDoc, false);
      renderChatTab();
      showToast("Conversation compactée et contexte libéré !");
    } catch (err) {
      showToast(err.message, "error");
    } finally {
      els.compactThreadBtn.disabled = false;
    }
  });

  els.chatInputForm.addEventListener("submit", handleSendChatMessage);
  els.chatStopBtn.addEventListener("click", () => state.chatAbortCtrl?.abort());
  els.chatTextarea.addEventListener("keydown", (ev) => {
    if (ev.key === "Enter" && !ev.shiftKey && window.innerWidth > 760) {
      ev.preventDefault();
      els.chatInputForm.requestSubmit();
    }
  });

  for (const btn of document.querySelectorAll(".subtab-btn")) {
    btn.addEventListener("click", () => {
      state.revSubTab = btn.dataset.revtab;
      renderRevisionsTab();
    });
  }

  els.settingsBtn.addEventListener("click", openSettingsModal);
  els.closeSettingsBtn.addEventListener("click", closeSettingsModal);
  els.settingsModal.addEventListener("click", (ev) => {
    if (ev.target === els.settingsModal) closeSettingsModal();
  });

  els.loginBtn.addEventListener("click", handleInteractiveLogin);
  els.bannerLoginBtn.addEventListener("click", handleInteractiveLogin);
  els.logoutBtn.addEventListener("click", handleLogout);
  els.refreshBtn.addEventListener("click", () => Promise.all([syncLiveTree(true), syncCloudStudySpace()]));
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
    for (const id of collectAllFolderIds(state.tree.root_folders)) state.openFolders.add(id);
    renderExplorer();
  });
  els.collapseAllBtn.addEventListener("click", () => {
    state.openFolders.clear();
    renderExplorer();
  });

  window.addEventListener("online", updateOnlineIndicators);
  window.addEventListener("offline", updateOnlineIndicators);

  initApp();
})();
