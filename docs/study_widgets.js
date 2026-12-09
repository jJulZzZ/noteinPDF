import { loadStudyDocSynced, saveStudyDocSynced } from "./appdata_sync.js";
import { downloadDriveFileWithProgress, findNoteInTree } from "./drive_pwa.js";
import { generateStructuredJson, uint8ArrayToBase64 } from "./gemini_client.js";
import { buildCompactSommaireForPrompt } from "./sommaire_engine.js";

export function revisionsKey(courseId) {
  return `revisions_${courseId}`;
}

export function emptyRevisionsDoc(courseId) {
  return {
    schema_version: 1,
    course_id: courseId,
    updated_at: null,
    sheets: [],
    flashcards: [],
    quizzes: [],
    last_recap: null,
    revision_plan: null,
    mastery: {
      weak_topics: [],
      mastered_topics: [],
    },
  };
}

export async function loadCourseRevisions(getTokenFn, courseId) {
  const doc = await loadStudyDocSynced(getTokenFn, revisionsKey(courseId));
  if (!doc) return emptyRevisionsDoc(courseId);
  return {
    ...emptyRevisionsDoc(courseId),
    ...doc,
    mastery: {
      weak_topics: Array.isArray(doc?.mastery?.weak_topics) ? doc.mastery.weak_topics : [],
      mastered_topics: Array.isArray(doc?.mastery?.mastered_topics)
        ? doc.mastery.mastered_topics
        : [],
    },
  };
}

export async function saveCourseRevisions(getTokenFn, revDoc, immediate = false) {
  return saveStudyDocSynced(getTokenFn, revisionsKey(revDoc.course_id), revDoc, immediate);
}

export function recordMasteryResult(revDoc, { topic, isCorrect, citeDriveId = "", citePage = 1 }) {
  const cleanTopic = String(topic || "Notion générale").trim();
  const weak = revDoc.mastery.weak_topics;
  const mastered = revDoc.mastery.mastered_topics;
  const now = new Date().toISOString();

  if (isCorrect) {
    const wIdx = weak.findIndex((w) => w.topic.toLowerCase() === cleanTopic.toLowerCase());
    if (wIdx >= 0) {
      weak[wIdx].misses = Math.max(0, (weak[wIdx].misses || 1) - 1);
      if (weak[wIdx].misses === 0) weak.splice(wIdx, 1);
    }
    const mHit = mastered.find((m) => m.topic.toLowerCase() === cleanTopic.toLowerCase());
    if (mHit) {
      mHit.hits = (mHit.hits || 0) + 1;
      mHit.last_seen = now;
    } else {
      mastered.push({ topic: cleanTopic, hits: 1, last_seen: now });
    }
  } else {
    const wHit = weak.find((w) => w.topic.toLowerCase() === cleanTopic.toLowerCase());
    if (wHit) {
      wHit.misses = (wHit.misses || 0) + 1;
      wHit.last_seen = now;
      if (citeDriveId) {
        wHit.cite_drive_id = citeDriveId;
        wHit.cite_page = citePage || 1;
      }
    } else {
      weak.push({
        topic: cleanTopic,
        misses: 1,
        last_seen: now,
        cite_drive_id: citeDriveId,
        cite_page: citePage || 1,
      });
    }
  }
  return revDoc;
}

const QUIZ_SCHEMA = {
  type: "object",
  properties: {
    title: { type: "string" },
    questions: {
      type: "array",
      items: {
        type: "object",
        properties: {
          question_md: { type: "string" },
          choices: { type: "array", items: { type: "string" } },
          correct_index: { type: "integer" },
          explanation_md: { type: "string" },
          topic: { type: "string" },
          cite_drive_id: { type: "string" },
          cite_page: { type: "integer" },
        },
        required: [
          "question_md",
          "choices",
          "correct_index",
          "explanation_md",
          "topic",
        ],
      },
    },
  },
  required: ["title", "questions"],
};

