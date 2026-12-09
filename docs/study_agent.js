import { loadStudyDocSynced, saveStudyDocSynced } from "./appdata_sync.js";
import { downloadDriveFileWithProgress, findNoteInTree } from "./drive_pwa.js";
import {
  countTokens,
  streamTurn,
  uint8ArrayToBase64,
} from "./gemini_client.js";
import { buildCompactSommaireForPrompt } from "./sommaire_engine.js";

const MAX_TOOL_ROUNDS = 6;
const MAX_PAGES_PER_TOOL_CALL = 10;

export function chatsKey(courseId) {
  return `chats_${courseId}`;
}

export function createEmptyThread(courseId, defaultModel = "") {
  const id = `thr_${Date.now()}_${Math.random().toString(36).slice(2, 7)}`;
  return {
    id,
    title: "Nouvelle session",
    course_id: courseId,
    extra_course_ids: [],
    model: defaultModel,
    compacted_summary: "",
    last_usage: { prompt_tokens: 0, limit: 1048576 },
    created_at: new Date().toISOString(),
    updated_at: new Date().toISOString(),
    messages: [],
  };
}

export async function loadCourseChats(getTokenFn, courseId) {
  const doc = await loadStudyDocSynced(getTokenFn, chatsKey(courseId));
  return {
    schema_version: 1,
    course_id: courseId,
    updated_at: doc?.updated_at || null,
    threads: Array.isArray(doc?.threads) ? doc.threads : [],
  };
}

export async function saveCourseChats(getTokenFn, chatsDoc, immediate = false) {
  return saveStudyDocSynced(getTokenFn, chatsKey(chatsDoc.course_id), chatsDoc, immediate);
}

