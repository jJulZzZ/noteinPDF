const CACHE_NAME = "notein-study-pwa-v3";

const PRECACHE_ASSETS = [
  "./",
  "./index.html",
  "./styles.css",
  "./app.js",
  "./config.js",
  "./drive_pwa.js",
  "./cache_idb.js",
  "./appdata_sync.js",
  "./gemini_client.js",
  "./sommaire_engine.js",
  "./study_agent.js",
  "./study_widgets.js",
  "./markdown_katex.js",
  "./pdf_preview_modal.js",
  "./worker.js",
  "./manifest.webmanifest",
  "./pkg/notein_wasm.js",
  "./pkg/notein_wasm_bg.wasm",
  "./vendor/sql-wasm.js",
  "./vendor/sql-wasm.wasm",
  "./vendor/katex/katex.min.js",
  "./vendor/katex/katex.min.css",
  "./vendor/marked/marked.esm.js",
  "./icons/icon-192.png",
  "./icons/icon-512.png",
  "./icons/logo.png",
  "./icons/favicon.ico"
];

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches.open(CACHE_NAME).then((cache) => cache.addAll(PRECACHE_ASSETS))
  );
  self.skipWaiting();
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches.keys().then((keys) =>
      Promise.all(
        keys
          .filter((key) => key !== CACHE_NAME)
          .map((oldKey) => caches.delete(oldKey))
      )
    )
  );
  self.clients.claim();
});

self.addEventListener("fetch", (event) => {
  const req = event.request;
  if (req.method !== "GET") return;

  const url = new URL(req.url);

  // Ne jamais intercepter Google Drive, Identity Services, ni l'API Gemini
  if (url.origin !== self.location.origin) {
    return;
  }

  const pathname = url.pathname;
  const isImmutableOrLazyAsset =
    pathname.endsWith(".wasm") ||
    pathname.endsWith(".woff2") ||
    pathname.endsWith(".png") ||
    pathname.endsWith(".ico") ||
    pathname.includes("/vendor/pdfjs/");

  if (isImmutableOrLazyAsset) {
    event.respondWith(
      caches.match(req).then((cached) => {
        if (cached) return cached;
        return fetch(req).then((resp) => {
          if (resp && resp.ok) {
            const copy = resp.clone();
            caches.open(CACHE_NAME).then((c) => c.put(req, copy));
          }
          return resp;
        });
      })
    );
    return;
  }

  event.respondWith(
    fetch(req)
      .then((resp) => {
        if (resp && resp.ok) {
          const copy = resp.clone();
          caches.open(CACHE_NAME).then((c) => c.put(req, copy));
        }
        return resp;
      })
      .catch(() =>
        caches.match(req).then((cached) => {
          if (cached) return cached;
          if (req.mode === "navigate") {
            return caches.match("./index.html");
          }
          return new Response("Hors ligne", { status: 503 });
        })
      )
  );
});
