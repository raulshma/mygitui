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
  setFileTransferPaused,
  setFileTransferRateLimit,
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

export type MachineKind = "local" | "device" | "host";

/**
 * Machine addressing for a copied source (see
 * [`FileTransferStore.copyFromRepo`]): which machine the source lives
 * on plus its ids — inter-host paste routing no longer depends on the
 * source tab still being open: a paste resolves the machine session
 * on demand (local fs / device SFTP / Host daemon) and stages through
 * the Client when machines differ. `checkoutPath` is the absolute
 * repo path on that machine; `cut` = move (sources are deleted after
 * a successful paste).
 */
export interface CopiedMachineInfo {
  kind: MachineKind;
  deviceId?: string | null;
  hostId?: string | null;
  checkoutPath?: string;
  operation?: "copy" | "cut";
}

export interface FileClipboardState {
  sourceRepoId: string;
  sourceRoot: string;
  isRemote: boolean;
  entries: CopiedRepoEntry[];
  /** Signature of OS clipboard paths at copy time to detect newer OS copies. */
  osSignature: string;
  /** Machine the source lives on (absent on legacy clips; the paste
   * path re-derives it from `sourceRoot`). */
  sourceMachine?: CopiedMachineInfo;
}

export type ResolvedPasteSource =
  | { kind: "os"; paths: string[] }
  | { kind: "repo"; clipboard: FileClipboardState };

/**
 * Frontend progress shaping for two-leg staged pastes (see FilesPanel):
 * a cross-machine paste runs source → Client staging → destination
 * under ONE transfer id, but the daemon lanes report progress under
 * the leg's own repo id at a per-leg 0–100%. Shaping re-addresses
 * events to the destination transfer (so the pending destination row
 * and the Transfers chip track one entry) and scales each leg into
 * its half of the percentage; `suppressTerminal` keeps the first
 * leg's done event from retiring the row mid-paste. Host-relay legs
 * are shaped Rust-side instead (`transform_relay_event`) and never
 * register shaping here.
 */
export interface TransferProgressShaping {
  /** Repo id events are re-addressed to (the destination transfer). */
  repoId?: string;
  destDir?: string;
  createdPaths?: string[];
  direction?: FileTransferDirection;
  pctOffset?: number;
  pctScale?: number;
  suppressTerminal?: boolean;
}

/** Recently finished transfers retained for the tray/history (ADR 0011). */
export const TRANSFER_HISTORY_LIMIT = 50;

export interface ActiveFileTransfer extends FileTransferProgress {
  cancelling?: boolean;
  /** Parked via pause (ADR 0011); progress events pause with it. */
  paused?: boolean;
  /**
   * Bandwidth budget in bytes/sec (M7; 0/absent = unlimited). Set
   * UI-side for the browser streaming lane (progress events carry
   * no rate field; the Tauri lanes pace in the Rust registry).
   */
  rateLimitBps?: number;
  /** Human source machine label (global transfers panel). */
  sourceLabel?: string;
  /** Human destination machine label (global transfers panel). */
  destLabel?: string;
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

/** Joins a repo-relative path onto an absolute root (OS separators of the root). */
export function joinLocalPath(root: string, rel: string): string {
  const cleanRoot = root.replace(/[\\/]+$/, "");
  const cleanRel = rel.replace(/^\/+/, "");
  if (cleanRel === "") return cleanRoot;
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
  /** Recently finished transfers (newest first, capped) for the global
   * transfers panel history ("Reveal in Files" where a repo exists). */
  history = $state<ActiveFileTransfer[]>([]);
  #started = false;
  #unlisten: (() => void) | null = null;
  /** Per-transfer progress shaping (two-leg staged pastes), keyed by
   * transfer id; replaced wholesale between legs, dropped on the
   * real terminal event. */
  #progressShaping = new Map<string, TransferProgressShaping>();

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
    this.history = [];
    this.#progressShaping.clear();
  }

  /** Returns active transfers for one repository. */
  transfersFor(repoId: string): ActiveFileTransfer[] {
    return this.transfers[repoId] ?? [];
  }

  /** Every active transfer across repositories (global panel/status). */
  allTransfers(): ActiveFileTransfer[] {
    return Object.values(this.transfers).flat();
  }

  /** Aggregate active-transfer count (status-bar badge). */
  activeCount(): number {
    return this.allTransfers().length;
  }