const SHEET_FLASHCARDS_SCHEMA = {
  type: "object",
  properties: {
    title: { type: "string" },
    sections: {
      type: "array",
      items: {
        type: "object",
        properties: {
          title: { type: "string" },
          body_md: { type: "string" },
          hidden_details_md: { type: "string" },
          cite_drive_id: { type: "string" },
          cite_page: { type: "integer" },
        },
        required: ["title", "body_md"],
      },
    },
    flashcards: {
      type: "array",
      items: {
        type: "object",
        properties: {
          topic: { type: "string" },
          front_md: { type: "string" },
          back_md: { type: "string" },
          cite_drive_id: { type: "string" },
          cite_page: { type: "integer" },
        },
        required: ["topic", "front_md", "back_md"],
      },
    },
  },
  required: ["title", "sections", "flashcards"],
};

const PLAN_SCHEMA = {
  type: "object",
  properties: {
    overview_md: { type: "string" },
    days: {
      type: "array",
      items: {
        type: "object",
        properties: {
          day_label: { type: "string" },
          focus_topic: { type: "string" },
          tasks: {
            type: "array",
            items: {
              type: "object",
              properties: {
                label: { type: "string" },
                drive_id: { type: "string" },
                start_page: { type: "integer" },
              },
              required: ["label"],
            },
          },
        },
        required: ["day_label", "focus_topic", "tasks"],
      },
    },
  },
  required: ["overview_md", "days"],
};

async function buildSampledPagesParts({
  targetFiles,
  tree,
  getToken,
  extractPdfSubset,
  maxTotalPages = 12,
}) {
  const parts = [];
  let budget = maxTotalPages;
  for (const f of targetFiles || []) {
    if (budget <= 0) break;
    const noteNode = findNoteInTree(tree, f.drive_id);
    if (!noteNode) continue;

    // Priorise les pages qui ont des notes perso ou le début/fin récent du document
    const fps = Object.values(f.page_fingerprints || {});
    const noted = fps.filter((p) => (p.stroke_count || 0) > 0 || (p.quote_count || 0) > 0);
    const chosen = (noted.length > 0 ? noted : fps)
      .slice(0, Math.min(budget, 6))
      .map((p) => p.page_index);
    if (chosen.length === 0) chosen.push(0);

    const token = await getToken();
    const buf = await downloadDriveFileWithProgress(token, noteNode.drive_id, noteNode.size_bytes);
    const sub = await extractPdfSubset(
      buf,
      noteNode.drive_name || `${noteNode.title}.dbfile`,
      noteNode.title,
      chosen
    );
    const mapping = chosen.map((idx, i) => `mini-PDF p.${i + 1} = ${f.title} p.${idx + 1}`).join(", ");
    parts.push({ text: `Extrait réel (${mapping}, drive_id="${f.drive_id}") :` });
    parts.push({ inlineData: { mimeType: "application/pdf", data: uint8ArrayToBase64(sub.pdfBytes) } });
    budget -= chosen.length;
  }
  return parts;
}

export async function generateQuizFromCourse({
  course,
  sommaireDoc,
  revDoc,
  selectedDriveIds,
  questionCount = 5,
  difficulty = "Partiel",
  apiKey,
  modelId,
  tree,
  getToken,
  extractPdfSubset,
}) {
  const allFiles = Object.values(sommaireDoc?.files || {});
  const targetFiles =
    selectedDriveIds && selectedDriveIds.length > 0
      ? allFiles.filter((f) => selectedDriveIds.includes(f.drive_id))
      : allFiles;
  if (targetFiles.length === 0) {
    throw new Error("Indexez d'abord le Sommaire de ce cours pour générer un QCM ciblé.");
  }

  const weakList = (revDoc?.mastery?.weak_topics || [])
    .slice(0, 6)
    .map((w) => w.topic)
    .join(", ");
  const promptText =
    `Génère un QCM de niveau « ${difficulty} » comportant exactement ${questionCount} questions en français sur les fichiers suivants :\n` +
    `${buildCompactSommaireForPrompt(course, { files: Object.fromEntries(targetFiles.map((f) => [f.drive_id, f])) })}\n` +
    (weakList ? `\nPoints faibles prioritaires à tester : ${weakList}.\n` : "") +
    `\nContraintes :\n` +
    `- Chaque question doit avoir exactement 4 choix, un correct_index (0..3), une explication claire en Markdown+LaTeX ($...$), un topic court, et si possible cite_drive_id + cite_page (1-based).\n`;

  const extraPdfParts = await buildSampledPagesParts({
    targetFiles: targetFiles.slice(0, 2),
    tree,
    getToken,
    extractPdfSubset,
    maxTotalPages: 8,
  });

  const res = await generateStructuredJson(apiKey, modelId, {
    temperature: 0.35,
    responseSchema: QUIZ_SCHEMA,
    contents: [{ role: "user", parts: [{ text: promptText }, ...extraPdfParts] }],
  });

  const quiz = {
    id: `qcm_${Date.now()}`,
    title: res.data?.title || `QCM — ${course.title}`,
    created_at: new Date().toISOString(),
    difficulty,
    questions: (res.data?.questions || []).map((q) => ({
      ...q,
      choices: Array.isArray(q.choices) ? q.choices.slice(0, 4) : [],
      correct_index: Math.min(3, Math.max(0, Number(q.correct_index || 0))),
    })),
    user_answers: [],
    score: null,
  };
  revDoc.quizzes.unshift(quiz);
  return { quiz, revDoc };
}

