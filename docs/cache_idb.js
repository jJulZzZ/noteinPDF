const DB_NAME = "notein_pwa_v1";
const DB_VERSION = 2;
const PDF_RENDER_VERSION = 2;
const META_STORE = "meta_store";
const PDF_STORE = "pdf_store";
const STUDY_STORE = "study_store";
const DRIVE_INDEX_KEY = "drive_index";

let dbPromise = null;

function openDb() {
  if (dbPromise) return dbPromise;
  dbPromise = new Promise((resolve, reject) => {
    const req = indexedDB.open(DB_NAME, DB_VERSION);
    req.onupgradeneeded = () => {
      const db = req.result;
      if (!db.objectStoreNames.contains(META_STORE)) {
        db.createObjectStore(META_STORE);
      }
      if (!db.objectStoreNames.contains(PDF_STORE)) {
        db.createObjectStore(PDF_STORE, { keyPath: "drive_id" });
      }
      if (!db.objectStoreNames.contains(STUDY_STORE)) {
        db.createObjectStore(STUDY_STORE);
      }
    };
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error);
  });
  return dbPromise;
}

export async function getDriveIndex() {
  try {
    const db = await openDb();
    return await new Promise((resolve) => {
      const tx = db.transaction(META_STORE, "readonly");
      const req = tx.objectStore(META_STORE).get(DRIVE_INDEX_KEY);
      req.onsuccess = () => resolve(req.result || null);
      req.onerror = () => resolve(null);
    });
  } catch {
    return null;
  }
}

export async function saveDriveIndex(indexObj) {
  const db = await openDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(META_STORE, "readwrite");
    tx.objectStore(META_STORE).put(indexObj, DRIVE_INDEX_KEY);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
}

export async function getCachedPdf(driveId) {
  try {
    const db = await openDb();
    return await new Promise((resolve) => {
      const tx = db.transaction(PDF_STORE, "readonly");
      const req = tx.objectStore(PDF_STORE).get(driveId);
      req.onsuccess = () => {
        const res = req.result || null;
        resolve(res && res.render_version === PDF_RENDER_VERSION ? res : null);
      };
      req.onerror = () => resolve(null);
    });
  } catch {
    return null;
  }
}

export async function saveCachedPdf(entry) {
  const db = await openDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(PDF_STORE, "readwrite");
    tx.objectStore(PDF_STORE).put({ ...entry, render_version: PDF_RENDER_VERSION });
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
}

export async function getCachedPdfMap() {
  try {
    const db = await openDb();
    return await new Promise((resolve) => {
      const map = new Map();
      const tx = db.transaction(PDF_STORE, "readonly");
      const req = tx.objectStore(PDF_STORE).getAll();
      req.onsuccess = () => {
        for (const item of req.result || []) {
          if (item.render_version !== PDF_RENDER_VERSION) continue;
          map.set(item.drive_id, {
            drive_id: item.drive_id,
            modified_time: item.modified_time,
            filename: item.filename,
            size_bytes: item.size_bytes || 0,
          });
        }
        resolve(map);
      };
      req.onerror = () => resolve(map);
    });
  } catch {
    return new Map();
  }
}

export async function getPdfCacheStats() {
  try {
    const db = await openDb();
    return await new Promise((resolve) => {
      const tx = db.transaction(PDF_STORE, "readonly");
      const req = tx.objectStore(PDF_STORE).getAll();
      req.onsuccess = () => {
        const items = req.result || [];
        let totalBytes = 0;
        for (const it of items) {
          totalBytes += Number(it.size_bytes || (it.blob ? it.blob.size : 0) || 0);
        }
        resolve({ count: items.length, totalBytes });
      };
      req.onerror = () => resolve({ count: 0, totalBytes: 0 });
    });
  } catch {
    return { count: 0, totalBytes: 0 };
  }
}

export async function clearPdfCache() {
  const db = await openDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(PDF_STORE, "readwrite");
    tx.objectStore(PDF_STORE).clear();
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
}

export async function clearDriveIndex() {
  const db = await openDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(META_STORE, "readwrite");
    tx.objectStore(META_STORE).delete(DRIVE_INDEX_KEY);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
}

export async function getStudyDoc(key) {
  try {
    const db = await openDb();
    return await new Promise((resolve) => {
      const tx = db.transaction(STUDY_STORE, "readonly");
      const req = tx.objectStore(STUDY_STORE).get(key);
      req.onsuccess = () => resolve(req.result || null);
      req.onerror = () => resolve(null);
    });
  } catch {
    return null;
  }
}

export async function saveStudyDoc(key, val) {
  const db = await openDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(STUDY_STORE, "readwrite");
    tx.objectStore(STUDY_STORE).put(val, key);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
}

export async function deleteStudyDoc(key) {
  const db = await openDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(STUDY_STORE, "readwrite");
    tx.objectStore(STUDY_STORE).delete(key);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
}

export async function getAllStudyDocsByPrefix(prefix) {
  try {
    const db = await openDb();
    return await new Promise((resolve) => {
      const out = [];
      const tx = db.transaction(STUDY_STORE, "readonly");
      const req = tx.objectStore(STUDY_STORE).openCursor();
      req.onsuccess = () => {
        const cursor = req.result;
        if (!cursor) {
          resolve(out);
          return;
        }
        if (String(cursor.key).startsWith(prefix)) {
          out.push({ key: String(cursor.key), value: cursor.value });
        }
        cursor.continue();
      };
      req.onerror = () => resolve(out);
    });
  } catch {
    return [];
  }
}
