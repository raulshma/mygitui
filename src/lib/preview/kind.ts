/**
 * Shared File-kind model (ADR 0020): the caps, the kind predicates and the
 * kind → renderer decision every preview surface uses. Its only value
 * import is `./text` (itself dependency-free), so UI shells can take it
 * without pulling in the IPC client.
 *
 * A kind is always the backend classifier's verdict — nothing here reads a
 * file name to decide what a file *is*. The one extension list is
 * Markdown's: the hint a diff header shows before the verdict lands, and
 * the list every surface used to keep its own copy of.
 */

import type { FileKind } from "$lib/ipc/types";
import { isUtf16Mime } from "./text";

/** One preview cap across every lane (backend `filekind::PREVIEW_MAX_BYTES`). */
export const PREVIEW_MAX_BYTES = 32 * 1024 * 1024;

/** Largest file the text editor opens; bigger text gets the fallback preview. */
export const EDITOR_MAX_BYTES = 20 * 1024 * 1024;

/** Hex fallback page: the first page and every "Load more" step. */
export const HEX_PAGE_BYTES = 16 * 1024;

/** Both sides of a diff are compared as hex only up to this size. */
export const HEX_COMPARE_MAX_BYTES = 64 * 1024;

/** Most hex the fallback preview ever lays out ("Load more" stops here;
 * save-a-copy and the external open cover the rest). */
export const HEX_MAX_LOADED_BYTES = 1024 * 1024;

/** Chunk whole-file reads are assembled from on the Host-daemon lane
 * (backend `READ_RANGE_MAX_BYTES`). */
export const RANGE_CHUNK_BYTES = 4 * 1024 * 1024;

/** Rendered preview diff cap, shared by Markdown and HTML (rendered diffs
 * of larger files are refused). `MAX_MARKDOWN_DIFF_BYTES` is the historical
 * name, kept as an alias for existing readers. */
export const MAX_RENDERED_DIFF_BYTES = 512 * 1024;
/** @deprecated Use {@link MAX_RENDERED_DIFF_BYTES} (the cap is no longer Markdown-only). */
export const MAX_MARKDOWN_DIFF_BYTES = MAX_RENDERED_DIFF_BYTES;

const MARKDOWN_EXTENSIONS: ReadonlySet<string> = new Set([
  "md",
  "markdown",
  "mdown",
  "mkd",
  "mdx",
]);

const HTML_EXTENSIONS: ReadonlySet<string> = new Set(["html", "htm", "xhtml"]);

/** Lower-cased extension of `path` (`""` when it has none — a dotfile
 * named `.md` has none, like `Path::extension`). */
