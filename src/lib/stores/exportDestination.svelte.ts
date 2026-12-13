/**
 * Promise-based Host destination requests (ADR 0009 Phase 3
 * follow-up): archive/bundle exports, worktree-add destinations and
 * copy-to-machine folders from a paired-Host tab must land on the
 * Host, so they are picked in-app over `host.listDir` instead of via
 * the Client-local native dialog (whose path the daemon would
 * interpret on the Host). The single mounted
 * `ExportDestinationDialog` (App-level, like the context menu)
 * settles the pending request; one request at a time (a second
 * caller gets `null` immediately — destination surfaces are
 * user-gesture driven and never overlap in practice).
 */

/**
 * How the Host path picker's suffix row behaves:
 * - `"file-name"` — ONE segment (a plain file name; export files).
 * - `"folder-path"` — a multi-segment relative folder path whose
 *   intermediate folders are created at use time (clone, worktree).
 * - `"existing-folder"` — no suffix: the picked directory itself is
 *   the destination, and it must already exist (copy-to-machine).
 */
export type HostDestinationSuffixMode =
  | "file-name"
  | "folder-path"
  | "existing-folder";

export interface HostExportRequest {
  hostId: string;
  label: string;
  /**
   * Full suggested destination on the Host. File/folder modes list
   * its parent first; existing-folder mode opens inside it.
   */
  suggestedPath: string;
  title: string;
  /** Picker suffix mode; defaults to `"file-name"` in the dialog. */
  suffixMode?: HostDestinationSuffixMode;
}

export class ExportDestinationStore {
  /** The pending request, or `null` when no picker is showing. */
  request: HostExportRequest | null = $state(null);

  #resolve: ((path: string | null) => void) | null = null;

  /** Asks the user to pick a destination file path on a Host. */
  pick(request: HostExportRequest): Promise<string | null> {
    if (this.#resolve !== null) return Promise.resolve(null);
    return new Promise((resolve) => {
      this.#resolve = resolve;
      this.request = request;
    });
  }

  /** Settles the pending request (dialog confirm/cancel). */
  settle(path: string | null): void {
    const resolve = this.#resolve;
    this.#resolve = null;
    this.request = null;
    resolve?.(path);
  }
}

/** The application-wide export-destination picker state. */
export const exportDestination = new ExportDestinationStore();
