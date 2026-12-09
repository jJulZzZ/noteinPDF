import { loadStudyDocSynced, saveStudyDocSynced } from "./appdata_sync.js";
import { generateStructuredJson, uint8ArrayToBase64 } from "./gemini_client.js";
import { downloadDriveFileWithProgress } from "./drive_pwa.js";

export const STUDY_CONFIG_KEY = "study_config";
const MAX_PAGES_PER_SOMMAIRE_BATCH = 15;

export function sommaireKey(courseId) {
  return `sommaire_${courseId}`;
}

export async function loadStudyConfig(getTokenFn) {
  const doc = await loadStudyDocSynced(getTokenFn, STUDY_CONFIG_KEY);
  return {
    schema_version: 1,
    pinned_courses: Array.isArray(doc?.pinned_courses) ? doc.pinned_courses : [],
    default_sommaire_model: doc?.default_sommaire_model || "",
    default_chat_model: doc?.default_chat_model || "",
    updated_at: doc?.updated_at || null,
  };
}

export async function saveStudyConfig(getTokenFn, configObj, immediate = false) {
  return saveStudyDocSynced(getTokenFn, STUDY_CONFIG_KEY, configObj, immediate);
}

export function computeCourseStaleness(courseFiles, sommaireDoc) {
  const existing = sommaireDoc?.files || {};
  const added = [];
  const modified = [];
  const removed = [];
  const unchanged = [];

  const liveIds = new Set();
  for (const rf of courseFiles || []) {
    liveIds.add(rf.drive_id);
    const prev = existing[rf.drive_id];
    if (!prev) {
      added.push(rf);
    } else if (prev.modified_time !== rf.modified_time) {
      modified.push(rf);
    } else {
      unchanged.push(rf);
    }
  }

  for (const oldId of Object.keys(existing)) {
    if (!liveIds.has(oldId)) {
      removed.push(existing[oldId]);
    }
  }

  return {
    added,
    modified,
    removed,
    unchanged,
    dirtyCount: added.length + modified.length + removed.length,
    isStale: added.length + modified.length + removed.length > 0,
  };
}

export function shouldAutoUpdateCourse(course, sommaireDoc, staleness) {
  const hours = Number(course?.auto_update_hours || 0);
  if (hours <= 0 || !staleness?.isStale) return false;
  const lastSync = Date.parse(sommaireDoc?.last_sync_at || "") || 0;
  if (!lastSync) return true;
  return Date.now() - lastSync >= hours * 3600 * 1000;
}

/**
 * Calcule uniquement les index 0-based des pages nouvelles ou modifiées d'une note.
 */
export function diffPageFingerprints(prevFingerprints, currentPages) {
  const prevMap = prevFingerprints || {};
  const changedIndices = [];
  const keptPageIds = new Set();
  const nextFingerprints = {};

  for (const p of currentPages || []) {
    keptPageIds.add(p.page_id);
    nextFingerprints[p.page_id] = {
      page_index: p.page_index,
      hash: p.hash,
      stroke_count: p.stroke_count,
      quote_count: p.quote_count,
      shape_count: p.shape_count,
      is_pdf_backed: p.is_pdf_backed,
      quote_snippets: p.quote_snippets || [],
    };
    const oldEntry = prevMap[p.page_id];
    if (!oldEntry || oldEntry.hash !== p.hash) {
      changedIndices.push(p.page_index);
    }
  }

  return {
    changedIndices,
    nextFingerprints,
    totalPageCount: (currentPages || []).length,
  };
}

const SOMMAIRE_BATCH_SCHEMA = {
  type: "object",
  properties: {
    file_summary: {
      type: "string",
      description: "Résumé très synthétique (1 à 2 phrases) du contenu couvert par ces pages.",
    },
    sections: {
      type: "array",
      items: {
        type: "object",
        properties: {
          title: { type: "string" },
          start_page: { type: "integer" },
          end_page: { type: "integer" },
          concepts: {
            type: "array",
            items: { type: "string" },
          },
          has_user_notes: { type: "boolean" },
          user_notes_summary: { type: "string" },
        },
        required: ["title", "start_page", "end_page", "concepts", "has_user_notes"],
      },
    },
  },
  required: ["sections"],
};

export function mergeSectionsAfterPagePatch(existingSections, updatedPageIndices, newSections, validMaxPage) {
  const patched1Based = new Set(updatedPageIndices.map((idx) => idx + 1));

  const kept = (existingSections || []).filter((sec) => {
    const s = Math.max(1, Number(sec.start_page || 1));
    const e = Math.max(s, Number(sec.end_page || s));
    if (s > validMaxPage) return false;
    for (let p = s; p <= e; p++) {
      if (patched1Based.has(p)) return false;
    }
    return true;
  });

  const combined = [...kept, ...(newSections || [])].map((sec) => {
    const s = Math.min(validMaxPage, Math.max(1, Number(sec.start_page || 1)));
    const e = Math.min(validMaxPage, Math.max(s, Number(sec.end_page || s)));
    return {
      title: String(sec.title || `Pages ${s}–${e}`).trim(),
      start_page: s,
      end_page: e,
      concepts: Array.isArray(sec.concepts) ? sec.concepts.slice(0, 8) : [],
      has_user_notes: Boolean(sec.has_user_notes),
      user_notes_summary: sec.user_notes_summary ? String(sec.user_notes_summary).trim() : "",
    };
  });

  combined.sort((a, b) => a.start_page - b.start_page || a.end_page - b.end_page);
  return combined;
}

