/**
 * Side-relative image resolution for Markdown previews (ADR 0020): a
 * preview's `<img>` sources are repo-relative paths beside the Markdown
 * file, resolved through the host's loader (the shared preview source)
 * and swapped for blob URLs. Remote/absolute/data sources are left
 * exactly as authored. Pure path math + a DOM rewrite pass; callers own
 * revoking the returned cleanup.
 */

import { sniffImageMime } from "./kind";

const NON_RELATIVE = /^(?:[a-z][a-z0-9+.-]*:|\/\/|#)/i;

/**
 * Resolves an `<img src>` against the Markdown file's repo-relative
 * `basePath` to a normalized repo-relative path, or `null` when the
 * source is not a loadable relative image (absolute URL, `data:`,
 * fragment-only, or a path escaping the repo root). Query/fragment
 * suffixes are dropped (the bytes are what matters, not the cache key).
 */
export function resolveMarkdownImagePath(basePath: string, src: string): string | null {
  const trimmed = src.trim();
  if (trimmed === "" || NON_RELATIVE.test(trimmed)) return null;
  let decoded = trimmed;
  try {
    decoded = decodeURIComponent(trimmed);
  } catch {
    // Malformed escapes: use the raw text.
  }
  const clean = decoded.split(/[?#]/, 1)[0] ?? "";
  if (clean === "") return null;
  const slashPath = clean.replace(/\\/g, "/");
  const baseSlash = basePath.lastIndexOf("/");
  const baseDir = slashPath.startsWith("/")
    ? []
    : baseSlash === -1
      ? []
      : basePath.slice(0, baseSlash).split("/").filter(Boolean);
  const parts = [...baseDir];
  for (const part of slashPath.split("/")) {
    if (part === "" || part === ".") continue;
    if (part === "..") {
      if (parts.length === 0) return null; // escapes the repo root
      parts.pop();
    } else {
      parts.push(part);
    }
  }
  return parts.length > 0 ? parts.join("/") : null;
}

/**
 * Rewrites every resolvable `<img>` under `root` to a blob URL loaded
 * through `load` (which returns the image bytes or `null`). Images that
 * fail to load keep their authored `src`. Resolves to a cleanup that
 * revokes the created object URLs; a generation guard is the caller's
 * job (ignore the result when stale — revoking is still required).
 */
export async function rewriteMarkdownImages(
  root: ParentNode,
  basePath: string,
  load: (relPath: string) => Promise<Uint8Array<ArrayBuffer> | null>,
): Promise<() => void> {
  const urls: string[] = [];
  const imgs = root.querySelectorAll("img");
  await Promise.all(
    Array.from(imgs).map(async (img) => {
      const src = img.getAttribute("src");
      if (src === null) return;
      const rel = resolveMarkdownImagePath(basePath, src);
      if (rel === null) return;
      let bytes: Uint8Array<ArrayBuffer> | null;
      try {
        bytes = await load(rel);
      } catch {
        return;
      }
      if (bytes === null || bytes.length === 0) return;
      const url = URL.createObjectURL(new Blob([bytes], { type: sniffImageMime(bytes) }));
      urls.push(url);
      img.setAttribute("src", url);
    }),
  );
  return () => {
    for (const url of urls) URL.revokeObjectURL(url);
  };
}
