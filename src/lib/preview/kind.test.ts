/**
 * Unit tests for the shared File-kind model (preview/kind.ts, ADR 0020):
 * renderer selection by kind + size, kind normalization, and the one
 * unified Markdown extension list.
 */

import { describe, expect, it } from "vitest";
import {
  EDITOR_MAX_BYTES,
  MAX_MARKDOWN_DIFF_BYTES,
  MAX_RENDERED_DIFF_BYTES,
  PREVIEW_MAX_BYTES,
  chooseRenderer,
  extensionOf,
  formatBytes,
  isEditableText,
  isHtmlPath,
  isMarkdownPath,
  normalizeKind,
  sniffImageMime,
} from "./kind";

describe("chooseRenderer", () => {
  it("sends symlinks to their card whatever the size", () => {
    expect(chooseRenderer({ kind: "symlink", size: 5 }).renderer).toBe("symlink");
    expect(chooseRenderer({ kind: "symlink", size: PREVIEW_MAX_BYTES + 1 }).renderer).toBe(
      "symlink",
    );
  });

  it("sends over-cap content to the fallback before kind dispatch", () => {
    const choice = chooseRenderer({ kind: "pdf", size: PREVIEW_MAX_BYTES + 1 });
    expect(choice).toEqual({ renderer: "fallback", reason: "over-cap" });
  });

  it("sends text over the editor limit to the fallback, at it to the editor", () => {
    expect(chooseRenderer({ kind: "text", size: EDITOR_MAX_BYTES + 1 })).toEqual({
      renderer: "fallback",
      reason: "editor-limit",
    });
    expect(chooseRenderer({ kind: "markdown", size: EDITOR_MAX_BYTES }).renderer).toBe(
      "editor",
    );
    // Unknown size never trips a cap.
    expect(chooseRenderer({ kind: "text", size: null }).renderer).toBe("editor");
  });

  it("maps each media kind to its renderer", () => {
    for (const kind of ["image", "svg", "pdf", "audio", "video", "font"] as const) {
      expect(chooseRenderer({ kind, size: 10 }).renderer).toBe(kind);
    }
  });

  it("sends renderer-less kinds to the fallback", () => {
    for (const kind of ["archive", "binary", "other"] as const) {
      expect(chooseRenderer({ kind, size: 10 })).toEqual({
        renderer: "fallback",
        reason: "no-renderer",
      });
    }
  });
});

describe("normalizeKind", () => {
  it("passes known kinds through and folds unknown ones to other", () => {
    expect(normalizeKind("pdf")).toBe("pdf");
    expect(normalizeKind("other")).toBe("other");
    expect(normalizeKind("heic")).toBe("other");
    expect(normalizeKind(null)).toBe("other");
    expect(normalizeKind(undefined)).toBe("other");
  });
});

describe("isMarkdownPath (the one shared list)", () => {
  it("accepts md/markdown/mdown/mkd/mdx case-insensitively", () => {
    for (const p of ["a.md", "a.markdown", "a.mdown", "a.mkd", "a.mdx", "docs/B.MD"]) {
      expect(isMarkdownPath(p), p).toBe(true);
    }
    for (const p of ["a.txt", "a.mdx.txt", "md", ".md", "a.markdownx"]) {
      expect(isMarkdownPath(p), p).toBe(false);
    }
  });

  it("reads extensions like Path::extension", () => {
    expect(extensionOf("a/b.TXT")).toBe("txt");
    expect(extensionOf("a/.hidden")).toBe("");
    expect(extensionOf("noext")).toBe("");
    expect(extensionOf("dir.with.dots/file")).toBe("");
  });
});

