let pdfjsPromise = null;

async function ensurePdfJs() {
  if (pdfjsPromise) return pdfjsPromise;
  pdfjsPromise = import("./vendor/pdfjs/pdf.min.mjs").then((lib) => {
    lib.GlobalWorkerOptions.workerSrc = "./vendor/pdfjs/pdf.worker.min.mjs";
    return lib;
  });
  return pdfjsPromise;
}

export function createPdfPreviewController({ getPdfBytesForNote, onDownloadFull }) {
  const modal = document.getElementById("pdfPreviewModal");
  const titleEl = document.getElementById("pdfModalTitle");
  const pageLabel = document.getElementById("pdfModalPageLabel");
  const prevBtn = document.getElementById("pdfModalPrevBtn");
  const nextBtn = document.getElementById("pdfModalNextBtn");
  const zoomOutBtn = document.getElementById("pdfModalZoomOutBtn");
  const zoomInBtn = document.getElementById("pdfModalZoomInBtn");
  const downloadBtn = document.getElementById("pdfModalDownloadBtn");
  const closeBtn = document.getElementById("pdfModalCloseBtn");
  const statusEl = document.getElementById("pdfModalStatus");
  const canvas = document.getElementById("pdfModalCanvas");
  const ctx = canvas.getContext("2d");

  let currentNote = null;
  let pdfDoc = null;
  let currentPage = 1;
  let scale = 1.25;
  let renderTask = null;

  async function renderCurrentPage() {
    if (!pdfDoc) return;
    currentPage = Math.max(1, Math.min(pdfDoc.numPages, currentPage));
    pageLabel.textContent = `Page ${currentPage} / ${pdfDoc.numPages}`;
    prevBtn.disabled = currentPage <= 1;
    nextBtn.disabled = currentPage >= pdfDoc.numPages;

    if (renderTask) {
      try {
        renderTask.cancel();
      } catch {
        // Ignoré
      }
    }

    const page = await pdfDoc.getPage(currentPage);
    const dpr = Math.min(window.devicePixelRatio || 1, 2.5);
    const viewport = page.getViewport({ scale });
    canvas.width = Math.floor(viewport.width * dpr);
    canvas.height = Math.floor(viewport.height * dpr);
    canvas.style.width = `${Math.floor(viewport.width)}px`;
    canvas.style.height = `${Math.floor(viewport.height)}px`;

    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    renderTask = page.render({ canvasContext: ctx, viewport });
    await renderTask.promise.catch(() => {});
  }

  async function openCitation({ note, targetPage = 1 }) {
    currentNote = note;
    pdfDoc = null;
    currentPage = Math.max(1, Number(targetPage) || 1);
    scale = window.innerWidth < 640 ? 1.0 : 1.35;

    titleEl.textContent = `${note.title} — p. ${currentPage}`;
    pageLabel.textContent = `Page ${currentPage}`;
    statusEl.textContent = "Chargement de l'aperçu PDF…";
    statusEl.classList.remove("hidden");
    canvas.classList.add("hidden");
    modal.classList.remove("hidden");

    try {
      const [pdfjsLib, pdfBytes] = await Promise.all([
        ensurePdfJs(),
        getPdfBytesForNote(note, (txt) => {
          statusEl.textContent = txt;
        }),
      ]);

      const loadingTask = pdfjsLib.getDocument({ data: pdfBytes });
      pdfDoc = await loadingTask.promise;
      statusEl.classList.add("hidden");
      canvas.classList.remove("hidden");
      await renderCurrentPage();
    } catch (err) {
      statusEl.textContent = `Impossible d'ouvrir l'aperçu : ${err.message}`;
    }
  }

  function closeModal() {
    modal.classList.add("hidden");
    if (pdfDoc) {
      try {
        pdfDoc.destroy();
      } catch {
        // Ignoré
      }
      pdfDoc = null;
    }
  }

  prevBtn.addEventListener("click", () => {
    if (currentPage > 1) {
      currentPage -= 1;
      renderCurrentPage();
    }
  });
  nextBtn.addEventListener("click", () => {
    if (pdfDoc && currentPage < pdfDoc.numPages) {
      currentPage += 1;
      renderCurrentPage();
    }
  });
  zoomOutBtn.addEventListener("click", () => {
    scale = Math.max(0.6, Number((scale - 0.2).toFixed(2)));
    renderCurrentPage();
  });
  zoomInBtn.addEventListener("click", () => {
    scale = Math.min(3.0, Number((scale + 0.25).toFixed(2)));
    renderCurrentPage();
  });
  downloadBtn.addEventListener("click", () => {
    if (currentNote && onDownloadFull) onDownloadFull(currentNote);
  });
  closeBtn.addEventListener("click", closeModal);
  modal.addEventListener("click", (ev) => {
    if (ev.target === modal) closeModal();
  });

  return { openCitation, closeModal };
}
