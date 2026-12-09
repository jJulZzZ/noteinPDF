import { getStudyDoc, saveStudyDoc } from "./cache_idb.js";

const DRIVE_API = "https://www.googleapis.com/drive/v3";
const DRIVE_UPLOAD_API = "https://www.googleapis.com/upload/drive/v3";

// Cache mémoire fileName -> driveFileId dans appDataFolder
const appDataFileIdMap = new Map();
const pendingUploads = new Map();
let syncStatusListeners = [];
let lastSyncState = "idle"; // "idle" | "syncing" | "synced" | "offline" | "error"

export function onAppDataSyncStatus(cb) {
  syncStatusListeners.push(cb);
  cb(lastSyncState);
  return () => {
    syncStatusListeners = syncStatusListeners.filter((fn) => fn !== cb);
  };
}

function setSyncState(st) {
  lastSyncState = st;
  for (const fn of syncStatusListeners) fn(st);
}

export function docKeyToFileName(key) {
  return key.endsWith(".json") ? key : `${key}.json`;
}

export async function listAppDataFiles(accessToken) {
  const files = [];
  let pageToken = "";
  do {
    const params = new URLSearchParams({
      spaces: "appDataFolder",
      pageSize: "100",
      fields: "nextPageToken,files(id,name,modifiedTime,size)",
    });
    if (pageToken) params.set("pageToken", pageToken);

    const resp = await fetch(`${DRIVE_API}/files?${params}`, {
      headers: { Authorization: `Bearer ${accessToken}` },
    });
    if (resp.status === 401 || resp.status === 403) {
      const err = new Error("Accès appDataFolder refusé ou expiré.");
      err.code = "AUTH_EXPIRED";
      throw err;
    }
    if (!resp.ok) {
      throw new Error(`Erreur liste appDataFolder (${resp.status})`);
    }
    const data = await resp.json();
    for (const f of data.files || []) {
      files.push(f);
      if (f.name && f.id) {
        appDataFileIdMap.set(f.name, f.id);
      }
    }
    pageToken = data.nextPageToken || "";
  } while (pageToken);

  return files;
}