export async function generateStudySheetAndFlashcards({
  course,
  sommaireDoc,
  revDoc,
  selectedDriveIds,
  focusTopic = "",
  apiKey,
  modelId,
  tree,
  getToken,
  extractPdfSubset,
}) {
  const allFiles = Object.values(sommaireDoc?.files || {});
  const targetFiles =
    selectedDriveIds && selectedDriveIds.length > 0
      ? allFiles.filter((f) => selectedDriveIds.includes(f.drive_id))
      : allFiles;
  if (targetFiles.length === 0) {
    throw new Error("Indexez d'abord le Sommaire de ce cours.");
  }

  const promptText =
    `Crée une fiche de révision synthétique ET 6 flashcards recto-verso en français` +
    (focusTopic ? ` centrées sur « ${focusTopic} »` : "") +
    `.\n${buildCompactSommaireForPrompt(course, { files: Object.fromEntries(targetFiles.map((f) => [f.drive_id, f])) })}\n` +
    `Mets les formules ou démonstrations à mémoriser dans \`hidden_details_md\` pour le mode rappel actif, et utilise LaTeX ($...$ / $$...$$).`;

  const extraPdfParts = await buildSampledPagesParts({
    targetFiles: targetFiles.slice(0, 2),
    tree,
    getToken,
    extractPdfSubset,
    maxTotalPages: 8,
  });

  const res = await generateStructuredJson(apiKey, modelId, {
    temperature: 0.25,
    responseSchema: SHEET_FLASHCARDS_SCHEMA,
    contents: [{ role: "user", parts: [{ text: promptText }, ...extraPdfParts] }],
  });

  const sheet = {
    id: `sheet_${Date.now()}`,
    title: res.data?.title || `Fiche — ${course.title}`,
    created_at: new Date().toISOString(),
    sections: res.data?.sections || [],
  };
  revDoc.sheets.unshift(sheet);

  const newCards = (res.data?.flashcards || []).map((c, idx) => ({
    id: `fc_${Date.now()}_${idx}`,
    topic: c.topic || course.title,
    front_md: c.front_md,
    back_md: c.back_md,
    cite_drive_id: c.cite_drive_id || "",
    cite_page: c.cite_page || 1,
    status: "new",
  }));
  revDoc.flashcards.unshift(...newCards);

  return { sheet, flashcards: newCards, revDoc };
}

