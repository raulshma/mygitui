/**
 * Path-detection helpers, dependency-free so UI shells (FileWorkspace,
 * FileEditor) can import them without pulling any preview chunk. The
 * lists are the ones every surface shares (ADR 0020: `$lib/preview/kind`).
 */

export { isHtmlPath, isMarkdownPath } from "$lib/preview/kind";