export async function updateCourseSommaire({
  course,
  courseFiles,
  sommaireDoc,
  getToken,
  apiKey,
  modelId,
  inspectDbfilePages,
  extractPdfSubset,
  onProgress,
}) {
  if (!apiKey) throw new Error("Ajoutez votre clé API Gemini dans Réglages avant d'indexer.");
  if (!modelId) throw new Error("Sélectionnez un modèle Gemini pour les Sommaires dans Réglages.");

  const baseDoc = sommaireDoc
    ? structuredClone(sommaireDoc)
    : {
        schema_version: 1,
        course_id: course.folder_id,
        course_title: course.title,
        last_sync_at: null,
        updated_at: null,
        files: {},
      };

  const staleness = computeCourseStaleness(courseFiles, baseDoc);
  for (const rem of staleness.removed) {
    delete baseDoc.files[rem.drive_id];
  }

  const queue = [...staleness.added, ...staleness.modified];
  let processedFiles = 0;

  for (const rf of queue) {
    processedFiles += 1;
    if (onProgress) {
      onProgress({
        step: "download",
        fileTitle: rf.title,
        current: processedFiles,
        total: queue.length,
        detail: `Téléchargement de « ${rf.title} »…`,
      });
    }

    const token = await getToken();
    const dbfileBuf = await downloadDriveFileWithProgress(token, rf.drive_id, rf.size_bytes);

    if (onProgress) {
      onProgress({
        step: "inspect",
        fileTitle: rf.title,
        current: processedFiles,
        total: queue.length,
        detail: `Analyse des pages modifiées de « ${rf.title} »…`,
      });
    }

    // Copie le buffer pour la passe d'inspection si on doit ensuite découper des mini-PDF
    const inspectCopy = dbfileBuf.slice(0);
    const inspected = await inspectDbfilePages(inspectCopy, rf.drive_name, rf.title);
    const prevEntry = baseDoc.files[rf.drive_id] || null;
    const { changedIndices, nextFingerprints, totalPageCount } = diffPageFingerprints(
      prevEntry?.page_fingerprints,
      inspected.pages
    );

    if (changedIndices.length === 0 && prevEntry) {
      prevEntry.modified_time = rf.modified_time;
      prevEntry.folder_path = rf.folder_path || "";
      prevEntry.title = rf.title;
      baseDoc.files[rf.drive_id] = prevEntry;
      continue;
    }

    // Batching <= 15 pages par requête Gemini
    const newSections = [];
    let latestBatchSummary = prevEntry?.summary || "";

    for (let i = 0; i < changedIndices.length; i += MAX_PAGES_PER_SOMMAIRE_BATCH) {
      const batchIndices = changedIndices.slice(i, i + MAX_PAGES_PER_SOMMAIRE_BATCH);
      if (onProgress) {
        onProgress({
          step: "gemini",
          fileTitle: rf.title,
          current: processedFiles,
          total: queue.length,
          detail: `Indexation Gemini (${rf.title} · pages ${batchIndices[0] + 1}–${batchIndices[batchIndices.length - 1] + 1})…`,
        });
      }

      const sliceCopy = dbfileBuf.slice(0);
      const subsetRes = await extractPdfSubset(
        sliceCopy,
        rf.drive_name,
        rf.title,
        batchIndices
      );

      const mappingLines = batchIndices.map((origIdx, miniIdx) => {
        const pageInfo = inspected.pages[origIdx];
        const quotes =
          pageInfo?.quote_snippets?.length > 0
            ? ` | Surlignages: ${pageInfo.quote_snippets.join(" ; ")}`
            : "";
        const strokes = pageInfo?.stroke_count > 0 ? ` | ${pageInfo.stroke_count} tracés manuscrits` : "";
        return `- Page du mini-PDF n°${miniIdx + 1} = Page réelle du document n°${origIdx + 1}${strokes}${quotes}`;
      });

      const promptText =
        `Tu génères le Sommaire structuré du document Notein « ${rf.title} » (${rf.folder_path || "Racine du cours"}, ${totalPageCount} pages au total).\n` +
        `Correspondance OBLIGATOIRE entre le mini-PDF joint et la pagination réelle :\n${mappingLines.join("\n")}\n\n` +
        `Instructions :\n` +
        `1. Découpe ces pages en sections logiques (chapitres, sous-sections, exercices, TD, démonstrations).\n` +
        `2. Utilise STRICTEMENT les numéros de pages réels (start_page / end_page).\n` +
        `3. Dans concepts, liste les théorèmes, lois physiques, méthodes et formules clés (sans recopier de longs textes).\n` +
        `4. Mets has_user_notes=true et résume brièvement dans user_notes_summary si la page contient des annotations manuscrites, calculs de l'étudiant ou surlignages importants.`;

      const pdfBase64 = uint8ArrayToBase64(subsetRes.pdfBytes);
      const res = await generateStructuredJson(apiKey, modelId, {
        temperature: 0.15,
        responseSchema: SOMMAIRE_BATCH_SCHEMA,
        contents: [
          {
            role: "user",
            parts: [
              { text: promptText },
              { inlineData: { mimeType: "application/pdf", data: pdfBase64 } },
            ],
          },
        ],
      });

      if (res.data?.file_summary && !latestBatchSummary) {
        latestBatchSummary = res.data.file_summary;
      } else if (res.data?.file_summary && changedIndices.length === totalPageCount && i === 0) {
        latestBatchSummary = res.data.file_summary;
      }
      if (Array.isArray(res.data?.sections)) {
        newSections.push(...res.data.sections);
      }
    }

    const mergedSections = mergeSectionsAfterPagePatch(
      prevEntry?.sections,
      changedIndices,
      newSections,
      Math.max(1, totalPageCount)
    );

    baseDoc.files[rf.drive_id] = {
      drive_id: rf.drive_id,
      title: rf.title,
      folder_path: rf.folder_path || "",
      modified_time: rf.modified_time,
      page_count: totalPageCount,
      summary: latestBatchSummary,
      page_fingerprints: nextFingerprints,
      sections: mergedSections,
    };
  }

  baseDoc.course_title = course.title;
  baseDoc.last_sync_at = new Date().toISOString();
  return saveStudyDocSynced(getToken, sommaireKey(course.folder_id), baseDoc, true);
}