describe("isHtmlPath (the rendered-HTML affordance list)", () => {
  it("accepts html/htm/xhtml case-insensitively", () => {
    for (const p of ["a.html", "a.htm", "a.xhtml", "docs/B.HTML"]) {
      expect(isHtmlPath(p), p).toBe(true);
    }
    for (const p of ["a.txt", "a.html.txt", "html", ".html", "a.htmlx"]) {
      expect(isHtmlPath(p), p).toBe(false);
    }
  });

  it("shares one rendered-diff cap with markdown (alias intact)", () => {
    expect(MAX_MARKDOWN_DIFF_BYTES).toBe(MAX_RENDERED_DIFF_BYTES);
    expect(MAX_RENDERED_DIFF_BYTES).toBe(512 * 1024);
  });
});

describe("isEditableText (the one edit-vs-preview predicate)", () => {
  it("accepts UTF-8 text/markdown up to the editor limit", () => {
    expect(isEditableText({ kind: "text", mime: "text/plain", size: 10 })).toBe(true);
    expect(isEditableText({ kind: "markdown", mime: "text/markdown", size: null })).toBe(true);
    expect(isEditableText({ kind: "text", mime: "text/plain", size: EDITOR_MAX_BYTES })).toBe(true);
  });

  it("refuses UTF-16, over-limit, and non-text kinds", () => {
    expect(
      isEditableText({ kind: "text", mime: "text/plain;charset=utf-16le", size: 10 }),
    ).toBe(false);
    expect(isEditableText({ kind: "text", mime: "text/plain", size: EDITOR_MAX_BYTES + 1 })).toBe(
      false,
    );
    expect(isEditableText({ kind: "image", mime: "image/png", size: 10 })).toBe(false);
    expect(isEditableText({ kind: "binary", mime: "application/octet-stream", size: 10 })).toBe(
      false,
    );
  });
});

describe("formatBytes (the shared size formatter)", () => {
  it("scales, trims, and guards non-finite input", () => {
    expect(formatBytes(512)).toBe("512 B");
    expect(formatBytes(1536)).toBe("1.5 KiB");
    expect(formatBytes(1024)).toBe("1 KiB");
    expect(formatBytes(9 * 1024 ** 3)).toBe("9 GiB");
    expect(formatBytes(2 * 1024 ** 4)).toBe("2 TiB");
    expect(formatBytes(-1)).toBe("—");
    expect(formatBytes(Number.NaN)).toBe("—");
  });
});

describe("sniffImageMime (content, never the name)", () => {
  const bytes = (text: string) => new TextEncoder().encode(text);

  it("sniffs raster magic", () => {
    expect(sniffImageMime(Uint8Array.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]))).toBe(
      "image/png",
    );
    expect(sniffImageMime(Uint8Array.from([0xff, 0xd8, 0xff, 0xe0]))).toBe("image/jpeg");
    expect(sniffImageMime(bytes("GIF89a"))).toBe("image/gif");
    expect(sniffImageMime(Uint8Array.from([...bytes("RIFF"), 0, 0, 0, 0, ...bytes("WEBP")]))).toBe(
      "image/webp",
    );
    expect(sniffImageMime(bytes("BMxxxx"))).toBe("image/bmp");
  });

  it("sniffs SVG past BOM, prolog, comments, and doctype", () => {
    expect(sniffImageMime(bytes('<svg xmlns="http://www.w3.org/2000/svg"/>'))).toBe("image/svg+xml");
    expect(sniffImageMime(bytes('<?xml version="1.0"?>\n<svg/>'))).toBe("image/svg+xml");
    expect(sniffImageMime(bytes("<!-- c --><svg>"))).toBe("image/svg+xml");
    expect(sniffImageMime(bytes("<!DOCTYPE svg>\n<svg/>"))).toBe("image/svg+xml");
    expect(sniffImageMime(bytes("\uFEFF<svg/>"))).toBe("image/svg+xml");
    expect(sniffImageMime(bytes("<html><svg/></html>"))).toBe("application/octet-stream");
  });

  it("falls back to octet-stream for anything else", () => {
    expect(sniffImageMime(bytes("just text"))).toBe("application/octet-stream");
    expect(sniffImageMime(new Uint8Array())).toBe("application/octet-stream");
  });
});
