/* global importScripts, initSqlJs */
"use strict";

importScripts("./vendor/sql-wasm.js");

let initPromise = null;
let wasmMod = null;
let SQL = null;

async function ensureReady() {
  if (initPromise) return initPromise;
  initPromise = (async () => {
    const [mod, sql] = await Promise.all([
      import("./pkg/notein_wasm.js").then(async (m) => {
        await m.default();
        return m;
      }),
      initSqlJs({
        locateFile: () => "./vendor/sql-wasm.wasm",
      }),
    ]);
    wasmMod = mod;
    SQL = sql;
  })();
  return initPromise;
}

function argb32ToRgba(colorInt) {
  const u = Number(colorInt) >>> 0;
  const a = ((u >>> 24) & 0xff) / 255.0;
  const r = ((u >>> 16) & 0xff) / 255.0;
  const g = ((u >>> 8) & 0xff) / 255.0;
  const b = (u & 0xff) / 255.0;
  return [r, g, b, a];
}

function parseJsonSafe(str) {
  if (!str || typeof str !== "string") return {};
  try {
    const v = JSON.parse(str);
    return v && typeof v === "object" ? v : {};
  } catch {
    return {};
  }
}

function numOr(val, fallback) {
  return typeof val === "number" && Number.isFinite(val) ? val : fallback;
}

function packStrokeBlobs(blobRecords) {
  let totalBytes = 0;
  for (let i = 0; i < blobRecords.length; i++) {
    totalBytes += 9 + blobRecords[i].blob.byteLength;
  }
  const out = new Uint8Array(totalBytes);
  const view = new DataView(out.buffer);
  let off = 0;
  for (let i = 0; i < blobRecords.length; i++) {
    const rec = blobRecords[i];
    view.setUint32(off, rec.pageIdx, true);
    out[off + 4] = rec.hasSqlBbox ? 1 : 0;
    view.setUint32(off + 5, rec.blob.byteLength, true);
    out.set(rec.blob, off + 9);
    off += 9 + rec.blob.byteLength;
  }
  return out;
}

