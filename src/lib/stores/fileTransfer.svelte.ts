/**
 * File clipboard + streaming file-transfer store (Svelte 5 runes).
 *
 * Coordinates:
 *  - In-app file/directory copy & paste (within a repo and across open local
 *    or remote tabs) alongside the native OS file clipboard (`clipboardReadFiles`
 *    / `clipboardWriteFiles`) so copying in Finder/Explorer/Nautilus and pasting
 *    into any local or remote repo works seamlessly, and copying from a local
 *    repo can be pasted directly into the OS file manager.
 *  - Live per-repo transfer progress (`file-transfer-progress` events) with
 *    bytes transferred, total bytes, file counts, completion percentage (`%`),
 *    and cooperative cancellation (`cancelFileTransfer`).
 */

import {
  cancelFileTransfer,
  clipboardReadFiles,
  clipboardWriteFiles,
} from "$lib/ipc/client";
import { onFileTransferProgress } from "$lib/events/repoEvents";
import type {
  FileTransferDirection,
  FileTransferProgress,
} from "$lib/ipc/types";

export interface CopiedRepoEntry {
  path: string;
  name: string;
  kind: "file" | "dir" | "symlink";
}

export interface FileClipboardState {
  sourceRepoId: string;
  sourceRoot: string;
  isRemote: boolean;
  entries: CopiedRepoEntry[];
  /** Signature of OS clipboard paths at copy time to detect newer OS copies. */
  osSignature: string;
}

export type ResolvedPasteSource =
  | { kind: "os"; paths: string[] }
  | { kind: "repo"; clipboard: FileClipboardState };

export interface ActiveFileTransfer extends FileTransferProgress {
  cancelling?: boolean;
}

/** Extracts the base filename/folder name from a POSIX or Windows path. */
export function basenameOf(path: string): string {
  const trimmed = path.replace(/[\\/]+$/, "");
  const idx = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  return idx === -1 ? trimmed : trimmed.slice(idx + 1);
}

/** Formats a byte size concisely for progress subtitles (`12.4 MB`, `1.2 GB`). */
export function formatTransferBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) {
    return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  }
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

/** Formats percentage as a rounded integer label (`0%`..`100%`). */
export function formatTransferPercent(pct: number | null): string {
  if (pct === null || Number.isNaN(pct)) return "";
  return `${Math.round(Math.max(0, Math.min(100, pct)))}%`;
}

function signatureOf(paths: string[]): string {
  return paths.join("\0");
}

function joinLocalPath(root: string, rel: string): string {
  const cleanRoot = root.replace(/[\\/]+$/, "");
  const cleanRel = rel.replace(/^\/+/, "");
  if (cleanRoot.includes("\\") && !cleanRoot.includes("/")) {
    return `${cleanRoot}\\${cleanRel.replace(/\//g, "\\")}`;
  }
  return `${cleanRoot}/${cleanRel}`;
}

let transferSeq = 0;

export function nextTransferId(): string {
  transferSeq += 1;
  return `ft-${Date.now()}-${transferSeq}`;
}

export class FileTransferStore {
  clipboard = $state<FileClipboardState | null>(null);
  transfers = $state<Record<string, ActiveFileTransfer[]>>({});
  #started = false;
  #unlisten: (() => void) | null = null;

