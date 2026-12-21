/**
 * Lazy loader for the bundled pdf.js viewer (ADR 0020). The pdf.js modules
 * are the *legacy* build — transpiled and polyfilled for older webviews —
 * imported on first use only, so no surface pays for them before a PDF is
 * opened. The worker is a module worker built from `pdfjsWorkerEntry.ts`
 * (compat shim + worker), handed to pdf.js as `workerPort`.
 *
 * Security posture: pdf.js 6 contains no `eval`/`new Function` path at all,
 * and this viewer never mounts an annotation layer, so embedded document
 * scripting has nothing to run in. The document arrives as bytes — there
 * is no URL for pdf.js to fetch, and no `cMapUrl`/`standardFontDataUrl`/
 * `wasmUrl` is configured (those data packs are not bundled; see the
 * ADR's recorded limitations).
 */

export type PdfjsModule = typeof import("pdfjs-dist");

let pending: Promise<PdfjsModule> | null = null;

/** Resolves the pdf.js API with its worker ready; a failed load is retried on the next call. */
export function loadPdfjs(): Promise<PdfjsModule> {
  pending ??= (async (): Promise<PdfjsModule> => {
    await import("./pdfjsCompat");
    const pdfjs = (await import(
      "pdfjs-dist/legacy/build/pdf.min.mjs"
    )) as unknown as PdfjsModule;
    const PdfWorker = (await import("./pdfjsWorkerEntry?worker")).default;
    pdfjs.GlobalWorkerOptions.workerPort = new PdfWorker();
    return pdfjs;
  })().catch((err: unknown) => {
    pending = null;
    throw err;
  });
  return pending;
}