function readSqliteSkeleton(db) {
  const tables = new Set();
  const tblStmt = db.prepare("SELECT name FROM sqlite_master WHERE type='table'");
  while (tblStmt.step()) {
    tables.add(String(tblStmt.get()[0]));
  }
  tblStmt.free();

  if (!tables.has("NoteContentEntity") || !tables.has("PageEntity")) {
    throw new Error("Tables NoteContentEntity / PageEntity absentes de la base SQLite");
  }

  const visibleLayers = new Map();
  if (tables.has("PageLayerEntity")) {
    const lStmt = db.prepare("SELECT id, visible FROM PageLayerEntity");
    while (lStmt.step()) {
      const r = lStmt.get();
      visibleLayers.set(String(r[0]), (r[1] ?? 1) !== 0);
    }
    lStmt.free();
  }

  const isLayerVisible = (layerId) => {
    if (!layerId || layerId === "none") return true;
    const v = visibleLayers.get(layerId);
    return v === undefined ? true : v;
  };

  let pageOrder = [];
  let defaultPageId = null;
  const ncStmt = db.prepare("SELECT page_list, default_page_id FROM NoteContentEntity LIMIT 1");
  if (ncStmt.step()) {
    const r = ncStmt.get();
    if (typeof r[0] === "string") {
      try {
        const arr = JSON.parse(r[0]);
        if (Array.isArray(arr)) {
          pageOrder = arr.filter((x) => typeof x === "string");
        }
      } catch {
        // Ignoré
      }
    }
    if (typeof r[1] === "string") {
      defaultPageId = r[1];
    }
  }
  ncStmt.free();

  const inOrderSet = new Set(pageOrder);
  const pagesMap = new Map();
  const createdOrder = [];

  const pStmt = db.prepare(
    "SELECT id, paper_spec, page_orientation, paper_theme, paper_padding, " +
      "creation_time, is_in_trash_bin, rotation_direction_index FROM PageEntity"
  );
  while (pStmt.step()) {
    const r = pStmt.get();
    const pid = String(r[0]);
    const inTrash = Number(r[6] ?? 0);
    if (inTrash !== 0) continue;
    if (defaultPageId === pid && !inOrderSet.has(pid)) continue;

    const spec = parseJsonSafe(r[1]);
    const orient = typeof r[2] === "string" ? r[2] : "VERTICAL";
    const theme = parseJsonSafe(r[3]);
    const pad = parseJsonSafe(r[4]);
    const ctime = Number(r[5] ?? 0);
    const rotIdx = Number(r[7] ?? 0) | 0;

    const rawW = numOr(spec.preciseWidth, numOr(spec.width, 1240.0));
    const rawH = numOr(spec.preciseHeight, numOr(spec.height, 1754.0));
    const [width, height] =
      orient.toUpperCase() === "HORIZONTAL" ? [rawH, rawW] : [rawW, rawH];

    const padding = [
      numOr(pad.left, 0.0),
      numOr(pad.top, 0.0),
      numOr(pad.right, 0.0),
      numOr(pad.bottom, 0.0),
    ];

    const themeType = typeof theme.type === "string" ? theme.type : "";
    let pdfPageNum = null;
    let bgImageUri = null;
    let bgRgba = [1.0, 1.0, 1.0, 1.0];
    let paperStyle = {
      style_type: "",
      required_item_space: 0.0,
      left_padding: 0.0,
      right_padding: 0.0,
      top_padding: 0.0,
      bottom_padding: 0.0,
      foreground_alpha: 1.0,
    };

    if (themeType.endsWith("PdfPaperTheme")) {
      if (typeof theme.pageNum === "number" && theme.pageNum >= 0) {
        pdfPageNum = theme.pageNum | 0;
      }
    } else {
      if (themeType.endsWith("LocalUriPaperTheme")) {
        const uri = typeof theme.uri === "string" && theme.uri ? theme.uri : theme.tnUri;
        if (typeof uri === "string" && uri) {
          bgImageUri = uri;
        }
      }
      const colorVal =
        theme.baseTheme && typeof theme.baseTheme.color === "number"
          ? theme.baseTheme.color
          : typeof theme.color === "number"
            ? theme.color
            : null;
      if (colorVal !== null) {
        bgRgba = argb32ToRgba(colorVal);
      }
      if (theme.paperStyle && typeof theme.paperStyle === "object") {
        const ps = theme.paperStyle;
        paperStyle = {
          style_type: typeof ps.type === "string" ? ps.type : "",
          required_item_space: numOr(ps.requiredItemSpace, 0.0),
          left_padding: numOr(ps.leftPadding, 0.0),
          right_padding: numOr(ps.rightPadding, 0.0),
          top_padding: numOr(ps.topPadding, 0.0),
          bottom_padding: numOr(ps.bottomPadding, 0.0),
          foreground_alpha: numOr(ps.foregroundAlpha, 1.0),
        };
      }
    }

    createdOrder.push([ctime, pid]);
    pagesMap.set(pid, {
      page_id: pid,
      width,
      height,
      rotation_quarter_turns: ((rotIdx % 4) + 4) % 4,
      padding,
      paper_spec_name: typeof spec.name === "string" ? spec.name : "",
      pdf_page_num: pdfPageNum,
      bg_image_uri: bgImageUri,
      bg_rgba: bgRgba,
      paper_style: paperStyle,
      json_strokes: [],
      shapes: [],
      quotes: [],
      textboxes: [],
      images: [],
    });
  }
  pStmt.free();

  if (pageOrder.length === 0) {
    createdOrder.sort((a, b) => a[0] - b[0]);
    pageOrder = createdOrder.map((item) => item[1]);
  }

  const orderedPages = [];
  const pageIdxById = new Map();
  for (const pid of pageOrder) {
    const p = pagesMap.get(pid);
    if (p) {
      pageIdxById.set(pid, orderedPages.length);
      orderedPages.push(p);
    }
  }

  return { tables, isLayerVisible, orderedPages, pageIdxById };
}

