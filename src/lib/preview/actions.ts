/**
 * Preview actions (ADR 0020) shared by the fallback preview and the media
 * renderers: "Save a copy…" (native save dialog, then the loaded bytes
 * through `export_bytes`) and "Open with system app" (the desktop-local
 * handoff). Both are desktop-only; callers gate the second on the lane —
 * a paired Host's or a Device's files are not on this machine.
 */

import { exportBytes, pickSaveFile, repoFilesAreLocal } from "$lib/ipc/client";
import { describeError } from "$lib/errors";
import { isTauri } from "$lib/entry/dragdrop";
import { toast } from "$lib/toast";

/** "Save a copy…" needs the native save dialog: desktop app only. */
export function canSaveCopy(): boolean {
  return isTauri();
}

/**
 * Save dialog → write. `load` runs only after a destination is chosen, so
 * a cancelled dialog never reads the file. Resolves `false` on cancel or
 * failure (the failure is toasted here).
 */
export async function saveACopy(
  name: string,
  load: () => Promise<Uint8Array>,
): Promise<boolean> {
  const destination = await pickSaveFile("Save a copy", name, []);
  if (destination === null) return false;
  try {
    await exportBytes(destination, await load());
    toast(`Saved a copy of ${name}`, { kind: "success" });
    return true;
  } catch (err) {
    toast(`Save failed: ${describeError(err)}`, { kind: "error" });
    return false;
  }
}

/**
 * The "Open with system app" action for one diff side, or `null` when
 * the side is not this machine's worktree file: the side must BE the
 * worktree (a commit/index side's path on disk holds different bytes),
 * the repo's files must be local, and the workdir root must be known.
 * The one gate every desktop-local diff host shares.
 */
export function worktreeOpenAction(args: {
  root: string | null | undefined;
  repoId: string;
  path: string;
  isWorktreeSide: boolean;
}): (() => void) | null {
  if (!args.isWorktreeSide || !args.root || !repoFilesAreLocal(args.repoId)) return null;
  const absolute = `${args.root}/${args.path}`;
  return () => {
    void openWithSystemApp(absolute);
  };
}

/** Hands an absolute path on this machine to the OS default app. */
export async function openWithSystemApp(absolutePath: string): Promise<void> {
  if (!isTauri()) return;
  try {
    const { openPath } = await import("@tauri-apps/plugin-opener");
    await openPath(absolutePath);
  } catch (err) {
    toast(`Open failed: ${describeError(err)}`, { kind: "error" });
  }
}
