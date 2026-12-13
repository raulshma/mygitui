/**
 * Cross-surface editor buffer registry (ADR 0011 Q27): a dirty
 * CodeMirror buffer captured on one surface (the repo workspace or
 * Machine files) seeds the other surface's editor for the same file
 * instead of silently discarding unsaved edits. Keyed by
 * `<machineKey>\n<absolute path>` with separators canonicalized to
 * `/` so Windows-style and POSIX-style spellings of the same path
 * collide correctly. Entries carry the mtime anchor they were
 * captured against — a buffer only seeds when the file's mtime
 * still matches, so a stale dirty buffer never masks an on-disk
 * change (the editor's mtime guard remains the save-time authority).
 */

export interface EditorBufferEntry {
  doc: string;
  dirty: boolean;
  scrollTop: number;
  /** File mtime (epoch ms) the buffer was captured against. */
  mtimeMs: number;
}

const registry = new Map<string, EditorBufferEntry>();

/** Canonical cross-surface key for one Machine file. */
export function editorBufferKey(machineKeyValue: string, absolutePath: string): string {
  return `${machineKeyValue}\n${absolutePath.replace(/\\/g, "/")}`;
}

/** Snapshot copy of a registered buffer (undefined when none). */
export function getEditorBuffer(key: string): EditorBufferEntry | undefined {
  const entry = registry.get(key);
  return entry ? { ...entry } : undefined;
}

/** Records/updates a buffer snapshot. */
export function setEditorBuffer(key: string, entry: EditorBufferEntry): void {
  registry.set(key, { ...entry });
}

/** Drops a buffer entirely (file closed everywhere / reloaded). */
export function deleteEditorBuffer(key: string): void {
  registry.delete(key);
}

/** Test helper: clears the whole registry. */
export function clearEditorBuffersForTests(): void {
  registry.clear();
}
