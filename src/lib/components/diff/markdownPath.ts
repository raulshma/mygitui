/**
 * Lightweight markdown-path detection and text-loader contract for DiffViewer.
 * Kept free of markdown-it / DOMPurify so DiffViewer and DiffRow never pull
 * the markdown bundle into the main chunk.
 */

const MARKDOWN_EXT_RE = /\.(md|mdx|markdown)$/i;

/** Maximum byte size for markdown preview diff (512 KB). */
export const MAX_MARKDOWN_DIFF_BYTES = 512 * 1024;

/** True when `path` is a markdown file eligible for preview diff. */
export function isMarkdownPath(path: string): boolean {
  return MARKDOWN_EXT_RE.test(path);
}

/**
 * Text resolver for markdown preview diff. `old` selects the pre-image
 * (`old_path` when renamed). Resolve to `null` when the side does not exist
 * (e.g. added/deleted file). Rejections signal a load/size failure.
 */
export type LoadTextFn = (path: string, old: boolean) => Promise<string | null>;