function inspectDbfilePagesFromSqlite(db) {
  const { tables, orderedPages, pageIdxById } = readSqliteSkeleton(db);
  const stats = orderedPages.map((p, idx) => ({
    page_index: idx,
    page_id: p.page_id,
    is_pdf_backed: p.pdf_page_num !== null,
    pdf_page_num: p.pdf_page_num,
    stroke_count: 0,
    stroke_max_ts: 0,
    stroke_bytes: 0,
    shape_count: 0,
    shape_max_ts: 0,
    quote_count: 0,
    quote_max_ts: 0,
    textbox_count: 0,
    quote_snippets: [],
  }));

  if (tables.has("StrokeEntity")) {
    const stmt = db.prepare(
      "SELECT page_id, COUNT(*), MAX(creation_time), " +
        "SUM(COALESCE(LENGTH(ink_stroke_blob), LENGTH(record_json), LENGTH(ink_stroke_json), 0)) " +
        "FROM StrokeEntity GROUP BY page_id"
    );
    while (stmt.step()) {
      const r = stmt.get();
      const idx = pageIdxById.get(String(r[0]));
      if (idx === undefined) continue;
      stats[idx].stroke_count = Number(r[1] || 0);
      stats[idx].stroke_max_ts = Number(r[2] || 0);
      stats[idx].stroke_bytes = Number(r[3] || 0);
    }
    stmt.free();
  }

  if (tables.has("ShapeEntity")) {
    const stmt = db.prepare(
      "SELECT page_id, COUNT(*), MAX(creation_time) FROM ShapeEntity GROUP BY page_id"
    );
    while (stmt.step()) {
      const r = stmt.get();
      const idx = pageIdxById.get(String(r[0]));
      if (idx === undefined) continue;
      stats[idx].shape_count = Number(r[1] || 0);
      stats[idx].shape_max_ts = Number(r[2] || 0);
    }
    stmt.free();
  }

  if (tables.has("QuoteEntity")) {
    let hasTextCol = false;
    const infoStmt = db.prepare("PRAGMA table_info(QuoteEntity)");
    while (infoStmt.step()) {
      if (String(infoStmt.get()[1]).toLowerCase() === "text") hasTextCol = true;
    }
    infoStmt.free();

    const stmt = db.prepare(
      "SELECT page_id, COUNT(*), MAX(creation_time) FROM QuoteEntity GROUP BY page_id"
    );
    while (stmt.step()) {
      const r = stmt.get();
      const idx = pageIdxById.get(String(r[0]));
      if (idx === undefined) continue;
      stats[idx].quote_count = Number(r[1] || 0);
      stats[idx].quote_max_ts = Number(r[2] || 0);
    }
    stmt.free();

    if (hasTextCol) {
      const tStmt = db.prepare(
        "SELECT page_id, text FROM QuoteEntity ORDER BY creation_time ASC"
      );
      while (tStmt.step()) {
        const r = tStmt.get();
        const idx = pageIdxById.get(String(r[0]));
        if (idx === undefined) continue;
        const txt = typeof r[1] === "string" ? r[1].trim() : "";
        if (txt && stats[idx].quote_snippets.length < 15) {
          stats[idx].quote_snippets.push(txt.slice(0, 180));
        }
      }
      tStmt.free();
    }
  }

  if (tables.has("TextBoxEntity")) {
    const stmt = db.prepare(
      "SELECT page_id, COUNT(*) FROM TextBoxEntity GROUP BY page_id"
    );
    while (stmt.step()) {
      const r = stmt.get();
      const idx = pageIdxById.get(String(r[0]));
      if (idx === undefined) continue;
      stats[idx].textbox_count = Number(r[1] || 0);
    }
    stmt.free();
  }

  if (tables.has("ImageEntity")) {
    const stmt = db.prepare(
      "SELECT page_id, COUNT(*), MAX(last_modification_time) FROM ImageEntity GROUP BY page_id"
    );
    while (stmt.step()) {
      const r = stmt.get();
      const idx = pageIdxById.get(String(r[0]));
      if (idx === undefined) continue;
      stats[idx].image_count = Number(r[1] || 0);
      stats[idx].image_max_ts = Number(r[2] || 0);
    }
    stmt.free();
  }

  return stats.map((st, idx) => {
    const p = orderedPages[idx];
    const hash = [
      p.pdf_page_num ?? "none",
      p.bg_image_uri || "",
      p.rotation_quarter_turns,
      p.padding.map((v) => Math.round(v * 10)).join(","),
      st.stroke_count,
      st.stroke_max_ts,
      st.stroke_bytes,
      st.shape_count,
      st.shape_max_ts,
      st.quote_count,
      st.quote_max_ts,
      st.textbox_count,
      st.image_count || 0,
      st.image_max_ts || 0,
      p.paper_style.style_type || "",
    ].join(":");
    return {
      page_index: st.page_index,
      page_id: st.page_id,
      hash,
      is_pdf_backed: st.is_pdf_backed,
      pdf_page_num: st.pdf_page_num,
      stroke_count: st.stroke_count,
      quote_count: st.quote_count,
      shape_count: st.shape_count,
      quote_snippets: st.quote_snippets,
    };
  });
}

