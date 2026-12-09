import { SYNC_FOLDER_NAME } from "./config.js";
import { getCachedPdfMap, getDriveIndex, saveDriveIndex } from "./cache_idb.js";

const DRIVE_API = "https://www.googleapis.com/drive/v3";
const DRIVE_SCOPE_READONLY = "https://www.googleapis.com/auth/drive.readonly";
const DRIVE_SCOPE_APPDATA = "https://www.googleapis.com/auth/drive.appdata";
const DRIVE_SCOPE = `${DRIVE_SCOPE_READONLY} ${DRIVE_SCOPE_APPDATA}`;
const NOTEIN_MIME_NOTE = "application/vnd.notein-apps.dbfile";
const NOTEIN_MIME_FOLDER = "application/vnd.notein-apps.folders";
const CLIENT_ID_STORAGE_KEY = "notein_google_client_id_v1";
const SESSION_STORAGE_KEY = "notein_oauth_session_v1";

export function getSavedClientId(defaultId = "") {
  const saved = (localStorage.getItem(CLIENT_ID_STORAGE_KEY) || "").trim();
  return saved || (defaultId || "").trim();
}

export function saveClientId(clientId) {
  const clean = (clientId || "").trim();
  if (clean) {
    localStorage.setItem(CLIENT_ID_STORAGE_KEY, clean);
  } else {
    localStorage.removeItem(CLIENT_ID_STORAGE_KEY);
  }
  return clean;
}

export function loadStoredSession() {
  try {
    const raw = localStorage.getItem(SESSION_STORAGE_KEY);
    if (!raw) return null;
    const obj = JSON.parse(raw);
    if (!obj || !obj.access_token || !obj.expires_at) return null;
    return obj;
  } catch {
    return null;
  }
}

export function clearStoredSession() {
  localStorage.removeItem(SESSION_STORAGE_KEY);
}

function saveStoredSession(session) {
  localStorage.setItem(SESSION_STORAGE_KEY, JSON.stringify(session));
}

export function hasAppDataScope(session) {
  const sc = String(session?.scope || "");
  return sc.includes("drive.appdata");
}

export function isSessionValid(session) {
  return Boolean(
    session &&
      session.access_token &&
      Number(session.expires_at) > Date.now() + 30_000 &&
      hasAppDataScope(session)
  );
}

async function fetchUserEmail(accessToken) {
  try {
    const resp = await fetch(
      `${DRIVE_API}/about?fields=user(emailAddress,displayName)`,
      { headers: { Authorization: `Bearer ${accessToken}` } }
    );
    if (!resp.ok) return null;
    const data = await resp.json();
    return data?.user?.emailAddress || data?.user?.displayName || null;
  } catch {
    return null;
  }
}

export async function requestGoogleAccessToken(clientId, interactive = true) {
  if (!clientId) {
    throw new Error("Client ID Google Web OAuth manquant.");
  }
  if (!navigator.onLine) {
    throw new Error("Appareil hors ligne : connexion Google impossible.");
  }

  // Attendre brièvement que Google Identity Services finisse de charger (async defer)
  for (let i = 0; i < 25; i++) {
    if (window.google?.accounts?.oauth2?.initTokenClient) break;
    await new Promise((r) => setTimeout(r, 150));
  }
  if (!window.google?.accounts?.oauth2?.initTokenClient) {
    throw new Error(
      "Le script Google Identity Services n'a pas pu charger. Vérifiez votre connexion."
    );
  }

  const prev = loadStoredSession();

  const tokenResp = await new Promise((resolve, reject) => {
    try {
      const client = window.google.accounts.oauth2.initTokenClient({
        client_id: clientId,
        scope: DRIVE_SCOPE,
        hint: prev?.email || undefined,
        callback: (resp) => {
          if (resp && resp.access_token) {
            resolve(resp);
          } else {
            reject(
              new Error(resp?.error_description || resp?.error || "Autorisation refusée.")
            );
          }
        },
        error_callback: (err) => {
          reject(new Error(err?.message || err?.type || "Fenêtre OAuth fermée ou bloquée."));
        },
      });
      client.requestAccessToken({
        prompt: interactive ? (prev?.email ? "" : "select_account") : "none",
      });
    } catch (e) {
      reject(e);
    }
  });

  const expiresIn = Number(tokenResp.expires_in || 3500);
  const email = (await fetchUserEmail(tokenResp.access_token)) || prev?.email || null;
  const session = {
    access_token: tokenResp.access_token,
    expires_at: Date.now() + expiresIn * 1000,
    scope: tokenResp.scope || DRIVE_SCOPE,
    email,
  };
  saveStoredSession(session);
  return session;
}

