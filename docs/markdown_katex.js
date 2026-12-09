import { marked } from "./vendor/marked/marked.esm.js";

function escapeHtmlAttr(str) {
  return String(str)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function escapeRawHtmlTags(src) {
  return String(src)
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;");
}

/**
 * Rend un texte Markdown contenant du LaTeX ($$...$$, $...$, \[...\], \(...\))
 * et des citations [[cite:drive_id:page|Label]] de façon sécurisée (sans injection HTML).
 */
export function renderMarkdownWithKatex(rawMarkdown, katexOverride = null) {
  const text = String(rawMarkdown || "");
  if (!text) return "";

  const katexLib =
    katexOverride || (typeof window !== "undefined" ? window.katex : null);

  const mathTokens = [];
  const citeTokens = [];

  // 1. Extraire d'abord les citations [[cite:driveId:page|Label]]
  let protectedStr = text.replace(
    /\[\[cite:([^:\]\s]+):(\d+)\|([^\]]+)\]\]/g,
    (_m, driveId, pageNum, label) => {
      const idx = citeTokens.length;
      citeTokens.push({
        driveId: escapeHtmlAttr(driveId),
        page: Number(pageNum) || 1,
        label: escapeHtmlAttr(label.trim()),
      });
      return `@@CITE_TOKEN_${idx}@@`;
    }
  );

  // 2. Protéger les blocs mathématiques contre marked et l'échappement HTML
  //    Display math: $$...$$ ou \[...\]
  protectedStr = protectedStr.replace(/\$\$([\s\S]+?)\$\$/g, (_m, expr) => {
    const idx = mathTokens.length;
    mathTokens.push({ expr, displayMode: true });
    return `@@MATH_TOKEN_${idx}@@`;
  });
  protectedStr = protectedStr.replace(/\\\[([\s\S]+?)\\\]/g, (_m, expr) => {
    const idx = mathTokens.length;
    mathTokens.push({ expr, displayMode: true });
    return `@@MATH_TOKEN_${idx}@@`;
  });

  //    Inline math: \(...\) ou $...$ (sans $ échappé ni montants isolés)
  protectedStr = protectedStr.replace(/\\\(([\s\S]+?)\\\)/g, (_m, expr) => {
    const idx = mathTokens.length;
    mathTokens.push({ expr, displayMode: false });
    return `@@MATH_TOKEN_${idx}@@`;
  });
  protectedStr = protectedStr.replace(
    /(?<!\\)\$(?!\s)([^\n$]+?)(?<!\s|\\)\$/g,
    (_m, expr) => {
      const idx = mathTokens.length;
      mathTokens.push({ expr, displayMode: false });
      return `@@MATH_TOKEN_${idx}@@`;
    }
  );

  // 3. Neutraliser les balises HTML brutes hors code blocks avant marked
  const safeMd = escapeRawHtmlTags(protectedStr);
  let html = marked.parse(safeMd, {
    breaks: true,
    gfm: true,
  });

  // 4. Réinjecter les formules rendues via KaTeX
  html = html.replace(/@@MATH_TOKEN_(\d+)@@/g, (_m, idxStr) => {
    const tok = mathTokens[Number(idxStr)];
    if (!tok) return "";
    if (katexLib && typeof katexLib.renderToString === "function") {
      try {
        return katexLib.renderToString(tok.expr.trim(), {
          displayMode: tok.displayMode,
          throwOnError: false,
          strict: false,
        });
      } catch {
        // Fallback texte propre
      }
    }
    return `<code class="math-fallback">${escapeHtmlAttr(tok.expr.trim())}</code>`;
  });

  // 5. Réinjecter les citations cliquables
  html = html.replace(/@@CITE_TOKEN_(\d+)@@/g, (_m, idxStr) => {
    const c = citeTokens[Number(idxStr)];
    if (!c) return "";
    return `<button type="button" class="cite-pill" data-drive-id="${c.driveId}" data-page="${c.page}">${c.label}</button>`;
  });

  return html;
}