function extractPagesAndBlobsFromSqlite(db, onlyPageIndices = null) {
  const { tables, isLayerVisible, orderedPages, pageIdxById } = readSqliteSkeleton(db);
  const filterSet =
    onlyPageIndices && onlyPageIndices.length > 0 ? new Set(onlyPageIndices) : null;
  const pageAllowed = (idx) => idx !== undefined && (!filterSet || filterSet.has(idx));

  const blobRecords = [];

  if (tables.has("StrokeEntity")) {
    const sStmt = db.prepare(
      "SELECT page_id, layer_id, record_json, ink_stroke_json, ink_stroke_blob, left " +
        "FROM StrokeEntity ORDER BY creation_time ASC"
    );
    while (sStmt.step()) {
      const r = sStmt.get();
      const pageIdx = pageIdxById.get(String(r[0]));
      if (!pageAllowed(pageIdx)) continue;
      const layerId = r[1] ? String(r[1]) : "";
      if (!isLayerVisible(layerId)) continue;

      const hasSqlBbox = typeof r[5] === "number";
      const blob = r[4];
      if (blob instanceof Uint8Array && blob.byteLength > 0) {
        blobRecords.push({ pageIdx, hasSqlBbox, blob });
      } else if (typeof r[2] === "string" && r[2].length > 0) {
        orderedPages[pageIdx].json_strokes.push({
          raw_json: r[2],
          has_sql_bbox: hasSqlBbox,
        });
      } else if (typeof r[3] === "string" && r[3].length > 0) {
        orderedPages[pageIdx].json_strokes.push({
          raw_json: r[3],
          has_sql_bbox: hasSqlBbox,
        });
      }
    }
    sStmt.free();
  }

  if (tables.has("ShapeEntity")) {
    let hasLineStyle = false;
    const infoStmt = db.prepare("PRAGMA table_info(ShapeEntity)");
    while (infoStmt.step()) {
      if (String(infoStmt.get()[1]).toLowerCase() === "line_style") {
        hasLineStyle = true;
      }
    }
    infoStmt.free();

    const shStmt = db.prepare(
      hasLineStyle
        ? "SELECT page_id, color, width, points, type, layer_id, style, opacity_of_fill_color, line_style FROM ShapeEntity ORDER BY creation_time ASC"
        : "SELECT page_id, color, width, points, type, layer_id, style, opacity_of_fill_color, 0 FROM ShapeEntity ORDER BY creation_time ASC"
    );
    while (shStmt.step()) {
      const r = shStmt.get();
      const pageIdx = pageIdxById.get(String(r[0]));
      if (!pageAllowed(pageIdx)) continue;
      const layerId = r[5] ? String(r[5]) : "";
      if (!isLayerVisible(layerId)) continue;

      let ptsArr = [];
      if (typeof r[3] === "string") {
        try {
          const parsed = JSON.parse(r[3]);
          if (Array.isArray(parsed)) ptsArr = parsed;
        } catch {
          // Ignoré
        }
      }
      const pts = [];
      for (const pt of ptsArr) {
        if (pt && typeof pt.x === "number" && typeof pt.y === "number") {
          pts.push([pt.x, pt.y]);
        }
      }
      if (pts.length < 2) continue;

      const color = typeof r[1] === "number" ? r[1] : -16777216;
      const width = Math.max(0.2, numOr(r[2], 2.0));
      const shapeType = typeof r[4] === "number" ? r[4] | 0 : 0;
      const style = typeof r[6] === "number" ? r[6] | 0 : 0;
      const fillOp = Math.min(1.0, Math.max(0.0, numOr(r[7], 0.0) / 100.0));
      const lineStyle = typeof r[8] === "number" ? r[8] | 0 : 0;
      orderedPages[pageIdx].shapes.push({
        shape_type: shapeType,
        rgba: argb32ToRgba(color),
        width,
        points: pts,
        style,
        line_style: lineStyle,
        fill_opacity: fillOp,
      });
    }
    shStmt.free();
  }

  if (tables.has("QuoteEntity")) {
    const qStmt = db.prepare(
      "SELECT page_id, bg_color, underline_color, rect_list, layer_id " +
        "FROM QuoteEntity ORDER BY creation_time ASC"
    );
    while (qStmt.step()) {
      const r = qStmt.get();
      const pageIdx = pageIdxById.get(String(r[0]));
      if (!pageAllowed(pageIdx)) continue;
      const layerId = r[4] ? String(r[4]) : "";
      if (!isLayerVisible(layerId)) continue;

      let rectsArr = [];
      if (typeof r[3] === "string") {
        try {
          const parsed = JSON.parse(r[3]);
          if (Array.isArray(parsed)) rectsArr = parsed;
        } catch {
          // Ignoré
        }
      }
      const rects = [];
      for (const rect of rectsArr) {
        if (
          rect &&
          typeof rect.left === "number" &&
          typeof rect.top === "number" &&
          typeof rect.right === "number" &&
          typeof rect.bottom === "number" &&
          rect.right > rect.left &&
          rect.bottom > rect.top
        ) {
          rects.push([rect.left, rect.top, rect.right, rect.bottom]);
        }
      }
      if (rects.length === 0) continue;

      const bgInt = typeof r[1] === "number" ? r[1] : 0;
      const ulInt = typeof r[2] === "number" ? r[2] : 0;
      orderedPages[pageIdx].quotes.push({
        bg_rgba: bgInt !== 0 ? argb32ToRgba(bgInt) : [0, 0, 0, 0],
        underline_rgba: ulInt !== 0 ? argb32ToRgba(ulInt) : [0, 0, 0, 0],
        rects,
      });
    }
    qStmt.free();
  }

  if (tables.has("TextBoxEntity")) {
    const tbStmt = db.prepare(
      "SELECT page_id, text, text_size, background_color, default_text_color, " +
        "layer_id, left, top, right, bottom FROM TextBoxEntity ORDER BY creation_time ASC"
    );
    while (tbStmt.step()) {
      const r = tbStmt.get();
      const pageIdx = pageIdxById.get(String(r[0]));
      if (!pageAllowed(pageIdx)) continue;
      const layerId = r[5] ? String(r[5]) : "";
      if (!isLayerVisible(layerId)) continue;
      const text = typeof r[1] === "string" ? r[1] : "";
      if (!text) continue;

      const bounds =
        typeof r[6] === "number" &&
        typeof r[7] === "number" &&
        typeof r[8] === "number" &&
        typeof r[9] === "number"
          ? [r[6], r[7], r[8], r[9]]
          : null;
      const bgInt = typeof r[3] === "number" ? r[3] : 0;
      const txtInt = typeof r[4] === "number" ? r[4] : -16777216;
      const fontSize = Math.max(6.0, numOr(r[2], 24.0));

      orderedPages[pageIdx].textboxes.push({
        text,
        font_size: fontSize,
        text_rgba: argb32ToRgba(txtInt),
        bg_rgba: bgInt !== 0 ? argb32ToRgba(bgInt) : [0, 0, 0, 0],
        bounds,
      });
    }
    tbStmt.free();
  }

  if (tables.has("ImageEntity")) {
    const imgStmt = db.prepare(
      "SELECT page_id, uri, layer_id, bounds, rotation, left, top, right, bottom " +
        "FROM ImageEntity ORDER BY creation_time ASC"
    );
    while (imgStmt.step()) {
      const r = imgStmt.get();
      const pageIdx = pageIdxById.get(String(r[0]));
      if (!pageAllowed(pageIdx)) continue;
      const layerId = r[2] ? String(r[2]) : "";
      if (!isLayerVisible(layerId)) continue;
      const uri = typeof r[1] === "string" ? r[1] : "";
      if (!uri) continue;

      let bounds = null;
      if (
        typeof r[5] === "number" &&
        typeof r[6] === "number" &&
        typeof r[7] === "number" &&
        typeof r[8] === "number" &&
        r[7] > r[5] &&
        r[8] > r[6]
      ) {
        bounds = [r[5], r[6], r[7], r[8]];
      } else if (typeof r[3] === "string") {
        const b = parseJsonSafe(r[3]);
        if (
          typeof b.left === "number" &&
          typeof b.top === "number" &&
          typeof b.right === "number" &&
          typeof b.bottom === "number" &&
          b.right > b.left &&
          b.bottom > b.top
        ) {
          bounds = [b.left, b.top, b.right, b.bottom];
        }
      }
      if (!bounds) continue;

      orderedPages[pageIdx].images.push({
        uri,
        bounds,
        rotation_deg: numOr(r[4], 0.0),
      });
    }
    imgStmt.free();
  }

  const packedBlobs = packStrokeBlobs(blobRecords);
  return { pages: orderedPages, packedBlobs };
}

