/**
 * Type declarations for the pdf.js *legacy* build subpaths (ADR 0020). The
 * package types only its unminified entry (`legacy/build/pdf.d.mts`,
 * which re-exports `pdfjs-dist`); the viewer imports the minified files.
 */
declare module "pdfjs-dist/legacy/build/pdf.min.mjs" {
  export * from "pdfjs-dist";
}

declare module "pdfjs-dist/legacy/build/pdf.worker.min.mjs";
