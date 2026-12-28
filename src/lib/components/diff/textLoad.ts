/**
 * `onLoadText` factory for DiffViewer hosts (EditorPane, CommitDetail,
 * OverviewFileDiff, PopoutDiff): loads full UTF-8 text per diff side for
 * rendered preview diffs (markdown and HTML).
 *
 * Mirrors `createImageLoader` in `imageLoad.ts`: hosts create the loader
 * through `$derived` so its identity only changes when the repo or sides
 * change. Enforces `MAX_RENDERED_DIFF_BYTES` before decoding.
 */
import { readBlob, readFile } from "$lib/ipc/client";
import type { DiffSide } from "$lib/ipc/types";
import {
  MAX_RENDERED_DIFF_BYTES,
  type LoadTextFn,
} from "$lib/components/diff/markdownPath";

const utf8Decoder = new TextDecoder("utf-8", { fatal: false });

export function createTextLoader(
  repoId: string,
  sides: { old: DiffSide; new: DiffSide },
): LoadTextFn {
  return async (path: string, old: boolean): Promise<string | null> => {
    const side = old ? sides.old : sides.new;
    const bytes =
      side === "worktree"
        ? await readFile(repoId, path)
        : await readBlob(repoId, side, path);
    if (bytes.length > MAX_RENDERED_DIFF_BYTES) {
      throw new Error("File is too large for rendered preview diff (> 512 KB).");
    }
    if (bytes.length === 0) return "";
    return utf8Decoder.decode(bytes);
  };
}