export function extensionOf(path: string): string {
  const base = path.slice(Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\")) + 1);
  const dot = base.lastIndexOf(".");
  return dot <= 0 ? "" : base.slice(dot + 1).toLowerCase();
}

/** The provisional Markdown hint (the classifier's `markdown` kind rules). */
export function isMarkdownPath(path: string): boolean {
  return MARKDOWN_EXTENSIONS.has(extensionOf(path));
}

/**
 * The rendered-HTML affordance (`html`/`htm`/`xhtml`): the backend
 * classifies these as kind `text`, but like Markdown's list this
 * extension-based predicate gates the *option* to render the file (the
 * sandboxed-iframe preview and rendered diff), not what the file is.
 */
export function isHtmlPath(path: string): boolean {
  return HTML_EXTENSIONS.has(extensionOf(path));
}

export function baseName(path: string): string {
  return path.slice(Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\")) + 1);
}

const KNOWN_KINDS: ReadonlySet<string> = new Set([
  "text",
  "markdown",
  "image",
  "svg",
  "pdf",
  "audio",
  "video",
  "font",
  "archive",
  "symlink",
  "binary",
  // `other` is what an unknown kind normalizes to; listed so a payload
  // that already says `other` passes through unchanged.
  "other",
]);

/** A kind this build knows; anything else (a newer peer's kind) is `other`. */
export function normalizeKind(kind: string | null | undefined): FileKind {
  return kind !== null && kind !== undefined && KNOWN_KINDS.has(kind)
    ? (kind as FileKind)
    : "other";
}

/** Kinds with a rich renderer beyond the text editor. */
export function isMediaKind(kind: FileKind): boolean {
  return (
    kind === "image" ||
    kind === "svg" ||
    kind === "pdf" ||
    kind === "audio" ||
    kind === "video" ||
    kind === "font"
  );
}

export function isTextKind(kind: FileKind): boolean {
  return kind === "text" || kind === "markdown";
}

/**
 * Editable text (ADR 0020): a text/Markdown kind in UTF-8 up to the
 * editor limit. UTF-16 BOM text decodes read-only; above the limit the
 * Fallback preview takes over. The one predicate every edit-vs-preview
 * gate shares (File workspace, Machine files).
 */
export function isEditableText(info: {
  kind: FileKind;
  mime: string;
  size: number | null;
}): boolean {
  return (
    isTextKind(info.kind) &&
    !isUtf16Mime(info.mime) &&
    (info.size === null || info.size <= EDITOR_MAX_BYTES)
  );
}

const KIND_LABELS: Record<FileKind, string> = {
  text: "Text",
  markdown: "Markdown",
  image: "Image",
  svg: "SVG",
  pdf: "PDF",
  audio: "Audio",
  video: "Video",
  font: "Font",
  archive: "Archive",
  symlink: "Symbolic link",
  binary: "Binary",
  other: "Unknown",
};

/** Display name of a kind (metadata cards). */
export function kindLabel(kind: FileKind): string {
  return KIND_LABELS[kind];
}

export type Renderer =
  | "editor"
  | "image"
  | "svg"
  | "pdf"
  | "audio"
  | "video"
  | "font"
  | "symlink"
  | "fallback";

export type FallbackReason =
  /** Larger than the preview cap: metadata and (where the lane pages) hex. */
  | "over-cap"
  /** Editable text above the editor limit. */
  | "editor-limit"
  /** A kind without a renderer (archive, binary, other). */
  | "no-renderer";

export interface RendererChoice {
  renderer: Renderer;
  /** Set only for the fallback preview. */
  reason?: FallbackReason;
}

/**
 * Which renderer previews one side's content. Size is decided before the
 * kind: over the cap nothing is rendered whole whatever it is (the
 * classifier itself only trusts the name there).
 */
export function chooseRenderer(info: { kind: FileKind; size: number | null }): RendererChoice {
  if (info.kind === "symlink") return { renderer: "symlink" };
  if (info.size !== null && info.size > PREVIEW_MAX_BYTES) {
    return { renderer: "fallback", reason: "over-cap" };
  }
  switch (info.kind) {
    case "text":
    case "markdown":
      if (info.size !== null && info.size > EDITOR_MAX_BYTES) {
        return { renderer: "fallback", reason: "editor-limit" };
      }
      return { renderer: "editor" };
    case "image":
    case "svg":
    case "pdf":
    case "audio":
    case "video":
    case "font":
      return { renderer: info.kind };
    default:
      return { renderer: "fallback", reason: "no-renderer" };
  }
}

/** `1.5 KiB`-style size for metadata cards and over-cap messages. */
export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "—";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"] as const;
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  if (unit === 0) return `${Math.round(value)} B`;
  const text = value >= 100 ? String(Math.round(value)) : value.toFixed(1).replace(/\.0$/, "");
  return `${text} ${units[unit]}`;
}

/**
 * MIME type sniffed from an image's leading bytes (blob typing for
 * `<img>` sources): the content decides, never the file name extension.
 * SVG is the text case — an XML prolog/comment/doctype may precede the
 * root element. `application/octet-stream` when nothing matches.
 */
export function sniffImageMime(bytes: Uint8Array): string {
  const starts = (signature: readonly number[], offset = 0): boolean =>
    bytes.length >= offset + signature.length &&
    signature.every((byte, i) => bytes[offset + i] === byte);
  if (starts([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])) return "image/png";
  if (bytes.length >= 3 && bytes[0] === 0xff && bytes[1] === 0xd8 && bytes[2] === 0xff) {
    return "image/jpeg";
  }
  if (starts([0x47, 0x49, 0x46, 0x38])) return "image/gif"; // GIF8
  if (starts([0x52, 0x49, 0x46, 0x46]) && starts([0x57, 0x45, 0x42, 0x50], 8)) return "image/webp";
  if (starts([0x42, 0x4d])) return "image/bmp"; // BM
  if (starts([0x00, 0x00, 0x01, 0x00])) return "image/x-icon";
  if (starts([0x66, 0x74, 0x79, 0x70], 4)) {
    // ISO-BMFF brand (`ftyp` at 4): AVIF/HEIF family.
    const brand = String.fromCharCode(...bytes.slice(8, 12));
    if (brand === "avif" || brand === "avis") return "image/avif";
  }
  // SVG: skip a UTF-8 BOM, whitespace, an XML prolog, comments and a
  // doctype, then require the `<svg` root (allowing the tag's delimiter).
  let text = new TextDecoder("utf-8").decode(bytes.slice(0, 1024));
  text = text.replace(/^\uFEFF/, "").trimStart();
  for (;;) {
    if (text.startsWith("<?")) {
      const end = text.indexOf("?>");
      if (end === -1) break;
      text = text.slice(end + 2).trimStart();
    } else if (text.startsWith("<!--")) {
      const end = text.indexOf("-->");
      if (end === -1) break;
      text = text.slice(end + 3).trimStart();
    } else if (/^<!doctype[\s>]/i.test(text)) {
      const end = text.indexOf(">");
      if (end === -1) break;
      text = text.slice(end + 1).trimStart();
    } else break;
  }
  if (/^<svg(?=[\s/>])/i.test(text)) return "image/svg+xml";
  return "application/octet-stream";
}
