const GEMINI_API_BASE = "https://generativelanguage.googleapis.com/v1beta";
const API_KEY_STORAGE = "notein_gemini_api_key_v1";
const MODELS_CACHE_STORAGE = "notein_gemini_models_cache_v1";
const MODELS_TTL_MS = 24 * 60 * 60 * 1000;

export function getGeminiApiKey() {
  return (localStorage.getItem(API_KEY_STORAGE) || "").trim();
}

export function saveGeminiApiKey(key) {
  const clean = (key || "").trim();
  if (clean) localStorage.setItem(API_KEY_STORAGE, clean);
  else localStorage.removeItem(API_KEY_STORAGE);
  return clean;
}

export function uint8ArrayToBase64(bytes) {
  const u8 = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
  let binary = "";
  const chunkSize = 0x8000;
  for (let i = 0; i < u8.length; i += chunkSize) {
    const slice = u8.subarray(i, i + chunkSize);
    binary += String.fromCharCode.apply(null, slice);
  }
  return btoa(binary);
}

export function getCachedModelsList() {
  try {
    const raw = localStorage.getItem(MODELS_CACHE_STORAGE);
    if (!raw) return null;
    const parsed = JSON.parse(raw);
    if (!parsed || !Array.isArray(parsed.models)) return null;
    const fresh = Date.now() - Number(parsed.fetched_at || 0) < MODELS_TTL_MS;
    return { models: parsed.models, fresh };
  } catch {
    return null;
  }
}

export function filterAndSortGeminiModels(rawModels) {
  const excludedSubstrings = [
    "embedding",
    "aqa",
    "imagen",
    "veo",
    "tts",
    "native-audio",
    "robotics",
    "computer-use",
  ];
  const filtered = [];
  for (const m of rawModels || []) {
    const methods = m.supportedGenerationMethods || [];
    if (!methods.includes("generateContent")) continue;
    const fullName = String(m.name || "");
    const id = fullName.replace(/^models\//, "");
    const lower = id.toLowerCase();
    if (!lower.startsWith("gemini")) continue;
    if (excludedSubstrings.some((ex) => lower.includes(ex))) continue;

    filtered.push({
      id,
      name: fullName,
      displayName: m.displayName || id,
      description: m.description || "",
      inputTokenLimit: Number(m.inputTokenLimit || 1048576),
      outputTokenLimit: Number(m.outputTokenLimit || 65536),
    });
  }

  // Trie du plus récent/pertinent au moins pertinent (sans hardcoder un seul nom)
  filtered.sort((a, b) => {
    const score = (id) => {
      const m = id.match(/gemini-(\d+(?:\.\d+)?)/i);
      const ver = m ? parseFloat(m[1]) * 100 : 0;
      const latestPenalty = id.includes("latest") ? 5 : 0;
      const proBonus = id.includes("pro") ? 4 : id.includes("flash-lite") ? 1 : 3;
      const expPenalty = id.includes("exp") ? -2 : 0;
      return ver + latestPenalty + proBonus + expPenalty;
    };
    const diff = score(b.id) - score(a.id);
    return diff !== 0 ? diff : a.id.localeCompare(b.id);
  });

  return filtered;
}

export async function fetchAvailableModels(apiKey, forceRefresh = false) {
  if (!forceRefresh) {
    const cached = getCachedModelsList();
    if (cached?.fresh && cached.models.length > 0) {
      return cached.models;
    }
  }
  if (!apiKey) {
    throw new Error("Clé API Gemini manquante.");
  }

  const allRaw = [];
  let pageToken = "";
  do {
    const params = new URLSearchParams({ pageSize: "100" });
    if (pageToken) params.set("pageToken", pageToken);
    const resp = await fetch(`${GEMINI_API_BASE}/models?${params}`, {
      headers: { "x-goog-api-key": apiKey },
    });
    if (!resp.ok) {
      const txt = await resp.text().catch(() => "");
      throw new Error(`Erreur API Gemini /models (${resp.status}) : ${txt.slice(0, 180)}`);
    }
    const data = await resp.json();
    if (Array.isArray(data.models)) {
      allRaw.push(...data.models);
    }
    pageToken = data.nextPageToken || "";
  } while (pageToken);

  const models = filterAndSortGeminiModels(allRaw);
  localStorage.setItem(
    MODELS_CACHE_STORAGE,
    JSON.stringify({ fetched_at: Date.now(), models })
  );
  return models;
}

export function pickDefaultSommaireModel(models) {
  if (!models || models.length === 0) return "";
  const flashLite = models.find((m) => /flash-lite/i.test(m.id) && !/preview/i.test(m.id));
  if (flashLite) return flashLite.id;
  const flash = models.find((m) => /flash/i.test(m.id) && !/thinking/i.test(m.id));
  if (flash) return flash.id;
  return models[0].id;
}

export function pickDefaultChatModel(models) {
  if (!models || models.length === 0) return "";
  const flash = models.find((m) => /flash/i.test(m.id) && !/lite/i.test(m.id));
  if (flash) return flash.id;
  return models[0].id;
}

async function fetchWithBackoff(url, init, retries = 3) {
  let delayMs = 1500;
  for (let attempt = 0; attempt <= retries; attempt++) {
    const resp = await fetch(url, init);
    if (resp.status !== 429 && resp.status !== 503) {
      return resp;
    }
    if (attempt === retries) return resp;
    await new Promise((r) => setTimeout(r, delayMs));
    delayMs *= 2;
  }
}

export async function countTokens(apiKey, modelId, payload) {
  if (!apiKey || !modelId) return null;
  const url = `${GEMINI_API_BASE}/models/${encodeURIComponent(modelId)}:countTokens`;
  const body = {
    generateContentRequest: {
      model: `models/${modelId}`,
      contents: payload.contents || [],
      ...(payload.systemInstruction ? { systemInstruction: payload.systemInstruction } : {}),
      ...(payload.tools ? { tools: payload.tools } : {}),
    },
  };
  const resp = await fetch(url, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      "x-goog-api-key": apiKey,
    },
    body: JSON.stringify(body),
  });
  if (!resp.ok) return null;
  const data = await resp.json();
  return Number(data.totalTokens || 0);
}