export function buildCompactSommaireForPrompt(course, sommaireDoc) {
  const files = Object.values(sommaireDoc?.files || {});
  if (files.length === 0) {
    return `Cours « ${course.title} » : aucun sommaire indexé pour le moment.`;
  }
  files.sort((a, b) =>
    `${a.folder_path}/${a.title}`.localeCompare(`${b.folder_path}/${b.title}`)
  );

  const lines = [`### Cours : ${course.title} (${files.length} fichiers)`];
  for (const f of files) {
    const loc = f.folder_path ? `[${f.folder_path}] ` : "";
    lines.push(`- **${loc}${f.title}** (drive_id="${f.drive_id}", ${f.page_count} p., maj=${f.modified_time})`);
    if (f.summary) lines.push(`  Résumé: ${f.summary}`);
    for (const sec of f.sections || []) {
      const range =
        sec.start_page === sec.end_page
          ? `p.${sec.start_page}`
          : `p.${sec.start_page}-${sec.end_page}`;
      const concepts = sec.concepts?.length ? ` — ${sec.concepts.join(", ")}` : "";
      const notes = sec.has_user_notes
        ? ` [Notes perso${sec.user_notes_summary ? `: ${sec.user_notes_summary}` : ""}]`
        : "";
      lines.push(`  • (${range}) ${sec.title}${concepts}${notes}`);
    }
  }
  return lines.join("\n");
}

export function formatSommaireAsMarkdown(course, sommaireDoc) {
  const files = Object.values(sommaireDoc?.files || {});
  files.sort((a, b) =>
    `${a.folder_path}/${a.title}`.localeCompare(`${b.folder_path}/${b.title}`)
  );
  const out = [`# Sommaire — ${course.title}\n`];
  if (sommaireDoc?.last_sync_at) {
    out.push(`> Dernière synchronisation : ${sommaireDoc.last_sync_at}\n`);
  }
  for (const f of files) {
    const pathPrefix = f.folder_path ? `${f.folder_path} / ` : "";
    out.push(`## ${pathPrefix}${f.title} (${f.page_count} pages)`);
    if (f.summary) out.push(`\n${f.summary}\n`);
    for (const sec of f.sections || []) {
      const range =
        sec.start_page === sec.end_page
          ? `p. ${sec.start_page}`
          : `p. ${sec.start_page}–${sec.end_page}`;
      const concepts = sec.concepts?.length ? ` — *${sec.concepts.join(", ")}*` : "";
      const notes = sec.has_user_notes
        ? ` 📝 **Notes perso**${sec.user_notes_summary ? ` (${sec.user_notes_summary})` : ""}`
        : "";
      out.push(`- **${range}** : ${sec.title}${concepts}${notes}`);
    }
    out.push("");
  }
  return out.join("\n");
}
