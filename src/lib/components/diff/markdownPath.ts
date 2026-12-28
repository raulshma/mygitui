/**
 * Markdown-path detection and the text-loader contract for DiffViewer.
 * The extension list is the one shared list (ADR 0020:
 * `$lib/preview/kind` — `md`, `markdown`, `mdown`, `mkd`, `mdx`),
 * re-exported here so DiffViewer/DiffRow keep their import path and
 * never pull the markdown bundle into the main chunk.
 */

export {
  isMarkdownPath,
  isHtmlPath,
  MAX_MARKDOWN_DIFF_BYTES,
  MAX_RENDERED_DIFF_BYTES,
} from "$lib/preview/kind";

/**
 * Text resolver for markdown preview diff. `old` selects the pre-image
 * (`old_path` when renamed). Resolve to `null` when the side does not exist
 * (e.g. added/deleted file). Rejections signal a load/size failure.
 */
export type LoadTextFn = (path: string, old: boolean) => Promise<string | null>;

/**
 * Byte loader for side-relative Markdown images (ADR 0020): resolves a
 * repo-relative image path on one diff side to its bytes (`null` when
 * the side has no such image). DiffViewer synthesizes it from the
 * preview sources when the host passes none.
 */
export type LoadImageBytesFn = (
  path: string,
  old: boolean,
) => Promise<Uint8Array<ArrayBuffer> | null>;
