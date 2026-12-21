/**
 * Worker entry for the pdf.js viewer (ADR 0020): the compat shim evaluates
 * before the worker module, on engines that predate the built-ins it
 * assumes. Bundled as a module worker (`worker.format: "es"` in
 * vite.config.js) — pdf.js has no `workerSrc` network fetch to make.
 */
import "./pdfjsCompat";
import "pdfjs-dist/legacy/build/pdf.worker.min.mjs";