export async function generateStructuredJson(
  apiKey,
  modelId,
  { systemInstruction, contents, responseSchema, temperature = 0.2 }
) {
  if (!apiKey) throw new Error("Clé API Gemini manquante (voir Réglages).");
  if (!modelId) throw new Error("Aucun modèle Gemini sélectionné.");

  const url = `${GEMINI_API_BASE}/models/${encodeURIComponent(modelId)}:generateContent`;
  const body = {
    contents,
    ...(systemInstruction ? { systemInstruction } : {}),
    generationConfig: {
      temperature,
      responseMimeType: "application/json",
      ...(responseSchema ? { responseSchema } : {}),
    },
  };

  const resp = await fetchWithBackoff(url, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      "x-goog-api-key": apiKey,
    },
    body: JSON.stringify(body),
  });

  if (!resp.ok) {
    const txt = await resp.text().catch(() => "");
    throw new Error(`Erreur Gemini (${resp.status}) : ${txt.slice(0, 260)}`);
  }

  const data = await resp.json();
  const cand = data?.candidates?.[0];
  const parts = cand?.content?.parts || [];
  const textPart = parts.filter((p) => typeof p.text === "string" && !p.thought).map((p) => p.text).join("");
  if (!textPart) {
    throw new Error("Réponse JSON vide reçue de Gemini.");
  }
  const cleanJson = textPart.replace(/^```json\s*/i, "").replace(/```\s*$/, "").trim();
  return {
    data: JSON.parse(cleanJson),
    usageMetadata: data.usageMetadata || null,
  };
}

/**
 * Exécute un tour en streaming SSE (`:streamGenerateContent?alt=sse`) en préservant
 * strictement toutes les parts brutes du modèle (dont `thoughtSignature` et `functionCall`).
 */
