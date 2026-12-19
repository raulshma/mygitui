/**
 * Machine files screen store (Svelte 5 runes, ADR 0011): dual-pane
 * runtime state (listings, selection, search, navigation), the
 * machine clipboard, editor-tab tracking, and the queued transfer
 * orchestrator (copy/cut/move with conflict preflight, per-entry
 * execution, SHA-256 verification, retry).
 *
 * Transfers run through the shared `fileTransferStore` under a
 * synthetic repo key (`machine:<machineKey>`), so the global
 * Transfers chip and `file-transfer-progress` events work unchanged;
 * this store adds the queue (concurrency + destination-overlap
 * serialization), per-entry shaping, verification, and cut semantics
 * on top of the lane client (`$lib/machines/client`).
 *
 * Persisted bits (pane Machine/path/sort, bookmarks, recents) live in
 * `machineFilesPrefs`; everything here is session runtime state.
 */

import {
  copyNameFor,
  machineBasename,
  type MachineJobDescriptor,
  machineDirname,
  machineJoin,
  machineKey,
  sameMachine,
  type MachineEntry,
  type MachineRef,
} from "$lib/machines/types";
import {
  machineCopyEntries,
  machineCompress,
  machineDelete,
  machineExtract,
  machineHome,
  machineList,
  machineRename,
  machineStat,
  verifyCopiedTree,
  type MachineArchiveFormat,
} from "$lib/machines/client";
import { TransferPacer } from "$lib/machines/pacer";
import { fileTransferStore } from "./fileTransfer.svelte";
import { machineFilesPrefs, type MachinePaneSide } from "./machineFilesPrefs.svelte";
import { clipboardReadFiles, clipboardWriteFiles, deleteEntry } from "$lib/ipc/client";
import { isTauri } from "$lib/entry/dragdrop";
import type { ConflictPolicy, FileTransferDirection } from "$lib/ipc/types";

export type { MachinePaneSide };

export interface MachineOption {
  ref: MachineRef;
  label: string;
  detail: string | null;
  online: boolean;
  /** Observer-only on this Host (mutating affordances disabled). */
  readonly: boolean;
}

export type MachineSortKey = "name" | "size" | "modified" | "kind";

export interface MachinePaneState {
  ref: MachineRef;
  path: string;
  allEntries: MachineEntry[];
  /** Filtered + sorted view (or search results) backing the list UI. */
  entries: MachineEntry[];
  loading: boolean;
  error: string | null;
  truncated: boolean;
  selection: string[];
  anchorPath: string | null;
  sortKey: MachineSortKey;
  sortDesc: boolean;
  showHidden: boolean;
  searchQuery: string;
  searching: boolean;
  searchResults: MachineEntry[] | null;
  back: string[];
  forward: string[];
  loaded: boolean;
}

export interface MachineClipboardEntry {
  path: string;
  name: string;
  kind: MachineEntry["kind"];
}

export interface MachineClipboard {
  source: MachineRef;
  entries: MachineClipboardEntry[];
  operation: "copy" | "cut";
}

export interface MachineCopyFailure {
  path: string;
  error: string;
}

export interface MachineCopyResult {
  created: string[];
  skipped: string[];
  failed: MachineCopyFailure[];
  cancelled: boolean;
  /** Serializable descriptor so retry survives a restart (persisted history). */
  retryDescriptor?: MachineJobDescriptor;
}

export interface MachineEditorTab {
  id: string;
  ref: MachineRef;
  path: string;
  dirty: boolean;
}

interface QueuedJob {
  transferId: string;
  destKey: string;
  run: () => Promise<void>;
}

interface JobRecord {
  label: string;
  retry: (transferId: string) => Promise<unknown>;
}

let transferSeq = 0;
/** Per-operation transfer id (safe in temp-dir names and registry keys). */
export function nextMachineTransferId(): string {
  transferSeq += 1;
  return `mf-${Date.now()}-${transferSeq}`;
}

function freshPane(
  pref: { machine: MachineRef; path: string; sortKey?: string; sortDesc?: boolean; showHidden?: boolean },
): MachinePaneState {
  const keys: MachineSortKey[] = ["name", "size", "modified", "kind"];
  return {
    ref: pref.machine,
    path: pref.path,
    allEntries: [],
    entries: [],
    loading: false,
    error: null,
    truncated: false,
    selection: [],
    anchorPath: null,
    sortKey: keys.includes(pref.sortKey as MachineSortKey)
      ? (pref.sortKey as MachineSortKey)
      : "name",
    sortDesc: pref.sortDesc === true,
    showHidden: pref.showHidden !== false,
    searchQuery: "",
    searching: false,
    searchResults: null,
    back: [],
    forward: [],
    loaded: false,
  };
}

function sortEntries(entries: MachineEntry[], key: MachineSortKey, desc: boolean): MachineEntry[] {
  const dirRank = (e: MachineEntry) => (e.kind === "dir" ? 0 : 1);
  const out = [...entries];
  out.sort((a, b) => {
    let c: number;
    switch (key) {
      case "size":
        c = (a.size ?? -1) - (b.size ?? -1);
        break;
      case "modified":
        c = (a.modified_ms ?? -1) - (b.modified_ms ?? -1);
        break;
      case "kind":
        c = a.kind.localeCompare(b.kind);
        break;
      default:
        c = a.name.toLowerCase().localeCompare(b.name.toLowerCase());
    }
    if (c === 0) c = a.name.toLowerCase().localeCompare(b.name.toLowerCase());
    if (desc) c = -c;
    // Folders-first is the default presentation; only an explicit
    // descending name sort reverses it along with everything else.
    if (key === "name" && !desc) {
      const d = dirRank(a) - dirRank(b);
      if (d !== 0) return d;
    }
    return c;
  });
  return out;
}