export const AGENT_TOOL_DECLARATIONS = [
  {
    functionDeclarations: [
      {
        name: "get_file_outline",
        description:
          "Retourne le sommaire détaillé complet (sections, plages de pages, concepts et extraits de surlignages) d'un fichier Notein spécifique.",
        parameters: {
          type: "OBJECT",
          properties: {
            drive_id: {
              type: "STRING",
              description: "L'identifiant drive_id du fichier issu du Sommaire.",
            },
          },
          required: ["drive_id"],
        },
      },
      {
        name: "read_note_pages",
        description:
          "Extrait et fournit visuellement (en PDF multimodal) une sélection précise de pages (1-based) d'une note Notein ou d'un poly annoté pour lire équations, schémas et écriture manuscrite. Maximum 10 pages par appel.",
        parameters: {
          type: "OBJECT",
          properties: {
            drive_id: {
              type: "STRING",
              description: "L'identifiant drive_id du document.",
            },
            pages: {
              type: "ARRAY",
              items: { type: "INTEGER" },
              description: "Liste des numéros de pages 1-based à lire (ex: [12, 55]).",
            },
          },
          required: ["drive_id", "pages"],
        },
      },
      {
        name: "save_study_sheet",
        description:
          "Enregistre une fiche de révision interactive (sections pliables + formules cachées) dans l'onglet Révisions du cours.",
        parameters: {
          type: "OBJECT",
          properties: {
            title: { type: "STRING" },
            sections: {
              type: "ARRAY",
              items: {
                type: "OBJECT",
                properties: {
                  title: { type: "STRING" },
                  body_md: { type: "STRING" },
                  hidden_details_md: {
                    type: "STRING",
                    description: "Formules ou preuves à révéler en rappel actif.",
                  },
                },
                required: ["title", "body_md"],
              },
            },
          },
          required: ["title", "sections"],
        },
      },
      {
        name: "create_interactive_quiz",
        description:
          "Crée et enregistre un QCM interactif dans l'onglet Révisions à partir du cours étudié.",
        parameters: {
          type: "OBJECT",
          properties: {
            title: { type: "STRING" },
            questions: {
              type: "ARRAY",
              items: {
                type: "OBJECT",
                properties: {
                  question_md: { type: "STRING" },
                  choices: { type: "ARRAY", items: { type: "STRING" } },
                  correct_index: { type: "INTEGER" },
                  explanation_md: { type: "STRING" },
                  topic: { type: "STRING" },
                  cite_drive_id: { type: "STRING" },
                  cite_page: { type: "INTEGER" },
                },
                required: ["question_md", "choices", "correct_index", "explanation_md", "topic"],
              },
            },
          },
          required: ["title", "questions"],
        },
      },
      {
        name: "update_revision_plan",
        description:
          "Met à jour la checklist du plan de révision du cours dans l'onglet Révisions.",
        parameters: {
          type: "OBJECT",
          properties: {
            exam_date: { type: "STRING", description: "Format YYYY-MM-DD ou texte libre." },
            overview_md: { type: "STRING" },
            days: {
              type: "ARRAY",
              items: {
                type: "OBJECT",
                properties: {
                  day_label: { type: "STRING" },
                  focus_topic: { type: "STRING" },
                  tasks: {
                    type: "ARRAY",
                    items: {
                      type: "OBJECT",
                      properties: {
                        label: { type: "STRING" },
                        drive_id: { type: "STRING" },
                        start_page: { type: "INTEGER" },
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
        },
      },
    ],
  },
];

export function buildStudySystemInstruction({
  activeCourse,
  extraCourses = [],
  sommairesByCourseId = {},
  revisionsDoc = null,
}) {
  const courses = [activeCourse, ...extraCourses].filter(Boolean);
  const sommaireBlocks = courses.map((c) =>
    buildCompactSommaireForPrompt(c, sommairesByCourseId[c.folder_id])
  );

  const weakTopics = (revisionsDoc?.mastery?.weak_topics || [])
    .slice()
    .sort((a, b) => (b.misses || 0) - (a.misses || 0))
    .slice(0, 8);
  const masteryBlock =
    weakTopics.length > 0
      ? `\n### Points à renforcer détectés chez l'étudiant\n` +
        weakTopics
          .map((w) => `- ${w.topic} (${w.misses} erreur(s)/révision(s))`)
          .join("\n")
      : "";

  const text =
    `Tu es un tuteur universitaire exigeant, clair et pédagogue qui aide l'étudiant à réviser ses vrais cours Notein.\n` +
    `Règles strictes :\n` +
    `1. Commence toujours par consulter les Sommaires ci-dessous. Dès qu'une question porte sur un calcul, un théorème, une figure, une notation ou tes notes manuscrites, appelle l'outil \`read_note_pages(drive_id, pages)\` pour lire directement les pages concernées avant de répondre.\n` +
    `2. N'invente JAMAIS une équation ni un numéro de page : vérifie dans les pages lues.\n` +
    `3. Cite systématiquement tes sources avec cette syntaxe cliquable exacte : [[cite:<drive_id>:<page_1based>|<TitreCourt> p. <page>]].\n` +
    `4. Rédige les mathématiques proprement en LaTeX ($...$ inline et $$...$$ en bloc).\n` +
    `5. Réponds en français clair et structuré.\n\n` +
    `${sommaireBlocks.join("\n\n")}\n` +
    `${masteryBlock}`;

  return { parts: [{ text }] };
}

export function buildGeminiContentsFromThread(thread) {
  const contents = [];
  if (thread.compacted_summary && thread.compacted_summary.trim()) {
    contents.push({
      role: "user",
      parts: [
        {
          text:
            "[Mémoire compactée des échanges précédents]\n" +
            thread.compacted_summary.trim(),
        },
      ],
    });
    contents.push({
      role: "model",
      parts: [
        {
          text: "Compris, je tiens compte de ce résumé de notre session précédente.",
        },
      ],
    });
  }

  for (const msg of thread.messages || []) {
    if (!msg || !msg.role || !Array.isArray(msg.parts) || msg.parts.length === 0) {
      continue;
    }
    contents.push({
      role: msg.role,
      parts: msg.parts,
    });
  }
  return contents;
}

export function stripInlineBlobsFromParts(parts) {
  return (parts || []).map((p) => {
    if (p.functionResponse) {
      const cloned = structuredClone(p);
      if (cloned.functionResponse.parts) {
        delete cloned.functionResponse.parts;
        cloned.functionResponse.response = {
          ...(cloned.functionResponse.response || {}),
          compacted_note: "Mini-PDF déjà analysé et retiré de l'historique.",
        };
      }
      return cloned;
    }
    if (p.inlineData) {
      return { text: "[Pièce jointe PDF compactée]" };
    }
    return structuredClone(p);
  });
}

export async function runAgentChatTurn({
  thread,
  userText,
  apiKey,
  modelId,
  modelLimit = 1048576,
  systemInstruction,
  tree,
  sommairesByCourseId,
  getToken,
  extractPdfSubset,
  onSaveSheet,
  onCreateQuiz,
  onUpdatePlan,
  onRenderUpdate,
  onToolStatus,
  signal,
}) {
  const cleanPrompt = String(userText || "").trim();
  if (!cleanPrompt) return thread;

  if (thread.messages.length === 0 && (!thread.title || thread.title === "Nouvelle session")) {
    thread.title = cleanPrompt.slice(0, 44) + (cleanPrompt.length > 44 ? "…" : "");
  }
  thread.model = modelId;

  thread.messages.push({
    role: "user",
    parts: [{ text: cleanPrompt }],
    display_text: cleanPrompt,
    timestamp: new Date().toISOString(),
  });
  if (onRenderUpdate) onRenderUpdate(thread);

  for (let round = 0; round < MAX_TOOL_ROUNDS; round++) {
    const modelMsg = {
      role: "model",
      parts: [],
      display_text: "",
      timestamp: new Date().toISOString(),
    };
    thread.messages.push(modelMsg);

    const runStreamOnce = () => {
      const contents = buildGeminiContentsFromThread(thread);
      // Exclure le modelMsg vide en fin de tableau
      contents.pop();
      return streamTurn(
        apiKey,
        modelId,
        {
          systemInstruction,
          contents,
          tools: AGENT_TOOL_DECLARATIONS,
        },
        {
          signal,
          onTextDelta: (delta) => {
            modelMsg.display_text += delta;
            if (onRenderUpdate) onRenderUpdate(thread);
          },
        }
      );
    };

    let turnResult;
    try {
      turnResult = await runStreamOnce();
    } catch (err) {
      const is400 = String(err?.message || "").includes("(400)");
      const fallbackParts = thread._lastFallbackPdfParts;
      if (is400 && Array.isArray(fallbackParts) && fallbackParts.length > 0) {
        // Fallback compatibilité pour modèles qui refusent inlineData dans functionResponse.parts
        const prevFnIdx = thread.messages.length - 2;
        if (prevFnIdx >= 0 && thread.messages[prevFnIdx].role === "function") {
          thread.messages[prevFnIdx].parts = stripInlineBlobsFromParts(
            thread.messages[prevFnIdx].parts
          );
          thread.messages.splice(prevFnIdx + 1, 0, {
            role: "user",
            parts: fallbackParts,
            display_text: "",
            timestamp: new Date().toISOString(),
          });
        }
        delete thread._lastFallbackPdfParts;
        modelMsg.display_text = "";
        turnResult = await runStreamOnce();
      } else {
        thread.messages.pop();
        throw err;
      }
    }

    modelMsg.parts = turnResult.parts;
    modelMsg.display_text = turnResult.text;

    if (turnResult.usageMetadata?.promptTokenCount) {
      thread.last_usage = {
        prompt_tokens: Number(turnResult.usageMetadata.promptTokenCount),
        limit: modelLimit,
      };
    }

    if (onRenderUpdate) onRenderUpdate(thread);

    const fnCalls = turnResult.functionCalls;
    if (!fnCalls || fnCalls.length === 0) {
      break;
    }

    // Exécuter tous les appels d'outils dans l'ordre et regrouper toutes les
    // functionResponse parts dans UN seul tour role="function" (exigence Gemini).
    const fnRespParts = [];
    const fallbackPdfUserParts = [];
    const toolSummaries = [];

    for (const fcPart of fnCalls) {
      const fc = fcPart.functionCall;
      const name = fc.name;
      const args = fc.args || {};

      if (name === "get_file_outline") {
        if (onToolStatus) onToolStatus("Consultation du sommaire détaillé…");
        let foundFile = null;
        for (const sdoc of Object.values(sommairesByCourseId || {})) {
          if (sdoc?.files?.[args.drive_id]) {
            foundFile = sdoc.files[args.drive_id];
            break;
          }
        }
        toolSummaries.push(
          foundFile ? `Sommaire consulté : ${foundFile.title}` : "Fichier absent des sommaires"
        );
        fnRespParts.push({
          functionResponse: {
            name,
            response: foundFile
              ? {
                  title: foundFile.title,
                  folder_path: foundFile.folder_path,
                  page_count: foundFile.page_count,
                  summary: foundFile.summary,
                  sections: foundFile.sections,
                  highlights: Object.entries(foundFile.page_fingerprints || {})
                    .filter(([, v]) => (v.quote_snippets || []).length > 0)
                    .map(([pid, v]) => ({
                      page: (v.page_index || 0) + 1,
                      page_id: pid,
                      quotes: v.quote_snippets,
                    })),
                }
              : { error: "drive_id introuvable dans les sommaires du cours." },
          },
        });
      } else if (name === "read_note_pages") {
        const noteNode = findNoteInTree(tree, args.drive_id);
        const requested1Based = Array.isArray(args.pages)
          ? [...new Set(args.pages.map((p) => Number(p) | 0).filter((p) => p >= 1))]
              .sort((a, b) => a - b)
              .slice(0, MAX_PAGES_PER_TOOL_CALL)
          : [];

        if (!noteNode || requested1Based.length === 0) {
          toolSummaries.push("Pages introuvables");
          fnRespParts.push({
            functionResponse: {
              name,
              response: { error: "Note introuvable ou liste de pages vide." },
            },
          });
          continue;
        }

        if (onToolStatus) {
          onToolStatus(`Lecture de ${noteNode.title} (p. ${requested1Based.join(", ")})…`);
        }

        const token = await getToken();
        const dbBuf = await downloadDriveFileWithProgress(
          token,
          noteNode.drive_id,
          noteNode.size_bytes
        );
        const zeroBased = requested1Based.map((p) => p - 1);
        const sub = await extractPdfSubset(
          dbBuf,
          noteNode.drive_name || `${noteNode.title}.dbfile`,
          noteNode.title,
          zeroBased
        );
        const pdfBase64 = uint8ArrayToBase64(sub.pdfBytes);
        const pageMapText = requested1Based
          .map((realP, idx) => `Mini-PDF p.${idx + 1} = ${noteNode.title} p.${realP} (drive_id="${noteNode.drive_id}")`)
          .join(" ; ");

        toolSummaries.push(
          `Pages lues : ${noteNode.title} (p. ${requested1Based.join(", ")}, ${Math.round(
            sub.pdfBytes.byteLength / 1024
          )} Ko)`
        );

        fnRespParts.push({
          functionResponse: {
            name,
            response: {
              status: "ok",
              title: noteNode.title,
              drive_id: noteNode.drive_id,
              page_mapping: pageMapText,
            },
            parts: [
              {
                inlineData: {
                  mimeType: "application/pdf",
                  data: pdfBase64,
                },
              },
            ],
          },
        });
        fallbackPdfUserParts.push({
          text: `PDF extrait (${pageMapText}) :`,
        });
        fallbackPdfUserParts.push({
          inlineData: { mimeType: "application/pdf", data: pdfBase64 },
        });
      } else if (name === "save_study_sheet") {
        if (onToolStatus) onToolStatus(`Enregistrement fiche « ${args.title} »…`);
        const saved = onSaveSheet ? await onSaveSheet(args) : null;
        toolSummaries.push(`Fiche enregistrée : ${args.title}`);
        fnRespParts.push({
          functionResponse: {
            name,
            response: { status: "saved", sheet_id: saved?.id || "ok" },
          },
        });
      } else if (name === "create_interactive_quiz") {
        if (onToolStatus) onToolStatus(`Création QCM « ${args.title} »…`);
        const saved = onCreateQuiz ? await onCreateQuiz(args) : null;
        toolSummaries.push(
          `QCM créé (${(args.questions || []).length} questions) : ${args.title}`
        );
        fnRespParts.push({
          functionResponse: {
            name,
            response: { status: "created", quiz_id: saved?.id || "ok" },
          },
        });
      } else if (name === "update_revision_plan") {
        if (onToolStatus) onToolStatus("Mise à jour du plan de révision…");
        if (onUpdatePlan) await onUpdatePlan(args);
        toolSummaries.push("Plan de révision mis à jour");
        fnRespParts.push({
          functionResponse: { name, response: { status: "updated" } },
        });
      } else {
        fnRespParts.push({
          functionResponse: { name, response: { error: "Outil inconnu" } },
        });
      }
    }

    thread.messages.push({
      role: "function",
      parts: fnRespParts,
      tool_summary: toolSummaries.join(" · "),
      timestamp: new Date().toISOString(),
    });
    if (onRenderUpdate) onRenderUpdate(thread);
    if (onToolStatus) onToolStatus("Synthèse de la réponse…");

    // Note : si un modèle plus ancien refuse functionResponse.parts, le tour suivant
    // lèverait HTTP 400 -> fallback automatique en basculant l'inlineData en tour user.
    if (fallbackPdfUserParts.length > 0) {
      thread._lastFallbackPdfParts = fallbackPdfUserParts;
    } else {
      delete thread._lastFallbackPdfParts;
    }
  }

  delete thread._lastFallbackPdfParts;
  thread.updated_at = new Date().toISOString();
  if (onToolStatus) onToolStatus("");
  return thread;
}

/**
 * Compacte les anciens messages d'un thread en un résumé dense et supprime les blobs PDF passés.
 */
export async function compactThread({
  thread,
  apiKey,
  modelId,
  modelLimit = 1048576,
  systemInstruction,
}) {
  const msgs = thread.messages || [];
  if (msgs.length <= 2) {
    // Strip uniquement les éventuels gros blobs si peu de messages
    thread.messages = msgs.map((m) => ({
      ...m,
      parts: stripInlineBlobsFromParts(m.parts),
    }));
    return thread;
  }

  // Trouver une frontière role === "user" laissant les 1 ou 2 derniers échanges récents
  const userIndices = [];
  for (let i = 0; i < msgs.length; i++) {
    if (msgs[i].role === "user") userIndices.push(i);
  }
  const splitIdx =
    userIndices.length >= 2 ? userIndices[userIndices.length - 1] : Math.max(0, msgs.length - 2);

  const older = msgs.slice(0, splitIdx);
  const kept = msgs.slice(splitIdx).map((m) => ({
    ...m,
    parts: stripInlineBlobsFromParts(m.parts),
  }));

  if (older.length > 0 && apiKey && modelId) {
    const transcriptLines = [];
    if (thread.compacted_summary) {
      transcriptLines.push(`[Résumé antérieur]\n${thread.compacted_summary}`);
    }
    for (const m of older) {
      if (m.role === "user") {
        transcriptLines.push(`Étudiant : ${m.display_text || m.parts?.[0]?.text || ""}`);
      } else if (m.role === "model" && m.display_text) {
        transcriptLines.push(`Tuteur : ${m.display_text}`);
      } else if (m.role === "function" && m.tool_summary) {
        transcriptLines.push(`[Outil : ${m.tool_summary}]`);
      }
    }

    const res = await streamTurn(apiKey, modelId, {
      contents: [
        {
          role: "user",
          parts: [
            {
              text:
                "Résume de façon ultra-dense mais fidèle cette session de révision universitaire.\n" +
                "Conserve impérativement : les notions abordées, les équations LaTeX clés vérifiées, les citations [[cite:...]], et les difficultés/erreurs de l'étudiant.\n\n" +
                transcriptLines.join("\n\n"),
            },
          ],
        },
      ],
    });
    if (res.text && res.text.trim()) {
      thread.compacted_summary = res.text.trim();
    }
  }

  thread.messages = kept;
  thread.updated_at = new Date().toISOString();

  if (apiKey && modelId) {
    const tokens = await countTokens(apiKey, modelId, {
      systemInstruction,
      contents: buildGeminiContentsFromThread(thread),
      tools: AGENT_TOOL_DECLARATIONS,
    });
    if (tokens !== null) {
      thread.last_usage = { prompt_tokens: tokens, limit: modelLimit };
    }
  }

  return thread;
}
