/**
 * Markdown path detection, dependency-free so UI shells (FileWorkspace,
 * FileEditor) can import it without pulling the markdown-it preview chunk.
 * The list is the one every surface shares (ADR 0020: `$lib/preview/kind`).
 */

export { isMarkdownPath } from "$lib/preview/kind";