/** Re-exported for existing importers; lives in `$lib/machines/types`. */
export { copyNameFor } from "$lib/machines/types";

export class MachineFilesStore {
  left = $state<MachinePaneState>(freshPane(machineFilesPrefs.left));
  right = $state<MachinePaneState>(freshPane(machineFilesPrefs.right));
  activeSide = $state<MachinePaneSide>("left");
  machines = $state<MachineOption[]>([]);
  clipboard = $state<MachineClipboard | null>(null);
  editorTabs = $state<MachineEditorTab[]>([]);
  activeEditorId = $state<string | null>(null);
  preview = $state<{ ref: MachineRef; path: string } | null>(null);
  /** Transfer ids currently waiting in the local queue. */
  queuedIds = $state<string[]>([]);
  /** Finished machine-transfer outcomes by transfer id (tray details). */
  jobResults = $state<Record<string, MachineCopyResult>>({});
  /** Concurrent byte-moving jobs (tray setting, session-scoped). */
  transferConcurrency = $state(2);

  #searchGen: Record<MachinePaneSide, number> = { left: 0, right: 0 };
  /** Per-pane listing generation: a stale load never overwrites a newer navigation. */
  #loadGen: Record<MachinePaneSide, number> = { left: 0, right: 0 };
  #activeJobs = 0;
  #activeDestKeys = new Set<string>();
  #queue: QueuedJob[] = [];
  #jobs = new Map<string, JobRecord>();
  #cancelled = new Set<string>();
  #osSignature = "";

  pane(side: MachinePaneSide): MachinePaneState {
    return side === "left" ? this.left : this.right;
  }

  setPaneState(side: MachinePaneSide, pane: MachinePaneState): void {
    if (side === "left") this.left = pane;
    else this.right = pane;
  }

  /** Persists the pane's Machine/path/sort/hidden choices. */
  persistPane(side: MachinePaneSide): void {
    const p = this.pane(side);
    machineFilesPrefs.setPane(side, {
      machine: copyRef(p.ref),
      path: p.path,
      sortKey: p.sortKey,
      sortDesc: p.sortDesc,
      showHidden: p.showHidden,
    });
  }

  isReadonly(ref: MachineRef): boolean {
    return this.machines.find((m) => sameMachine(m.ref, ref))?.readonly ?? false;
  }