export async function getValidToken(clientId) {
  const session = loadStoredSession();
  if (isSessionValid(session)) {
    return session.access_token;
  }
  if (session?.email && clientId && navigator.onLine) {
    try {
      const refreshed = await requestGoogleAccessToken(clientId, false);
      return refreshed.access_token;
    } catch {
      // L'utilisateur devra cliquer sur Se connecter
    }
  }
  const err = new Error("Session Google expirée. Appuyez sur « Se connecter » pour la renouveler.");
  err.code = "AUTH_EXPIRED";
  throw err;
}

async function driveJsonFetch(url, accessToken) {
  const resp = await fetch(url, {
    headers: { Authorization: `Bearer ${accessToken}` },
  });
  if (resp.status === 401) {
    const err = new Error("Jeton Google Drive expiré.");
    err.code = "AUTH_EXPIRED";
    throw err;
  }
  if (!resp.ok) {
    const txt = await resp.text().catch(() => "");
    throw new Error(`Erreur Google Drive (${resp.status}) : ${txt.slice(0, 200)}`);
  }
  return resp.json();
}

export async function findSyncFolderId(accessToken, folderName = SYNC_FOLDER_NAME) {
  const q = `name = '${folderName.replace(/'/g, "\\'")}' and mimeType = 'application/vnd.google-apps.folder' and trashed = false`;
  const params = new URLSearchParams({
    q,
    spaces: "drive",
    fields: "files(id,name)",
    pageSize: "10",
  });
  const data = await driveJsonFetch(`${DRIVE_API}/files?${params}`, accessToken);
  const files = data.files || [];
  if (files.length === 0) {
    throw new Error(
      `Dossier « ${folderName} » introuvable à la racine de votre Google Drive.`
    );
  }
  return files[0].id;
}

export async function listSyncFiles(accessToken, folderId) {
  const all = [];
  let pageToken = "";
  const q = `'${folderId}' in parents and trashed = false`;

  do {
    const params = new URLSearchParams({
      q,
      spaces: "drive",
      pageSize: "1000",
      fields: "nextPageToken,files(id,name,mimeType,size,modifiedTime,version,properties)",
    });
    if (pageToken) params.set("pageToken", pageToken);
    const data = await driveJsonFetch(`${DRIVE_API}/files?${params}`, accessToken);
    for (const f of data.files || []) {
      all.push({
        drive_id: f.id,
        name: f.name || "",
        mime_type: f.mimeType || "",
        size: Number(f.size || 0),
        modified_time: f.modifiedTime || "",
        version: String(f.version || ""),
        properties: f.properties || {},
      });
    }
    pageToken = data.nextPageToken || "";
  } while (pageToken);

  return all;
}

function parseDriveProperties(rf) {
  const props = rf.properties || {};
  const mime = rf.mime_type || props.mimeType || "";

  let kind = null;
  if (mime === NOTEIN_MIME_FOLDER || "folderId" in props) {
    kind = "folder";
  } else if (mime === NOTEIN_MIME_NOTE || "noteId" in props) {
    kind = "note";
  }

  const meta = {};
  const uid = kind === "folder" ? props.folderId : props.noteId;
  if (uid && uid !== "null") {
    meta.id = uid;
  }
  if (props.title !== undefined && props.title !== "null") {
    meta.title = props.title;
  }
  if (props.parentId !== undefined) {
    meta.parentId = !props.parentId || props.parentId === "null" ? null : props.parentId;
  }
  if (props.inTrashBin !== undefined) {
    meta.inTrashBin = String(props.inTrashBin).trim().toLowerCase() === "true";
  }
  if (props.favorite !== undefined) {
    meta.favorite = String(props.favorite).trim().toLowerCase() === "true";
  }
  if (props.lastModificationTime !== undefined) {
    const n = Number(props.lastModificationTime);
    if (Number.isFinite(n)) meta.lastModificationTime = n;
  }
  if (props.sort !== undefined) {
    const n = Number(props.sort);
    if (Number.isFinite(n)) meta.sortKey = n;
  }
  return { kind, meta };
}