export async function streamTurn(
  apiKey,
  modelId,
  payload,
  { onTextDelta, onThoughtDelta, signal } = {}
) {
  if (!apiKey) throw new Error("Clé API Gemini manquante (voir Réglages).");
  if (!modelId) throw new Error("Aucun modèle Gemini sélectionné.");

  const url = `${GEMINI_API_BASE}/models/${encodeURIComponent(modelId)}:streamGenerateContent?alt=sse`;
  const resp = await fetchWithBackoff(url, {
    method: "POST",
    signal,
    headers: {
      "Content-Type": "application/json",
      "x-goog-api-key": apiKey,
    },
    body: JSON.stringify(payload),
  });

  if (!resp.ok) {
    const txt = await resp.text().catch(() => "");
    throw new Error(`Erreur Gemini (${resp.status}) : ${txt.slice(0, 280)}`);
  }

  const reader = resp.body.getReader();
  const decoder = new TextDecoder("utf-8");
  let buffer = "";

  const assembledParts = [];
  let usageMetadata = null;
  let finishReason = null;

  function mergeIncomingPart(part) {
    if (!part || typeof part !== "object") return;

    if (part.functionCall) {
      // Préserve l'objet functionCall et son thoughtSignature verbatim
      assembledParts.push(structuredClone(part));
      return;
    }

    if (part.thought && typeof part.text === "string") {
      if (onThoughtDelta) onThoughtDelta(part.text);
      const last = assembledParts[assembledParts.length - 1];
      if (last && last.thought && typeof last.text === "string" && !part.thoughtSignature) {
        last.text += part.text;
      } else {
        assembledParts.push(structuredClone(part));
      }
      return;
    }

    if (typeof part.text === "string") {
      if (part.text && onTextDelta) onTextDelta(part.text);
      const last = assembledParts[assembledParts.length - 1];
      if (last && !last.thought && !last.functionCall && typeof last.text === "string") {
        last.text += part.text;
        if (part.thoughtSignature) last.thoughtSignature = part.thoughtSignature;
      } else {
        assembledParts.push(structuredClone(part));
      }
      return;
    }

    if (part.thoughtSignature) {
      const last = assembledParts[assembledParts.length - 1];
      if (last && !last.thoughtSignature) {
        last.thoughtSignature = part.thoughtSignature;
      } else {
        assembledParts.push(structuredClone(part));
      }
      return;
    }

    assembledParts.push(structuredClone(part));
  }

  function processSseFrame(frameText) {
    const dataLines = frameText
      .split(/\r?\n/)
      .filter((line) => line.startsWith("data:"))
      .map((line) => line.slice(5).trimStart());
    if (dataLines.length === 0) return;

    const jsonStr = dataLines.join("\n").trim();
    if (!jsonStr || jsonStr === "[DONE]") return;

    let chunk;
    try {
      chunk = JSON.parse(jsonStr);
    } catch {
      return;
    }
    if (chunk.usageMetadata) usageMetadata = chunk.usageMetadata;
    const cand = chunk.candidates?.[0];
    if (!cand) return;
    if (cand.finishReason) finishReason = cand.finishReason;
    const parts = cand.content?.parts || [];
    for (const p of parts) {
      mergeIncomingPart(p);
    }
  }

  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    buffer += decoder.decode(value, { stream: true });
    const frames = buffer.split(/\r?\n\r?\n/);
    buffer = frames.pop() || "";
    for (const frame of frames) {
      processSseFrame(frame);
    }
  }
  if (buffer.trim()) {
    processSseFrame(buffer);
  }

  const functionCalls = assembledParts.filter((p) => Boolean(p.functionCall));
  const text = assembledParts
    .filter((p) => !p.thought && typeof p.text === "string")
    .map((p) => p.text)
    .join("");

  return {
    parts: assembledParts,
    text,
    functionCalls,
    usageMetadata,
    finishReason,
  };
}