  /** Loads a pane's current folder (resolving `""` to the Machine home). */
  async loadPane(side: MachinePaneSide): Promise<void> {
    const pane = this.pane(side);
    const gen = ++this.#loadGen[side];
    const { ref, path } = pane;
    pane.loading = true;
    pane.error = null;
    try {
      const listing = await machineList(ref, path);
      // A newer load/navigation superseded this one (e.g. a transfer's
      // post-copy reload racing the user's own navigation): discard
      // the stale listing instead of clobbering the pane.
      if (gen !== this.#loadGen[side]) return;
      pane.path = listing.path;
      pane.allEntries = listing.entries;
      pane.truncated = listing.truncated;
      pane.loaded = true;
      pane.loading = false;
      this.applyView(side);
      this.persistPane(side);
      // Prune selection to entries that still exist in this folder.
      const names = new Set(pane.allEntries.map((e) => e.path));
      pane.selection = pane.selection.filter((p) => names.has(p));
    } catch (err) {
      if (gen !== this.#loadGen[side]) return;
      pane.loading = false;
      pane.loaded = true;
      pane.error = String(err);
    }
  }

  applyView(side: MachinePaneSide): void {
    const pane = this.pane(side);
    const source = pane.searchResults ?? pane.allEntries;
    const visible = pane.showHidden
      ? source
      : source.filter((e) => !e.name.startsWith("."));
    pane.entries = sortEntries(visible, pane.sortKey, pane.sortDesc);
  }

  /** Navigates a pane (optionally switching Machine), recording history. */
  async navigate(side: MachinePaneSide, ref: MachineRef, path: string): Promise<void> {
    const pane = this.pane(side);
    if (pane.loaded && (pane.path !== path || !sameMachine(pane.ref, ref))) {
      pane.back = [...pane.back.slice(-49), pane.path];
      pane.forward = [];
    }
    pane.ref = ref;
    pane.path = path;
    pane.selection = [];
    pane.anchorPath = null;
    pane.searchQuery = "";
    pane.searchResults = null;
    this.persistPane(side);
    await this.loadPane(side);
  }

  async goParent(side: MachinePaneSide): Promise<void> {
    const pane = this.pane(side);
    const parent = machineDirname(pane.path);
    if (parent === "" || parent === pane.path) return;
    await this.navigate(side, pane.ref, parent);
  }

  async goBack(side: MachinePaneSide): Promise<void> {
    const pane = this.pane(side);
    const prev = pane.back[pane.back.length - 1];
    if (prev === undefined) return;
    pane.back = pane.back.slice(0, -1);
    pane.forward = [...pane.forward, pane.path];
    pane.path = prev;
    pane.selection = [];
    pane.searchResults = null;
    pane.searchQuery = "";
    this.persistPane(side);
    await this.loadPane(side);
  }

  async goForward(side: MachinePaneSide): Promise<void> {
    const pane = this.pane(side);
    const next = pane.forward[pane.forward.length - 1];
    if (next === undefined) return;
    pane.forward = pane.forward.slice(0, -1);
    pane.back = [...pane.back, pane.path];
    pane.path = next;
    pane.selection = [];
    pane.searchResults = null;
    pane.searchQuery = "";
    this.persistPane(side);
    await this.loadPane(side);
  }

  setSort(side: MachinePaneSide, key: MachineSortKey): void {
    const pane = this.pane(side);
    if (pane.sortKey === key) pane.sortDesc = !pane.sortDesc;
    else {
      pane.sortKey = key;
      pane.sortDesc = false;
    }
    this.applyView(side);
    this.persistPane(side);
  }

  setShowHidden(side: MachinePaneSide, v: boolean): void {
    const pane = this.pane(side);
    pane.showHidden = v;
    this.applyView(side);
    this.persistPane(side);
  }

  selectPath(side: MachinePaneSide, path: string, mode: "set" | "toggle" | "range"): void {
    const pane = this.pane(side);
    if (mode === "set") {
      pane.selection = [path];
    } else if (mode === "toggle") {
      pane.selection = pane.selection.includes(path)
        ? pane.selection.filter((p) => p !== path)
        : [...pane.selection, path];
    } else {
      const paths = pane.entries.map((e) => e.path);
      const a = pane.anchorPath ? paths.indexOf(pane.anchorPath) : -1;
      const b = paths.indexOf(path);
      if (a === -1 || b === -1) {
        pane.selection = [path];
      } else {
        const [lo, hi] = a < b ? [a, b] : [b, a];
        pane.selection = paths.slice(lo, hi + 1);
      }
    }
    pane.anchorPath = path;
  }

  selectAllVisible(side: MachinePaneSide): void {
    const pane = this.pane(side);
    pane.selection = pane.entries.map((e) => e.path);
  }

  clearSelection(side: MachinePaneSide): void {
    this.pane(side).selection = [];
  }

  selectedEntries(side: MachinePaneSide): MachineEntry[] {
    const pane = this.pane(side);
    const byPath = new Map(pane.entries.map((e) => [e.path, e]));
    return pane.selection.flatMap((p) => {
      const e = byPath.get(p);
      return e ? [e] : [];
    });
  }

  /** Recursive folder search for one pane (streamed listing walk). */
  async search(side: MachinePaneSide, query: string): Promise<void> {
    const pane = this.pane(side);
    const gen = ++this.#searchGen[side];
    pane.searchQuery = query;
    if (query.trim() === "") {
      pane.searchResults = null;
      pane.searching = false;
      this.applyView(side);
      return;
    }
    pane.searching = true;
    pane.error = null;
    const needle = query.trim().toLowerCase();
    const results: MachineEntry[] = [];
    const visited = new Set<string>();
    const queue: Array<{ path: string; depth: number }> = [{ path: pane.path, depth: 0 }];
    const showHidden = pane.showHidden;
    // Hard bounds: a symlinked-dir loop (link -> parent) otherwise
    // expands exponentially through lexical paths and hangs/OOMs the
    // webview instead of answering. Depth 64 + dir/result caps turn
    // any such tree into an honest partial-result note.
    const MAX_DEPTH = 64;
    const MAX_DIRS = 20_000;
    const MAX_RESULTS = 5_000;
    let capped = false;
    let head = 0;
    try {
      outer: while (head < queue.length) {
        if (gen !== this.#searchGen[side]) return;
        const next = queue[head++]!;
        if (next.depth > MAX_DEPTH) {
          capped = true;
          continue;
        }
        if (visited.has(next.path)) continue;
        visited.add(next.path);
        if (visited.size > MAX_DIRS) {
          capped = true;
          break;
        }
        const listing = await machineList(pane.ref, next.path);
        for (const entry of listing.entries) {
          if (gen !== this.#searchGen[side]) return;
          if (!showHidden && entry.name.startsWith(".")) continue;
          if (entry.name.toLowerCase().includes(needle)) {
            results.push(entry);
            if (results.length >= MAX_RESULTS) {
              capped = true;
              break outer;
            }
          }
          if (entry.kind === "dir") queue.push({ path: entry.path, depth: next.depth + 1 });
          else if (entry.kind === "symlink" && !visited.has(entry.path)) {
            // Follow symlinked dirs: a successful listing means the
            // target is a directory (broken/file links fail here).
            try {
              await machineList(pane.ref, entry.path);
              queue.push({ path: entry.path, depth: next.depth + 1 });
            } catch {
              // Broken symlink or symlink-to-file: a leaf, already
              // match-checked above.
            }
          }
        }
      }
    } catch (err) {
      if (gen === this.#searchGen[side]) {
        pane.searching = false;
        pane.error = String(err);
      }
      return;
    }
    if (gen !== this.#searchGen[side]) return;
    pane.searchResults = results;
    pane.searching = false;
    if (capped) {
      pane.error = "Search stopped early: folder tree too deep or too large (results may be partial)";
    }
    this.applyView(side);
  }

  clearSearch(side: MachinePaneSide): void {
    this.#searchGen[side] += 1;
    const pane = this.pane(side);
    pane.searchQuery = "";
    pane.searchResults = null;
    pane.searching = false;
    this.applyView(side);
  }

  /** Copies the pane selection to the machine clipboard (+ OS clipboard for Local). */
  async copySelection(side: MachinePaneSide, operation: "copy" | "cut"): Promise<void> {
    const pane = this.pane(side);
    const entries = this.selectedEntries(side).map((e) => ({
      path: e.path,
      name: e.name,
      kind: e.kind,
    }));
    if (entries.length === 0) return;
    if (pane.ref.kind === "local") {
      const wrote = await clipboardWriteFiles(entries.map((e) => e.path)).catch(() => false);
      this.#osSignature = wrote
        ? entries.map((e) => e.path).join("|")
        : await clipboardReadFiles()
            .then((p) => p.join("|"))
            .catch(() => "");
    }
    this.clipboard = { source: copyRef(pane.ref), entries, operation };
  }

  /** What a paste into this screen should use (OS clipboard wins when newer). */
  async resolvePaste(): Promise<
    | { kind: "os"; paths: string[] }
    | { kind: "machine"; clipboard: MachineClipboard }
    | null
  > {
    const osPaths = await clipboardReadFiles().catch(() => [] as string[]);
    if (
      osPaths.length > 0 &&
      (this.clipboard === null || osPaths.join("|") !== this.#osSignature)
    ) {
      return { kind: "os", paths: osPaths };
    }
    if (this.clipboard && this.clipboard.entries.length > 0) {
      return { kind: "machine", clipboard: this.clipboard };
    }
    return null;
  }

  /**
   * Conflict preflight: destination names that already exist (plus
   * intra-batch duplicates). `destDir` is resolved (home) here.
   */
  async planCopy(
    sourcePaths: string[],
    destRef: MachineRef,
    destDir: string,
  ): Promise<{ destDir: string; conflicts: Array<{ path: string; name: string }> }> {
    const resolvedDest = destDir === "" ? await machineHome(destRef) : destDir;
    const listing = await machineList(destRef, resolvedDest);
    const existing = new Set(listing.entries.map((e) => e.name));
    const seen = new Set<string>();
    const conflicts: Array<{ path: string; name: string }> = [];
    for (const p of sourcePaths) {
      const name = machineBasename(p);
      if (existing.has(name) || seen.has(name)) conflicts.push({ path: p, name });
      seen.add(name);
    }
    return { destDir: resolvedDest, conflicts };
  }

  directionFor(source: MachineRef, dest: MachineRef): FileTransferDirection {
    if (sameMachine(source, dest)) return "within_repo";
    return dest.kind === "local" ? "from_repo" : "to_repo";
  }

  /**
   * Executes a copy/cut per entry: conflict policy per entry, hash
   * verification after each entry lands, source deletion (cut) only
   * after verification, failures collected without aborting siblings.
   * `decisions` maps entry basename -> policy (default rename).
   */
  async executeCopy(args: {
    source: MachineRef;
    sourcePaths: string[];
    dest: MachineRef;
    destDir: string;
    operation: "copy" | "cut";
    decisions?: Map<string, ConflictPolicy>;
    transferId?: string;
    label?: string;
  }): Promise<MachineCopyResult> {
    const transferId = args.transferId ?? nextMachineTransferId();
    const repoKey = `machine:${machineKey(args.dest)}`;
    const direction = this.directionFor(args.source, args.dest);
    const label =
      args.label ??
      `${args.operation === "cut" ? "Moving" : "Copying"} ${args.sourcePaths.length} item${args.sourcePaths.length === 1 ? "" : "s"}`;
    this.#jobs.set(transferId, {
      label,
      retry: (newId) => this.executeCopy({ ...args, transferId: newId }),
    });
    fileTransferStore.beginTransfer(transferId, repoKey, direction, label, {
      destDir: args.destDir,
      sourceLabel: this.machineLabel(args.source),
      destLabel: this.machineLabel(args.dest),
    });

    const result: MachineCopyResult = {
      created: [],
      skipped: [],
      failed: [],
      cancelled: false,
      retryDescriptor: {
        kind: "copy",
        source: copyRef(args.source),
        sourcePaths: [...args.sourcePaths],
        dest: copyRef(args.dest),
        destDir: args.destDir,
        operation: args.operation,
        decisions: Object.fromEntries(args.decisions ?? []),
      },
    };
    const destKey = `${machineKey(args.dest)}:${args.destDir}`;
    try {
      await this.#enqueue(transferId, destKey, async () => {
      // Classify entries by decision first (skip/conflict-free).
      interface Work {
        path: string;
        name: string;
        policy: ConflictPolicy;
      }
      const work: Work[] = [];
      for (const p of args.sourcePaths) {
        const name = machineBasename(p);
        const policy = args.decisions?.get(p) ?? args.decisions?.get(name) ?? "rename";
        if (policy === "skip") result.skipped.push(name);
        else work.push({ path: p, name, policy });
      }
      const total = Math.max(1, work.length);
      for (let i = 0; i < work.length; i++) {
        if (this.#cancelled.has(transferId)) {
          result.cancelled = true;
          break;
        }
        const entry = work[i]!;
        try {
          const srcInfo = await machineStat(args.source, entry.path);
          fileTransferStore.setTransferShaping(transferId, {
            repoId: repoKey,
            destDir: args.destDir,
            direction,
            pctOffset: (i * 100) / total,
            pctScale: 1 / total,
            suppressTerminal: i < work.length - 1,
          });
          // One pacing window per entry copy (browser lane reads the
          // live row budget; Tauri lanes pace in the Rust registry).
          const pacer = new TransferPacer();
          const res = await machineCopyEntries({
            source: args.source,
            sourcePaths: [entry.path],
            dest: args.dest,
            destDir: args.destDir,
            transferId,
            conflictPolicy: entry.policy,
            repoId: repoKey,
            direction,
            onLeg: (legNo, legs) => {
              fileTransferStore.setTransferShaping(transferId, {
                repoId: repoKey,
                destDir: args.destDir,
                direction,
                pctOffset: (i * 100) / total + ((legNo - 1) * 100) / (total * legs),
                pctScale: 1 / (total * legs),
                suppressTerminal: !(i === work.length - 1 && legNo === legs),
              });
            },
            // Browser host→host lane: progress/cancel/pause are
            // polled client-side (no backend registry involved).
            onProgress: (p) => {
              fileTransferStore.applyProgress({
                transfer_id: transferId,
                repo_id: repoKey,
                direction,
                phase: "transferring",
                current_file: p.currentFile,
                bytes_transferred: p.bytesTransferred,
                total_bytes: p.totalBytes,
                files_completed: p.filesCompleted,
                total_files: p.totalFiles,
                pct: p.pct,
                done: false,
                error: null,
                dest_dir: args.destDir,
                created_paths: [],
              });
            },
            shouldCancel: () => this.#cancelled.has(transferId),
            waitWhilePaused: async () => {
              let waited = false;
              while (
                !this.#cancelled.has(transferId) &&
                fileTransferStore
                  .transfersFor(repoKey)
                  .find((t) => t.transfer_id === transferId)?.paused
              ) {
                waited = true;
                await new Promise((r) => setTimeout(r, 100));
              }
              // A park banks no pacing credit (mirrors the Rust throttle).
              if (waited) pacer.reset();
            },
            // Browser-lane bandwidth pacing (M7): budget read live
            // from the transfer row the tray select writes.
            waitForBandwidth: (chunkBytes) =>
              pacer.throttle(
                chunkBytes,
                fileTransferStore
                  .transfersFor(repoKey)
                  .find((t) => t.transfer_id === transferId)?.rateLimitBps ?? 0,
                () =>
                  !this.#cancelled.has(transferId) &&
                  !fileTransferStore
                    .transfersFor(repoKey)
                    .find((t) => t.transfer_id === transferId)?.paused,
              ),
          });
          if (res.cancelled || this.#cancelled.has(transferId)) {
            result.cancelled = true;
            break;
          }
          const destPath = res.created_paths[0] ?? machineJoin(args.destDir, entry.name);
          // SHA-256 verification (source vs destination, recursively).
          const mismatches = await verifyCopiedTree(args.source, entry.path, args.dest, destPath);
          if (mismatches.length > 0) {
            // Engines verify SHA-256 before landing, so a mismatch
            // here means the source/destination changed after the
            // copy — retain the destination for inspection instead
            // of deleting a possibly pre-existing file.
            result.failed.push({
              path: entry.path,
              error: `Verification failed (${mismatches.slice(0, 3).join(", ")}${mismatches.length > 3 ? ", …" : ""}) — destination copy retained for inspection`,
            });
            continue;
          }
          result.created.push(destPath);
          if (args.operation === "cut") {
            try {
              await machineDelete(args.source, entry.path, srcInfo.kind === "dir");
            } catch (err) {
              result.failed.push({
                path: entry.path,
                error: `Copied to ${destPath}, but deleting the source failed: ${String(err)}`,
              });
            }
          }
        } catch (err) {
          if (this.#cancelled.has(transferId)) {
            result.cancelled = true;
            break;
          }
          result.failed.push({ path: entry.path, error: String(err) });
        }
      }
      });
    } catch (err) {
      // Per-entry failures are already collected inside the queued run;
      // anything reaching here is an orchestration failure (queue,
      // shaping, bookkeeping). Record it as a failed entry instead of
      // letting it escape as an unhandled rejection from the pane's
      // `void` callers — a failed copy must never take the app down.
      if (!this.#cancelled.has(transferId)) {
        result.failed.push({ path: args.sourcePaths[0] ?? "", error: String(err) });
      } else {
        result.cancelled = true;
      }
    } finally {
      fileTransferStore.finishTransfer(repoKey, transferId);
      fileTransferStore.clearTransferShaping(transferId);
      this.#cancelled.delete(transferId);
      this.jobResults = { ...this.jobResults, [transferId]: result };
    }
    await Promise.all([this.loadPane("left"), this.loadPane("right")]).catch(() => undefined);
    return result;
  }

  /**
   * Move = same-Machine rename where possible (atomic, no byte copy),
   * copy+verified-delete otherwise (including cross-filesystem
   * rename failures on the Local Host).
   */
  async moveEntries(args: {
    source: MachineRef;
    sourcePaths: string[];
    dest: MachineRef;
    destDir: string;
    decisions?: Map<string, ConflictPolicy>;
    transferId?: string;
  }): Promise<MachineCopyResult> {
    if (!sameMachine(args.source, args.dest)) {
      return this.executeCopy({ ...args, operation: "cut" });
    }
    const transferId = args.transferId ?? nextMachineTransferId();
    const repoKey = `machine:${machineKey(args.dest)}`;
    const label = `Moving ${args.sourcePaths.length} item${args.sourcePaths.length === 1 ? "" : "s"}`;
    this.#jobs.set(transferId, {
      label,
      retry: (newId) => this.moveEntries({ ...args, transferId: newId }),
    });
    fileTransferStore.beginTransfer(transferId, repoKey, "within_repo", label, {
      destDir: args.destDir,
      sourceLabel: this.machineLabel(args.source),
      destLabel: this.machineLabel(args.dest),
    });
    const result: MachineCopyResult = {
      created: [],
      skipped: [],
      failed: [],
      cancelled: false,
      retryDescriptor: {
        kind: "move",
        source: copyRef(args.source),
        sourcePaths: [...args.sourcePaths],
        dest: copyRef(args.dest),
        destDir: args.destDir,
        operation: "cut",
        decisions: Object.fromEntries(args.decisions ?? []),
      },
    };

    const listing = await machineList(args.dest, args.destDir).catch(() => null);
    const existing = new Set((listing?.entries ?? []).map((e) => e.name));
    const destDir = listing?.path ?? args.destDir;
    for (const p of args.sourcePaths) {
      if (this.#cancelled.has(transferId)) {
        result.cancelled = true;
        break;
      }
      const name = machineBasename(p);
      const policy = args.decisions?.get(p) ?? args.decisions?.get(name) ?? "rename";
      if (policy === "skip") {
        result.skipped.push(name);
        continue;
      }
      let destName = name;
      if (existing.has(name)) {
        let kind: MachineEntry["kind"] = "file";
        try {
          kind = (await machineStat(args.source, p)).kind;
        } catch {
          // fall through with file semantics for the copy-name rule
        }
        if (policy === "rename") {
          destName = copyNameFor(name, kind, (n) => existing.has(n));
        } else if (policy === "overwrite") {
          // Overwriting a folder with a file: move the file INTO the
          // folder instead of failing the rename outright.
          const clash = (listing?.entries ?? []).find((e) => e.name === name);
          if (clash?.kind === "dir" && kind !== "dir") {
            destName = `${name}/${name}`;
          }
        }
      }
      const destPath = machineJoin(destDir, destName);
      try {
        await machineRename(args.source, p, destPath, policy === "overwrite");
        existing.add(destName);
        result.created.push(destPath);
      } catch (err) {
        const msg = String(err);
        if (/cross|filesystem|EXDEV|Invalid argument|not supported/i.test(msg)) {
          // Cross-filesystem: verified copy + delete-source.
          const sub = await this.executeCopy({
            source: args.source,
            sourcePaths: [p],
            dest: args.dest,
            destDir: destName.includes("/") ? machineJoin(destDir, name) : destDir,
            operation: "cut",
            decisions: new Map([[name, policy]]),
            label: `Moving ${name} (copy)`,
          });
          result.created.push(...sub.created);
          result.skipped.push(...sub.skipped);
          result.failed.push(...sub.failed);
          if (sub.cancelled) {
            result.cancelled = true;
            break;
          }
        } else {
          result.failed.push({ path: p, error: msg });
        }
      }
    }
    fileTransferStore.finishTransfer(repoKey, transferId);
    this.#cancelled.delete(transferId);
    this.jobResults = { ...this.jobResults, [transferId]: result };
    await Promise.all([this.loadPane("left"), this.loadPane("right")]).catch(() => undefined);
    return result;
  }