  /** Copies repo files/directories into the in-app clipboard (and OS clipboard for local repos). */
  async copyFromRepo(
    sourceRepoId: string,
    sourceRoot: string,
    isRemote: boolean,
    entries: CopiedRepoEntry[],
    machine?: CopiedMachineInfo,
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
      sourceMachine: machine ? { ...machine } : undefined,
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
    opts?: { destDir?: string; sourceLabel?: string; destLabel?: string },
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
      dest_dir: opts?.destDir ?? "",
      created_paths: [],
      sourceLabel: opts?.sourceLabel,
      destLabel: opts?.destLabel,
    };
    this.transfers = {
      ...this.transfers,
      [repoId]: [...existing, entry],
    };
  }

  /**
   * Registers (replacing any previous) progress shaping for a
   * two-leg staged paste leg. Must be set before the leg starts so
   * its first event is already shaped.
   */
  setTransferShaping(transferId: string, shaping: TransferProgressShaping): void {
    this.#progressShaping.set(transferId, shaping);
  }

  /** Drops any shaping registered for a transfer (idempotent). */
  clearTransferShaping(transferId: string): void {
    this.#progressShaping.delete(transferId);
  }

  /** Applies one `file-transfer-progress` event from the backend. */
  applyProgress(rawEvent: FileTransferProgress): void {
    // Two-leg shaping (see TransferProgressShaping): re-address and
    // rescale this leg's events onto the destination transfer.
    let event = rawEvent;
    const shaping = this.#progressShaping.get(rawEvent.transfer_id);
    if (shaping) {
      event = { ...rawEvent };
      if (shaping.repoId) event.repo_id = shaping.repoId;
      if (shaping.direction) event.direction = shaping.direction;
      if (shaping.destDir !== undefined) event.dest_dir = shaping.destDir;
      if (shaping.createdPaths && shaping.createdPaths.length > 0) {
        event.created_paths = shaping.createdPaths;
      }
      if (event.pct !== null) {
        event.pct = Math.max(
          0,
          Math.min(
            100,
            (shaping.pctOffset ?? 0) + event.pct * (shaping.pctScale ?? 1),
          ),
        );
      }
      if (event.done && shaping.suppressTerminal) {
        event.done = false;
        if (event.phase === "done") event.phase = "transferring";
      }
      if (event.done) this.#progressShaping.delete(event.transfer_id);
    }
    const list = this.transfers[event.repo_id] ?? [];
    const previous = list.find((t) => t.transfer_id === event.transfer_id);
    // Normalize events from older daemons (no dest_dir/created_paths):
    // keep the optimistic/existing values instead of blanking them.
    const normalized: FileTransferProgress = {
      ...event,
      dest_dir: event.dest_dir ?? previous?.dest_dir ?? "",
      created_paths:
        event.created_paths && event.created_paths.length > 0
          ? event.created_paths
          : (previous?.created_paths ?? []),
    };
    if (event.done) {
      // Retain a history entry (global panel) before dropping the row.
      this.history = [
        {
          ...normalized,
          sourceLabel: previous?.sourceLabel,
          destLabel: previous?.destLabel,
        },
        ...this.history.filter((t) => t.transfer_id !== event.transfer_id),
      ].slice(0, TRANSFER_HISTORY_LIMIT);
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
      ...normalized,
      cancelling: idx !== -1 ? list[idx]!.cancelling : false,
      paused: idx !== -1 ? list[idx]!.paused : false,
      rateLimitBps: idx !== -1 ? list[idx]!.rateLimitBps : undefined,
      sourceLabel: previous?.sourceLabel,
      destLabel: previous?.destLabel,
    };
    const next =
      idx === -1
        ? [...list, updated]
        : list.map((item, i) => (i === idx ? updated : item));
    this.transfers = { ...this.transfers, [event.repo_id]: next };
  }

  /** Guarantees cleanup of a transfer row when the RPC settles (even if no done event fired). */
  finishTransfer(repoId: string, transferId: string): void {
    this.#progressShaping.delete(transferId);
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
      return await cancelFileTransfer(transferId, repoId);
    } catch {
      return false;
    }
  }

  /** Pauses/resumes an active transfer (optimistic; rolls back on refusal). */
  async setPaused(repoId: string, transferId: string, paused: boolean): Promise<boolean> {
    const list = this.transfers[repoId];
    if (list) {
      this.transfers = {
        ...this.transfers,
        [repoId]: list.map((item) =>
          item.transfer_id === transferId ? { ...item, paused } : item,
        ),
      };
    }
    try {
      const applied = await setFileTransferPaused(transferId, paused, repoId);
      if (!applied && list) {
        this.transfers = {
          ...this.transfers,
          [repoId]: (this.transfers[repoId] ?? []).map((item) =>
            item.transfer_id === transferId ? { ...item, paused: !paused } : item,
          ),
        };
      }
      return applied;
    } catch {
      if (list) {
        this.transfers = {
          ...this.transfers,
          [repoId]: (this.transfers[repoId] ?? []).map((item) =>
            item.transfer_id === transferId ? { ...item, paused: !paused } : item,
          ),
        };
      }
      return false;
    }
  }

  /**
   * Sets the bandwidth budget (bytes/sec; 0 = unlimited) for an
   * active transfer (Milestone 7). Not optimistic: the rate is not
   * carried by progress events, so callers hold the UI selection and
   * revert it when this resolves false.
   */
  async setRateLimit(repoId: string, transferId: string, bps: number): Promise<boolean> {
    try {
      return await setFileTransferRateLimit(transferId, bps, repoId);
    } catch {
      return false;
    }
  }
}

export const fileTransferStore = new FileTransferStore();