export async function generateLastLessonRecap({
  course,
  courseFiles,
  sommaireDoc,
  revDoc,
  apiKey,
  modelId,
  tree,
  getToken,
  extractPdfSubset,
}) {
  const sorted = (courseFiles || [])
    .slice()
    .sort((a, b) => (b.modified_time || "").localeCompare(a.modified_time || ""))
    .slice(0, 2);

  if (sorted.length === 0) {
    throw new Error("Aucun fichier Notein trouvé dans ce cours.");
  }

  const summaryFiles = sorted
    .map((f) => sommaireDoc?.files?.[f.drive_id])
    .filter(Boolean);

  const extraPdfParts = [];
  for (const rf of sorted) {
    const noteNode = findNoteInTree(tree, rf.drive_id);
    if (!noteNode) continue;
    const token = await getToken();
    const buf = await downloadDriveFileWithProgress(token, noteNode.drive_id, noteNode.size_bytes);
    const cachedFp = Object.values(sommaireDoc?.files?.[rf.drive_id]?.page_fingerprints || {});
    const lastPages =
      cachedFp.length > 0
        ? cachedFp.slice(-5).map((p) => p.page_index)
        : [0, 1, 2];
    const sub = await extractPdfSubset(
      buf,
      noteNode.drive_name || `${noteNode.title}.dbfile`,
      noteNode.title,
      lastPages
    );
    const mapTxt = lastPages.map((idx, i) => `mini-PDF p.${i + 1} = ${rf.title} p.${idx + 1}`).join(", ");
    extraPdfParts.push({ text: `Pages récentes (${mapTxt}, drive_id="${rf.drive_id}") :` });
    extraPdfParts.push({ inlineData: { mimeType: "application/pdf", data: uint8ArrayToBase64(sub.pdfBytes) } });
  }

  const promptText =
    `À partir des documents modifiés le plus récemment dans le cours « ${course.title} », rédige un "Résumé du dernier cours" clair et directement utile avant la prochaine séance.\n` +
    `Structure : 1) Idées centrales vues récemment, 2) Formules/définitions clés (en LaTeX), 3) Points notés à la main / exercices entamés, avec citations [[cite:<drive_id>:<page>|<Titre> p. <page>]].\n` +
    (summaryFiles.length
      ? buildCompactSommaireForPrompt(course, { files: Object.fromEntries(summaryFiles.map((f) => [f.drive_id, f])) })
      : "");

  const res = await generateStructuredJson(apiKey, modelId, {
    temperature: 0.25,
    responseSchema: {
      type: "object",
      properties: { recap_md: { type: "string" } },
      required: ["recap_md"],
    },
    contents: [{ role: "user", parts: [{ text: promptText }, ...extraPdfParts] }],
  });

  revDoc.last_recap = {
    generated_at: new Date().toISOString(),
    files_used: sorted.map((f) => ({ drive_id: f.drive_id, title: f.title })),
    recap_md: res.data?.recap_md || "",
  };
  return { recap: revDoc.last_recap, revDoc };
}

export async function generateRevisionPlan({
  course,
  sommaireDoc,
  revDoc,
  examDate,
  hoursPerDay = 2,
  apiKey,
  modelId,
}) {
  const allFiles = Object.values(sommaireDoc?.files || {});
  if (allFiles.length === 0) {
    throw new Error("Indexez d'abord le Sommaire du cours pour bâtir un plan réaliste.");
  }

  const weakList = (revDoc?.mastery?.weak_topics || [])
    .map((w) => `- ${w.topic} (${w.misses} erreurs)`)
    .join("\n");

  const promptText =
    `Construis un plan de révision réaliste et structuré jusqu'à l'examen prévu le « ${examDate || "prochainement"} » (${hoursPerDay} h/jour).\n` +
    `Priorise les points faibles détectés puis couvre tout le sommaire :\n` +
    (weakList ? `Points à renforcer :\n${weakList}\n\n` : "") +
    buildCompactSommaireForPrompt(course, sommaireDoc);

  const res = await generateStructuredJson(apiKey, modelId, {
    temperature: 0.3,
    responseSchema: PLAN_SCHEMA,
    contents: [{ role: "user", parts: [{ text: promptText }] }],
  });

  revDoc.revision_plan = {
    exam_date: examDate || "",
    hours_per_day: Number(hoursPerDay || 2),
    generated_at: new Date().toISOString(),
    overview_md: res.data?.overview_md || "",
    days: (res.data?.days || []).map((d, di) => ({
      day_label: d.day_label,
      focus_topic: d.focus_topic,
      tasks: (d.tasks || []).map((t, ti) => ({
        id: `task_${Date.now()}_${di}_${ti}`,
        label: t.label,
        drive_id: t.drive_id || "",
        start_page: Number(t.start_page || 1),
        done: false,
      })),
    })),
  };

  return { plan: revDoc.revision_plan, revDoc };
}