  /**
   * Deletes entries. `repoDeleteFor(path)` returning a repo id routes
   * through the checkpoint-backed repo delete (inside an open
   * Checkout); otherwise the permanent machine delete runs.
   */
  async deleteEntries(
    ref: MachineRef,
    paths: string[],
    repoDeleteFor?: (path: string) => { repoId: string; relPath: string } | null,
  ): Promise<{ deleted: string[]; failed: MachineCopyFailure[] }> {
    const deleted: string[] = [];
    const failed: MachineCopyFailure[] = [];
    for (const p of paths) {
      try {
        const checkoutTrip = repoDeleteFor?.(p) ?? null;
        if (checkoutTrip) {
          await deleteEntry(checkoutTrip.repoId, checkoutTrip.relPath);
        } else {
          const info = await machineStat(ref, p);
          await machineDelete(ref, p, info.kind === "dir");
        }
        deleted.push(p);
      } catch (err) {
        failed.push({ path: p, error: String(err) });
      }
    }
    await Promise.all([this.loadPane("left"), this.loadPane("right")]).catch(() => undefined);
    return { deleted, failed };
  }

  /** Compresses selection on `ref` into destDir/archiveName. */
  async compress(args: {
    ref: MachineRef;
    paths: string[];
    destDir: string;
    archiveName: string;
    format: MachineArchiveFormat;
    policy: ConflictPolicy;
    transferId?: string;
  }): Promise<{ created: string; failed: MachineCopyFailure[] }> {
    const transferId = args.transferId ?? nextMachineTransferId();
    const repoKey = `machine:${machineKey(args.ref)}`;
    const label = `Compressing ${args.paths.length} item${args.paths.length === 1 ? "" : "s"}`;
    this.#jobs.set(transferId, {
      label,
      retry: (newId) => this.compress({ ...args, transferId: newId }),
    });
    fileTransferStore.beginTransfer(transferId, repoKey, "within_repo", label, {
      destDir: args.destDir,
      sourceLabel: this.machineLabel(args.ref),
      destLabel: this.machineLabel(args.ref),
    });
    try {
      const created = await this.#enqueueOp(transferId, `${machineKey(args.ref)}:${args.destDir}`, () =>
        machineCompress({
          ref: args.ref,
          paths: args.paths,
          destDir: args.destDir,
          archiveName: args.archiveName,
          format: args.format,
          transferId,
          repoId: repoKey,
          direction: "within_repo",
          policy: args.policy,
        }),
      );
      this.jobResults = {
        ...this.jobResults,
        [transferId]: {
          created: [created],
          skipped: [],
          failed: [],
          cancelled: false,
          retryDescriptor: {
            kind: "compress",
            source: copyRef(args.ref),
            sourcePaths: [...args.paths],
            dest: copyRef(args.ref),
            destDir: args.destDir,
            archiveName: args.archiveName,
            format: args.format,
            policy: args.policy,
          },
        },
      };
      return { created, failed: [] };
    } catch (err) {
      const failed = [{ path: args.paths[0] ?? args.archiveName, error: String(err) }];
      this.jobResults = {
        ...this.jobResults,
        [transferId]: {
          created: [],
          skipped: [],
          failed,
          cancelled: false,
          retryDescriptor: {
            kind: "compress",
            source: copyRef(args.ref),
            sourcePaths: [...args.paths],
            dest: copyRef(args.ref),
            destDir: args.destDir,
            archiveName: args.archiveName,
            format: args.format,
            policy: args.policy,
          },
        },
      };
      return { created: "", failed };
    } finally {
      fileTransferStore.finishTransfer(repoKey, transferId);
      await Promise.all([this.loadPane("left"), this.loadPane("right")]).catch(() => undefined);
    }
  }

  /** Extracts an archive on `ref` into destDir with per-top policies. */
  async extract(args: {
    ref: MachineRef;
    archivePath: string;
    destDir: string;
    topPolicies?: Map<string, ConflictPolicy>;
    transferId?: string;
  }): Promise<MachineCopyResult> {
    const transferId = args.transferId ?? nextMachineTransferId();
    const repoKey = `machine:${machineKey(args.ref)}`;
    const label = `Extracting ${machineBasename(args.archivePath)}`;
    this.#jobs.set(transferId, {
      label,
      retry: (newId) => this.extract({ ...args, transferId: newId }),
    });
    fileTransferStore.beginTransfer(transferId, repoKey, "within_repo", label, {
      destDir: args.destDir,
      sourceLabel: this.machineLabel(args.ref),
      destLabel: this.machineLabel(args.ref),
    });
    try {
      const res = await this.#enqueueOp(
        transferId,
        `${machineKey(args.ref)}:${args.destDir}`,
        () =>
          machineExtract({
            ref: args.ref,
            archivePath: args.archivePath,
            destDir: args.destDir,
            transferId,
            repoId: repoKey,
            direction: "within_repo",
            topPolicies: args.topPolicies,
          }),
      );
      const result: MachineCopyResult = {
        created: res.created,
        skipped: res.skipped,
        failed: [],
        cancelled: false,
        retryDescriptor: {
          kind: "extract",
          source: copyRef(args.ref),
          sourcePaths: [args.archivePath],
          dest: copyRef(args.ref),
          destDir: args.destDir,
          topPolicies: Object.fromEntries(args.topPolicies ?? []),
        },
      };
      this.jobResults = { ...this.jobResults, [transferId]: result };
      return result;
    } catch (err) {
      const result: MachineCopyResult = {
        created: [],
        skipped: [],
        failed: [{ path: args.archivePath, error: String(err) }],
        cancelled: false,
        retryDescriptor: {
          kind: "extract",
          source: copyRef(args.ref),
          sourcePaths: [args.archivePath],
          dest: copyRef(args.ref),
          destDir: args.destDir,
          topPolicies: Object.fromEntries(args.topPolicies ?? []),
        },
      };
      this.jobResults = { ...this.jobResults, [transferId]: result };
      return result;
    } finally {
      fileTransferStore.finishTransfer(repoKey, transferId);
      await Promise.all([this.loadPane("left"), this.loadPane("right")]).catch(() => undefined);
    }
  }

  /** Re-runs a finished machine job under a fresh transfer id. */
  async retryTransfer(transferId: string): Promise<boolean> {
    const job = this.#jobs.get(transferId);
    if (!job) return false;
    await job.retry(nextMachineTransferId());
    return true;
  }

  hasRetry(transferId: string): boolean {
    return this.#jobs.has(transferId);
  }

  /** Re-registers a persisted job descriptor for retry (after restart). */
  registerRetryDescriptor(transferId: string, descriptor: MachineJobDescriptor): void {
    this.#jobs.set(transferId, {
      label: descriptor.kind,
      retry: (newId) => this.runJobDescriptor(descriptor, newId),
    });
  }

  /** Restores one persisted job outcome (history details after restart). */
  restoreJobResult(transferId: string, result: MachineCopyResult): void {
    this.jobResults = { ...this.jobResults, [transferId]: result };
  }

  private async runJobDescriptor(
    d: MachineJobDescriptor,
    transferId: string,
  ): Promise<unknown> {
    switch (d.kind) {
      case "copy":
        return this.executeCopy({
          source: d.source,
          sourcePaths: d.sourcePaths,
          dest: d.dest,
          destDir: d.destDir,
          operation: d.operation ?? "copy",
          decisions: new Map(Object.entries(d.decisions ?? {})) as Map<string, ConflictPolicy>,
          transferId,
        });
      case "move":
        return this.moveEntries({
          source: d.source,
          sourcePaths: d.sourcePaths,
          dest: d.dest,
          destDir: d.destDir,
          decisions: new Map(Object.entries(d.decisions ?? {})) as Map<string, ConflictPolicy>,
          transferId,
        });
      case "compress":
        return this.compress({
          ref: d.source,
          paths: d.sourcePaths,
          destDir: d.destDir,
          archiveName: d.archiveName ?? "archive.zip",
          format: (d.format as MachineArchiveFormat | undefined) ?? "zip",
          policy: (d.policy as ConflictPolicy | undefined) ?? "rename",
          transferId,
        });
      case "extract":
        return this.extract({
          ref: d.source,
          archivePath: d.sourcePaths[0] ?? "",
          destDir: d.destDir,
          topPolicies: new Map(Object.entries(d.topPolicies ?? {})) as Map<string, ConflictPolicy>,
          transferId,
        });
    }
  }

  /**
   * Runs a non-transfer background mutation (recursive chmod/ACL)
   * through the same queue with a tray row, so destination-overlapping
   * transfers serialize against it (ADR 0011 queued jobs).
   */
  async queueBackgroundWork<T>(
    ref: MachineRef,
    destDir: string,
    label: string,
    run: () => Promise<T>,
  ): Promise<T> {
    const transferId = nextMachineTransferId();
    const repoKey = `machine:${machineKey(ref)}`;
    fileTransferStore.beginTransfer(transferId, repoKey, "within_repo", label, {
      destDir,
      sourceLabel: this.machineLabel(ref),
      destLabel: this.machineLabel(ref),
    });
    try {
      return await this.#enqueueOp(transferId, `${machineKey(ref)}:${destDir}`, run);
    } finally {
      fileTransferStore.finishTransfer(repoKey, transferId);
    }
  }

  /** Centre cancel: local flag (per-entry loop) + backend registry. */
  async cancelMachineTransfer(repoKey: string, transferId: string): Promise<boolean> {
    this.#cancelled.add(transferId);
    return fileTransferStore.cancel(repoKey, transferId);
  }

  async setPausedMachineTransfer(
    repoKey: string,
    transferId: string,
    paused: boolean,
  ): Promise<boolean> {
    if (!isTauri()) {
      // Browser host→host streaming: no backend registry; the copy
      // loop polls the row flag directly.
      const list = fileTransferStore.transfers[repoKey];
      if (list) {
        fileTransferStore.transfers = {
          ...fileTransferStore.transfers,
          [repoKey]: list.map((item) =>
            item.transfer_id === transferId ? { ...item, paused } : item,
          ),
        };
      }
      return true;
    }
    return fileTransferStore.setPaused(repoKey, transferId, paused);
  }

  /**
   * Sets the bandwidth budget (bytes/sec; 0 = unlimited) for an
   * active machine transfer (Milestone 7). Tauri Clients forward to
   * the Rust registry; the browser host→host streaming lane paces
   * in TS from the row flag this writes (see TransferPacer).
   */
  async setRateLimitMachineTransfer(
    repoKey: string,
    transferId: string,
    bps: number,
  ): Promise<boolean> {
    if (!isTauri()) {
      const list = fileTransferStore.transfers[repoKey];
      if (!list?.some((item) => item.transfer_id === transferId)) return false;
      fileTransferStore.transfers = {
        ...fileTransferStore.transfers,
        [repoKey]: list.map((item) =>
          item.transfer_id === transferId ? { ...item, rateLimitBps: bps } : item,
        ),
      };
      return true;
    }
    return fileTransferStore.setRateLimit(repoKey, transferId, bps);
  }

  machineLabel(ref: MachineRef): string {
    return (
      this.machines.find((m) => sameMachine(m.ref, ref))?.label ?? machineKey(ref)
    );
  }

  openEditor(ref: MachineRef, path: string): string {
    const id = `${machineKey(ref)}:${path}`;
    if (!this.editorTabs.some((t) => t.id === id)) {
      this.editorTabs = [...this.editorTabs, { id, ref: copyRef(ref), path, dirty: false }];
    }
    this.activeEditorId = id;
    return id;
  }

  closeEditor(id: string): void {
    this.editorTabs = this.editorTabs.filter((t) => t.id !== id);
    if (this.activeEditorId === id) {
      this.activeEditorId = this.editorTabs[this.editorTabs.length - 1]?.id ?? null;
    }
  }

  setEditorDirty(id: string, dirty: boolean): void {
    this.editorTabs = this.editorTabs.map((t) => (t.id === id ? { ...t, dirty } : t));
  }

  // -- Queue -------------------------------------------------------------------

  async #enqueue(transferId: string, destKey: string, run: () => Promise<void>): Promise<void> {
    await this.#enqueueOp(transferId, destKey, run);
  }

  async #enqueueOp<T>(
    transferId: string,
    destKey: string,
    run: () => Promise<T>,
  ): Promise<T> {
    return new Promise<T>((resolve, reject) => {
      const job: QueuedJob = {
        transferId,
        destKey,
        run: async () => {
          try {
            resolve(await run());
          } catch (err) {
            reject(err);
          } finally {
            this.#activeJobs -= 1;
            this.#activeDestKeys.delete(destKey);
            this.#pump();
          }
        },
      };
      this.#queue.push(job);
      if (!this.queuedIds.includes(transferId)) {
        this.queuedIds = [...this.queuedIds, transferId];
      }
      this.#pump();
    });
  }

  #pump(): void {
    while (this.#activeJobs < Math.max(1, this.transferConcurrency)) {
      const idx = this.#queue.findIndex((j) => !this.#activeDestKeys.has(j.destKey));
      if (idx === -1) return;
      const [job] = this.#queue.splice(idx, 1);
      this.#activeJobs += 1;
      this.#activeDestKeys.add(job!.destKey);
      this.queuedIds = this.queuedIds.filter((id) => id !== job!.transferId);
      void job!.run();
    }
  }
}

/** Detached copy of a ref (state objects must not share identity with prefs). */
function copyRef(ref: MachineRef): MachineRef {
  switch (ref.kind) {
    case "local":
      return { kind: "local" };
    case "host":
      return { kind: "host", hostId: ref.hostId };
    case "device":
      return { kind: "device", deviceId: ref.deviceId };
  }
}

/** The application-wide Machine files store. */
export const machineFilesStore = new MachineFilesStore();