function deriveNoteTitle(rf, propTitle) {
  if (propTitle && propTitle.trim()) return propTitle;
  const stem = rf.name.replace(/\.dbfile$/i, "");
  const m = stem.match(
    /^(.+)_[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/
  );
  return m ? m[1] : stem || "Sans titre";
}

function mergeDriveProperties(rf, baseKind, baseMeta) {
  const { kind: propKind, meta: propMeta } = parseDriveProperties(rf);
  const finalKind = propKind || baseKind || "unknown";
  const merged = { ...(baseMeta || {}), ...propMeta };
  if (finalKind === "note" && !merged.title) {
    merged.title = deriveNoteTitle(rf);
  }
  return {
    drive_id: rf.drive_id,
    drive_name: rf.name,
    mime_type: rf.mime_type,
    size: rf.size,
    modified_time: rf.modified_time,
    version: rf.version,
    kind: finalKind,
    meta: merged,
  };
}

function argb32ToHex(colorInt) {
  const rgb = (Number(colorInt) >>> 0) & 0x00ffffff;
  return "#" + rgb.toString(16).padStart(6, "0");
}

function normalizeParentId(val) {
  if (typeof val !== "string") return null;
  const t = val.trim();
  if (!t || t.toLowerCase() === "null") return null;
  return t;
}

function compareFreshness(a, b) {
  const aLmt = Number(a.meta?.lastModificationTime || 0);
  const bLmt = Number(b.meta?.lastModificationTime || 0);
  if (aLmt !== bLmt) return aLmt - bLmt;
  if (a.modified_time !== b.modified_time) {
    return a.modified_time < b.modified_time ? -1 : 1;
  }
  const aVer = Number(a.version || 0);
  const bVer = Number(b.version || 0);
  return aVer - bVer;
}

export async function syncDriveAndSaveIndex(accessToken, inspectZipFn) {
  const prevIndex = (await getDriveIndex()) || { items: {} };
  const prevItems = prevIndex.items || {};

  let folderId = prevIndex.folder_id;
  let remoteFiles;
  if (folderId) {
    try {
      remoteFiles = await listSyncFiles(accessToken, folderId);
    } catch {
      folderId = await findSyncFolderId(accessToken);
      remoteFiles = await listSyncFiles(accessToken, folderId);
    }
  } else {
    folderId = await findSyncFolderId(accessToken);
    remoteFiles = await listSyncFiles(accessToken, folderId);
  }

  const newItems = {};
  const folderArchivesToFetch = [];

  for (const rf of remoteFiles) {
    const cached = prevItems[rf.drive_id];
    const { kind: propKind } = parseDriveProperties(rf);
    const kind = propKind || (rf.mime_type === NOTEIN_MIME_FOLDER ? "folder" : rf.mime_type === NOTEIN_MIME_NOTE ? "note" : null);

    if (
      cached &&
      cached.modified_time === rf.modified_time &&
      cached.size === rf.size &&
      (cached.kind === "folder" || cached.kind === "note")
    ) {
      newItems[rf.drive_id] = mergeDriveProperties(rf, cached.kind, cached.meta);
      continue;
    }

    if (kind === "note") {
      // Arborescence 100 % issue des properties Drive : 0 octet .dbfile téléchargé au sync !
      newItems[rf.drive_id] = mergeDriveProperties(rf, "note", {});
    } else if (kind === "folder") {
      // Petit fichier .folders (~25 Ko) : téléchargé une seule fois pour coverColor
      folderArchivesToFetch.push(rf);
    }
  }

  let downloadedBytes = 0;
  if (folderArchivesToFetch.length > 0 && inspectZipFn) {
    const concurrency = 8;
    let cursor = 0;

    async function workerLoop() {
      while (cursor < folderArchivesToFetch.length) {
        const rf = folderArchivesToFetch[cursor++];
        try {
          const resp = await fetch(`${DRIVE_API}/files/${encodeURIComponent(rf.drive_id)}?alt=media`, {
            headers: { Authorization: `Bearer ${accessToken}` },
          });
          if (!resp.ok) {
            newItems[rf.drive_id] = mergeDriveProperties(rf, "folder", {});
            continue;
          }
          const buf = await resp.arrayBuffer();
          downloadedBytes += buf.byteLength;
          const inspected = await inspectZipFn(buf, rf.mime_type);
          newItems[rf.drive_id] = mergeDriveProperties(
            rf,
            inspected?.kind === "folder" ? "folder" : "folder",
            inspected?.meta || {}
          );
        } catch {
          newItems[rf.drive_id] = mergeDriveProperties(rf, "folder", {});
        }
      }
    }

    await Promise.all(
      Array.from({ length: Math.min(concurrency, folderArchivesToFetch.length) }, workerLoop)
    );
  }

  const nextIndex = {
    schema_version: 2,
    folder_id: folderId,
    synced_at: new Date().toISOString(),
    last_sync_bytes: downloadedBytes,
    items: newItems,
  };
  await saveDriveIndex(nextIndex);
  return nextIndex;
}

export async function buildTreeFromIndex(indexObj) {
  const cachedPdfMap = await getCachedPdfMap();
  const items = Object.values(indexObj?.items || {});

  // 0. Déduplication par UUID Notein avant filtrage corbeille
  const latestFolders = new Map();
  const latestNotes = new Map();

  for (const item of items) {
    const uid =
      typeof item.meta?.id === "string" && item.meta.id ? item.meta.id : item.drive_id;
    if (item.kind === "folder") {
      const prev = latestFolders.get(uid);
      if (!prev || compareFreshness(item, prev) > 0) {
        latestFolders.set(uid, item);
      }
    } else if (item.kind === "note") {
      const prev = latestNotes.get(uid);
      if (!prev || compareFreshness(item, prev) > 0) {
        latestNotes.set(uid, item);
      }
    }
  }

  // 1. Dossiers & propagation corbeille
  const rawFolders = new Map();
  const trashedFolders = new Set();

  for (const [fid, item] of latestFolders.entries()) {
    if (item.meta?.inTrashBin) {
      trashedFolders.add(fid);
      continue;
    }
    const title =
      typeof item.meta?.title === "string" && item.meta.title
        ? item.meta.title
        : item.drive_name;
    const color_hex =
      typeof item.meta?.coverColor === "number"
        ? argb32ToHex(item.meta.coverColor)
        : "#64748b";
    const parent_id = normalizeParentId(item.meta?.parentId);

    rawFolders.set(fid, {
      id: fid,
      drive_id: item.drive_id,
      title,
      color_hex,
      parent_id,
      favorite: Boolean(item.meta?.favorite),
      last_modification_ms: Number(item.meta?.lastModificationTime || 0),
      subfolders: [],
      notes: [],
      note_count: 0,
    });
  }

  const activeFolders = new Map();
  for (const [fid, node] of rawFolders.entries()) {
    let cur = node.parent_id;
    const seen = new Set();
    let trashed = false;
    while (cur) {
      if (seen.has(cur)) break;
      seen.add(cur);
      if (trashedFolders.has(cur)) {
        trashed = true;
        break;
      }
      cur = rawFolders.get(cur)?.parent_id || null;
    }
    if (trashed) {
      trashedFolders.add(fid);
    } else {
      activeFolders.set(fid, node);
    }
  }

  // 2. Notes
  const rootNotes = [];
  let totalNotes = 0;
  let cachedPdfs = 0;

  for (const item of latestNotes.values()) {
    if (item.meta?.inTrashBin) continue;
    const pid = normalizeParentId(item.meta?.parentId);
    if (pid && trashedFolders.has(pid)) continue;

    const cachedPdf = cachedPdfMap.get(item.drive_id);
    const isCached = Boolean(cachedPdf && cachedPdf.modified_time === item.modified_time);
    if (isCached) cachedPdfs += 1;

    const title =
      typeof item.meta?.title === "string" && item.meta.title
        ? item.meta.title
        : deriveNoteTitle({ name: item.drive_name });

    const noteNode = {
      drive_id: item.drive_id,
      drive_name: item.drive_name,
      note_id: typeof item.meta?.id === "string" ? item.meta.id : "",
      title,
      parent_id: pid,
      total_pages: Number(item.meta?.totalPagesCount || 0),
      has_embedded_pdf: Boolean(item.meta?.pdfInfo),
      favorite: Boolean(item.meta?.favorite),
      size_bytes: Number(item.size || 0),
      modified_time: item.modified_time || "",
      last_modification_ms: Number(item.meta?.lastModificationTime || 0),
      is_cached_pdf: isCached,
      cached_filename: isCached ? cachedPdf.filename : null,
    };
    totalNotes += 1;

    if (pid && activeFolders.has(pid)) {
      activeFolders.get(pid).notes.push(noteNode);
    } else {
      rootNotes.push(noteNode);
    }
  }

  // 3. Hiérarchie sans cycle
  const totalFolders = activeFolders.size;
  const parentLinks = new Map();
  for (const [fid, fnode] of activeFolders.entries()) {
    parentLinks.set(fid, fnode.parent_id);
  }

  function wouldCycle(childId, candParent) {
    let cur = candParent;
    const seen = new Set([childId]);
    while (cur) {
      if (seen.has(cur)) return true;
      seen.add(cur);
      cur = parentLinks.get(cur) || null;
    }
    return false;
  }

  const childrenByParent = new Map();
  const rootIds = [];
  for (const [fid, pid] of parentLinks.entries()) {
    if (pid && parentLinks.has(pid) && !wouldCycle(fid, pid)) {
      if (!childrenByParent.has(pid)) childrenByParent.set(pid, []);
      childrenByParent.get(pid).push(fid);
    } else {
      rootIds.push(fid);
    }
  }

  function assembleFolder(fid) {
    const fnode = activeFolders.get(fid);
    if (!fnode) return null;
    activeFolders.delete(fid);
    const childIds = childrenByParent.get(fid) || [];
    for (const cid of childIds) {
      const sub = assembleFolder(cid);
      if (sub) fnode.subfolders.push(sub);
    }
    fnode.subfolders.sort((a, b) => a.title.toLowerCase().localeCompare(b.title.toLowerCase()));
    fnode.notes.sort((a, b) => a.title.toLowerCase().localeCompare(b.title.toLowerCase()));
    const subSum = fnode.subfolders.reduce((acc, s) => acc + s.note_count, 0);
    fnode.note_count = fnode.notes.length + subSum;
    return fnode;
  }

  const rootFolders = rootIds.map(assembleFolder).filter(Boolean);
  rootFolders.sort((a, b) => a.title.toLowerCase().localeCompare(b.title.toLowerCase()));
  rootNotes.sort((a, b) => a.title.toLowerCase().localeCompare(b.title.toLowerCase()));

  return {
    root_folders: rootFolders,
    root_notes: rootNotes,
    stats: {
      total_folders: totalFolders,
      total_notes: totalNotes,
      cached_pdfs: cachedPdfs,
      synced_at: indexObj?.synced_at || null,
      last_sync_bytes: Number(indexObj?.last_sync_bytes || 0),
    },
  };
}

export async function downloadDriveFileWithProgress(
  accessToken,
  driveId,
  expectedSize,
  onProgress
) {
  const resp = await fetch(`${DRIVE_API}/files/${encodeURIComponent(driveId)}?alt=media`, {
    headers: { Authorization: `Bearer ${accessToken}` },
  });
  if (resp.status === 401) {
    const err = new Error("Session Google Drive expirée. Reconnectez-vous.");
    err.code = "AUTH_EXPIRED";
    throw err;
  }
  if (!resp.ok) {
    throw new Error(`Téléchargement Drive impossible (HTTP ${resp.status})`);
  }

  const headerLen = Number(resp.headers.get("content-length") || 0);
  const totalBytes = headerLen > 0 ? headerLen : Number(expectedSize || 0);

  if (!resp.body || !resp.body.getReader) {
    const buf = await resp.arrayBuffer();
    if (onProgress) onProgress(buf.byteLength, buf.byteLength);
    return buf;
  }

  const reader = resp.body.getReader();
  const chunks = [];
  let loaded = 0;

  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    chunks.push(value);
    loaded += value.byteLength;
    if (onProgress) onProgress(loaded, totalBytes);
  }

  const combined = new Uint8Array(loaded);
  let offset = 0;
  for (const chunk of chunks) {
    combined.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return combined.buffer;
}

export function findFolderById(tree, folderId) {
  if (!tree || !folderId) return null;
  function walk(folders) {
    for (const f of folders) {
      if (f.id === folderId) return f;
      const nested = walk(f.subfolders || []);
      if (nested) return nested;
    }
    return null;
  }
  return walk(tree.root_folders || []);
}

export function collectCourseFiles(tree, courseFolderId) {
  const rootFolder = findFolderById(tree, courseFolderId);
  if (!rootFolder) return [];
  const files = [];
  function walk(folder, relPath) {
    for (const n of folder.notes || []) {
      files.push({
        ...n,
        folder_path: relPath,
      });
    }
    for (const sub of folder.subfolders || []) {
      const nextPath = relPath ? `${relPath} / ${sub.title}` : sub.title;
      walk(sub, nextPath);
    }
  }
  walk(rootFolder, "");
  return files;
}

export function findNoteInTree(tree, driveId) {
  if (!tree || !driveId) return null;
  for (const n of tree.root_notes || []) {
    if (n.drive_id === driveId) return n;
  }
  function walk(folders) {
    for (const f of folders) {
      for (const n of f.notes || []) {
        if (n.drive_id === driveId) return n;
      }
      const subHit = walk(f.subfolders || []);
      if (subHit) return subHit;
    }
    return null;
  }
  return walk(tree.root_folders || []);
}