  /** Idempotently subscribes to backend `file-transfer-progress` events. */
  start(): void {
    if (this.#started) return;
    this.#started = true;
    this.#unlisten = onFileTransferProgress((event) => {
      this.applyProgress(event);
    });
  }

  /** Stops the event subscription and clears state (for tests). */
  reset(): void {
    if (this.#unlisten) {
      this.#unlisten();
      this.#unlisten = null;
    }
    this.#started = false;
    this.clipboard = null;
    this.transfers = {};
  }

  /** Returns active transfers for one repository. */
  transfersFor(repoId: string): ActiveFileTransfer[] {
    return this.transfers[repoId] ?? [];
  }

  /** Copies repo files/directories into the in-app clipboard (and OS clipboard for local repos). */
  async copyFromRepo(
    sourceRepoId: string,
    sourceRoot: string,
    isRemote: boolean,
    entries: CopiedRepoEntry[],
  ): Promise<boolean> {
    if (entries.length === 0) return false;
    let osSignature = "";
    let wroteOs = false;
    if (!isRemote) {
      const absPaths = entries.map((e) => joinLocalPath(sourceRoot, e.path));
      wroteOs = await clipboardWriteFiles(absPaths);
      osSignature = wroteOs
        ? signatureOf(absPaths)
        : signatureOf(await clipboardReadFiles());
    } else {
      osSignature = signatureOf(await clipboardReadFiles());
    }
    this.clipboard = {
      sourceRepoId,
      sourceRoot,
      isRemote,
      entries: entries.map((e) => ({ ...e })),
      osSignature,
    };
    return wroteOs;
  }

  /**
   * Resolves what should be pasted right now: prefers the OS file clipboard if
   * it contains files copied more recently than our last in-app copy; falls
   * back to the in-app clipboard otherwise.
   */
  async resolvePasteSource(): Promise<ResolvedPasteSource | null> {
    const osPaths = await clipboardReadFiles();
    const osSig = signatureOf(osPaths);
    if (
      osPaths.length > 0 &&
      (this.clipboard === null || osSig !== this.clipboard.osSignature)
    ) {
      return { kind: "os", paths: osPaths };
    }
    if (this.clipboard !== null && this.clipboard.entries.length > 0) {
      return { kind: "repo", clipboard: this.clipboard };
    }
    return null;
  }

  /** Records an initial optimistic transfer row before the first backend event arrives. */
  beginTransfer(
    transferId: string,
    repoId: string,
    direction: FileTransferDirection,
    label: string,
  ): void {
    this.start();
    const existing = this.transfers[repoId] ?? [];
    if (existing.some((t) => t.transfer_id === transferId)) return;
    const entry: ActiveFileTransfer = {
      transfer_id: transferId,
      repo_id: repoId,
      direction,
      phase: "scanning",
      current_file: label,
      bytes_transferred: 0,
      total_bytes: 0,
      files_completed: 0,
      total_files: 0,
      pct: null,
      done: false,
      error: null,
    };
    this.transfers = {
      ...this.transfers,
      [repoId]: [...existing, entry],
    };
  }

  /** Applies one `file-transfer-progress` event from the backend. */
  applyProgress(event: FileTransferProgress): void {
    const list = this.transfers[event.repo_id] ?? [];
    if (event.done) {
      const next = list.filter((t) => t.transfer_id !== event.transfer_id);
      if (next.length === 0) {
        const copy = { ...this.transfers };
        delete copy[event.repo_id];
        this.transfers = copy;
      } else {
        this.transfers = { ...this.transfers, [event.repo_id]: next };
      }
      return;
    }
    const idx = list.findIndex((t) => t.transfer_id === event.transfer_id);
    const updated: ActiveFileTransfer = {
      ...event,
      cancelling: idx !== -1 ? list[idx]!.cancelling : false,
    };
    const next =
      idx === -1
        ? [...list, updated]
        : list.map((item, i) => (i === idx ? updated : item));
    this.transfers = { ...this.transfers, [event.repo_id]: next };
  }

  /** Guarantees cleanup of a transfer row when the RPC settles (even if no done event fired). */
  finishTransfer(repoId: string, transferId: string): void {
    const list = this.transfers[repoId];
    if (!list) return;
    const next = list.filter((t) => t.transfer_id !== transferId);
    if (next.length === list.length) return;
    if (next.length === 0) {
      const copy = { ...this.transfers };
      delete copy[repoId];
      this.transfers = copy;
    } else {
      this.transfers = { ...this.transfers, [repoId]: next };
    }
  }

  /** Cooperatively cancels an active transfer. */
  async cancel(repoId: string, transferId: string): Promise<boolean> {
    const list = this.transfers[repoId];
    if (list) {
      this.transfers = {
        ...this.transfers,
        [repoId]: list.map((item) =>
          item.transfer_id === transferId ? { ...item, cancelling: true } : item,
        ),
      };
    }
    try {
      return await cancelFileTransfer(transferId);
    } catch {
      return false;
    }
  }
}

export const fileTransferStore = new FileTransferStore();