self.onmessage = async (event) => {
  const msg = event.data;
  const { id, type } = msg;

  try {
    await ensureReady();

    if (type === "INSPECT_ZIP") {
      const jsonStr = wasmMod.inspect_zip_bytes(
        new Uint8Array(msg.buffer),
        msg.mimeType || ""
      );
      self.postMessage({ id, ok: true, result: JSON.parse(jsonStr) });
      return;
    }

    if (type === "CONVERT_DBFILE") {
      const t0 = performance.now();
      const unpacked = wasmMod.unpack_dbfile_archive(
        new Uint8Array(msg.buffer),
        msg.fileName || "document.dbfile"
      );

      let title = unpacked.title;
      if (msg.title && msg.title.trim()) {
        title = msg.title.trim();
      }
      const embeddedPdf = unpacked.take_embedded_pdf_bytes();
      const sqliteBytes = unpacked.take_sqlite_bytes();
      const imageAssets = unpacked.take_image_assets_bytes();
      unpacked.free();

      if (!sqliteBytes && embeddedPdf) {
        const durationMs = Math.round(performance.now() - t0);
        self.postMessage(
          { id, ok: true, pdfBytes: embeddedPdf, durationMs, title },
          [embeddedPdf.buffer]
        );
        return;
      }

      if (!sqliteBytes) {
        throw new Error("Aucune base SQLite ni PDF incorporé trouvé.");
      }

      let db = null;
      let extracted;
      try {
        db = new SQL.Database(sqliteBytes);
        extracted = extractPagesAndBlobsFromSqlite(db);
      } finally {
        if (db) {
          db.close();
        }
      }

      const pdfBytes = wasmMod.build_pdf_from_sql_data(
        JSON.stringify(extracted.pages),
        extracted.packedBlobs,
        embeddedPdf ?? undefined,
        title,
        false,
        true,
        imageAssets ?? undefined
      );
      const durationMs = Math.round(performance.now() - t0);
      self.postMessage(
        { id, ok: true, pdfBytes, durationMs, title },
        [pdfBytes.buffer]
      );
      return;
    }

    if (type === "INSPECT_DBFILE_PAGES") {
      const unpacked = wasmMod.unpack_dbfile_archive(
        new Uint8Array(msg.buffer),
        msg.fileName || "document.dbfile"
      );
      let title = unpacked.title;
      if (msg.title && msg.title.trim()) {
        title = msg.title.trim();
      }
      const hasEmbeddedPdf = unpacked.has_embedded_pdf;
      const sqliteBytes = unpacked.take_sqlite_bytes();
      unpacked.free();

      if (!sqliteBytes) {
        self.postMessage({
          id,
          ok: true,
          title,
          pageCount: 0,
          hasEmbeddedPdf,
          pages: [],
        });
        return;
      }

      let db = null;
      let pages = [];
      try {
        db = new SQL.Database(sqliteBytes);
        pages = inspectDbfilePagesFromSqlite(db);
      } finally {
        if (db) db.close();
      }

      self.postMessage({
        id,
        ok: true,
        title,
        pageCount: pages.length,
        hasEmbeddedPdf,
        pages,
      });
      return;
    }

    if (type === "EXTRACT_PDF_SUBSET") {
      const t0 = performance.now();
      const unpacked = wasmMod.unpack_dbfile_archive(
        new Uint8Array(msg.buffer),
        msg.fileName || "document.dbfile"
      );
      let title = unpacked.title;
      if (msg.title && msg.title.trim()) {
        title = msg.title.trim();
      }
      const embeddedPdf = unpacked.take_embedded_pdf_bytes();
      const sqliteBytes = unpacked.take_sqlite_bytes();
      const imageAssets = unpacked.take_image_assets_bytes();
      unpacked.free();

      const requested = Array.isArray(msg.pageIndices)
        ? msg.pageIndices.map((n) => Number(n) | 0).filter((n) => n >= 0)
        : [];
      const u32Indices = new Uint32Array(requested);

      if (!sqliteBytes && embeddedPdf) {
        const durationMs = Math.round(performance.now() - t0);
        self.postMessage(
          {
            id,
            ok: true,
            pdfBytes: embeddedPdf,
            pageCount: requested.length,
            pageIndices: requested,
            durationMs,
            title,
          },
          [embeddedPdf.buffer]
        );
        return;
      }

      let db = null;
      let extracted;
      try {
        db = new SQL.Database(sqliteBytes);
        extracted = extractPagesAndBlobsFromSqlite(db, requested);
      } finally {
        if (db) db.close();
      }

      const pdfBytes = wasmMod.build_pdf_page_subset_from_sql_data(
        JSON.stringify(extracted.pages),
        extracted.packedBlobs,
        embeddedPdf ?? undefined,
        title,
        u32Indices,
        true,
        imageAssets ?? undefined
      );
      const durationMs = Math.round(performance.now() - t0);
      self.postMessage(
        {
          id,
          ok: true,
          pdfBytes,
          pageCount: requested.length,
          pageIndices: requested,
          durationMs,
          title,
        },
        [pdfBytes.buffer]
      );
      return;
    }

    throw new Error(`Type de tâche inconnu : ${type}`);
  } catch (err) {
    self.postMessage({
      id,
      ok: false,
      error: err instanceof Error ? err.message : String(err),
    });
  }
};