async function resolveAppDataFileId(accessToken, fileName) {
  if (appDataFileIdMap.has(fileName)) {
    return appDataFileIdMap.get(fileName);
  }
  const safeName = fileName.replace(/'/g, "\\'");
  const params = new URLSearchParams({
    spaces: "appDataFolder",
    q: `name = '${safeName}'`,
    fields: "files(id,name)",
    pageSize: "5",
  });
  const resp = await fetch(`${DRIVE_API}/files?${params}`, {
    headers: { Authorization: `Bearer ${accessToken}` },
  });
  if (!resp.ok) return null;
  const data = await resp.json();
  const hit = (data.files || [])[0];
  if (hit?.id) {
    appDataFileIdMap.set(fileName, hit.id);
    return hit.id;
  }
  return null;
}

export async function readAppDataJson(accessToken, fileName) {
  const fid = await resolveAppDataFileId(accessToken, fileName);
  if (!fid) return null;
  const resp = await fetch(`${DRIVE_API}/files/${encodeURIComponent(fid)}?alt=media`, {
    headers: { Authorization: `Bearer ${accessToken}` },
  });
  if (resp.status === 404) {
    appDataFileIdMap.delete(fileName);
    return null;
  }
  if (!resp.ok) {
    throw new Error(`Erreur lecture appDataFolder (${resp.status})`);
  }
  return resp.json();
}

export async function writeAppDataJson(accessToken, fileName, dataObj) {
  const existingId = await resolveAppDataFileId(accessToken, fileName);
  const metadata = existingId
    ? { name: fileName }
    : { name: fileName, parents: ["appDataFolder"] };

  const form = new FormData();
  form.append(
    "metadata",
    new Blob([JSON.stringify(metadata)], { type: "application/json" })
  );
  form.append(
    "file",
    new Blob([JSON.stringify(dataObj)], { type: "application/json" })
  );

  const url = existingId
    ? `${DRIVE_UPLOAD_API}/files/${encodeURIComponent(existingId)}?uploadType=multipart`
    : `${DRIVE_UPLOAD_API}/files?uploadType=multipart`;

  const resp = await fetch(url, {
    method: existingId ? "PATCH" : "POST",
    headers: { Authorization: `Bearer ${accessToken}` },
    body: form,
  });

  if (resp.status === 401 || resp.status === 403) {
    const err = new Error("Session Google expirée pour appDataFolder.");
    err.code = "AUTH_EXPIRED";
    throw err;
  }
  if (!resp.ok) {
    const txt = await resp.text().catch(() => "");
    throw new Error(`Erreur écriture appDataFolder (${resp.status}) : ${txt.slice(0, 180)}`);
  }

  const created = await resp.json();
  if (created?.id) {
    appDataFileIdMap.set(fileName, created.id);
  }
  return created;
}

export async function deleteAppDataFile(accessToken, fileName) {
  const fid = await resolveAppDataFileId(accessToken, fileName);
  if (!fid) return;
  const resp = await fetch(`${DRIVE_API}/files/${encodeURIComponent(fid)}`, {
    method: "DELETE",
    headers: { Authorization: `Bearer ${accessToken}` },
  });
  appDataFileIdMap.delete(fileName);
  if (!resp.ok && resp.status !== 404) {
    throw new Error(`Erreur suppression appDataFolder (${resp.status})`);
  }
}

function pickNewerDoc(localDoc, remoteDoc) {
  if (!localDoc) return { doc: remoteDoc, source: "remote" };
  if (!remoteDoc) return { doc: localDoc, source: "local" };
  const lTs = Date.parse(localDoc.updated_at || "") || 0;
  const rTs = Date.parse(remoteDoc.updated_at || "") || 0;
  return rTs > lTs
    ? { doc: remoteDoc, source: "remote" }
    : { doc: localDoc, source: "local" };
}

/**
 * Charge un document d'étude localement d'abord, puis fusionne avec appDataFolder si en ligne.
 */
export async function loadStudyDocSynced(getTokenFn, key) {
  const localDoc = await getStudyDoc(key);
  if (!navigator.onLine) {
    setSyncState("offline");
    return localDoc;
  }
  try {
    const token = await getTokenFn();
    setSyncState("syncing");
    const fileName = docKeyToFileName(key);
    const remoteDoc = await readAppDataJson(token, fileName);
    const { doc, source } = pickNewerDoc(localDoc, remoteDoc);
    if (source === "remote" && doc) {
      await saveStudyDoc(key, doc);
    } else if (source === "local" && localDoc && !remoteDoc) {
      await writeAppDataJson(token, fileName, localDoc);
    }
    setSyncState("synced");
    return doc || null;
  } catch (err) {
    setSyncState(err?.code === "AUTH_EXPIRED" ? "idle" : "error");
    return localDoc;
  }
}

/**
 * Sauvegarde immédiatement dans IndexedDB puis synchronise en arrière-plan (debounced) vers appDataFolder.
 */
export async function saveStudyDocSynced(getTokenFn, key, dataObj, immediate = false) {
  const stamped = {
    ...dataObj,
    updated_at: new Date().toISOString(),
  };
  await saveStudyDoc(key, stamped);

  if (!navigator.onLine) {
    setSyncState("offline");
    return stamped;
  }

  const fileName = docKeyToFileName(key);
  const runUpload = async () => {
    try {
      setSyncState("syncing");
      const token = await getTokenFn();
      const latestLocal = (await getStudyDoc(key)) || stamped;
      await writeAppDataJson(token, fileName, latestLocal);
      setSyncState("synced");
    } catch {
      setSyncState("error");
    }
  };

  if (pendingUploads.has(key)) {
    clearTimeout(pendingUploads.get(key));
    pendingUploads.delete(key);
  }

  if (immediate) {
    await runUpload();
  } else {
    const timer = setTimeout(() => {
      pendingUploads.delete(key);
      runUpload();
    }, 800);
    pendingUploads.set(key, timer);
  }

  return stamped;
}

/**
 * Synchronise l'ensemble des documents stockés dans appDataFolder au démarrage.
 */
export async function syncAllAppDataFromDrive(getTokenFn) {
  if (!navigator.onLine) {
    setSyncState("offline");
    return;
  }
  const token = await getTokenFn();
  setSyncState("syncing");
  const files = await listAppDataFiles(token);
  for (const f of files) {
    if (!f.name || !f.name.endsWith(".json")) continue;
    const key = f.name.replace(/\.json$/, "");
    const localDoc = await getStudyDoc(key);
    const localTs = Date.parse(localDoc?.updated_at || "") || 0;
    const remoteModified = Date.parse(f.modifiedTime || "") || 0;
    // Ne télécharger que si absent localement ou plus récent côté Drive
    if (!localDoc || remoteModified > localTs + 2000) {
      const remoteDoc = await readAppDataJson(token, f.name);
      const { doc, source } = pickNewerDoc(localDoc, remoteDoc);
      if (source === "remote" && doc) {
        await saveStudyDoc(key, doc);
      }
    }
  }
  setSyncState("synced");
}
