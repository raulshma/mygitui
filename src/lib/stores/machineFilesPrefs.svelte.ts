/**
 * Machine files preferences (Svelte 5 runes) — Client-local persisted
 * state for the Machine files screen (ADR 0011): which top-level
 * screen is active, each pane's Machine + last path, the collapsed
 * pane, per-Machine recent folders, and bookmarks.
 *
 * Persisted under `mygitui.machine-files` through the versioned
 * envelope (`$lib/state/persist`): parse-validated reads (each field
 * re-defaults independently so one malformed field never drops the
 * rest), all storage access swallowed. Transfer history lives with
 * the file-transfer store instead (it owns progress shaping); pane
 * runtime state (selection, scroll, search) is session-only and does
 * not belong here.
 *
 * Lives in a `.svelte.ts` module because `$state` only compiles there.
 */

import { loadVersioned, writeEnvelope, type StorageLike } from "$lib/state/persist";
import {
  isMachineRef,
  machineKey,
  type MachineJobDescriptor,
  type MachineRef,
} from "$lib/machines/types";

/** Storage key for the Machine files preferences envelope. */
export const MACHINE_FILES_KEY = "mygitui.machine-files";

/** Recents retained per Machine. */
export const MACHINE_RECENTS_PER_MACHINE = 20;

export type MachinePaneSide = "left" | "right";
export type CollapsedPane = "none" | "left" | "right";

export interface MachinePanePref {
  machine: MachineRef;
  /** Absolute path on that Machine (`""` = Machine home, resolved at list time). */
  path: string;
  /** Listing sort key/direction (Q13 persistence); absent = defaults. */
  sortKey?: string;
  sortDesc?: boolean;
  /** Show hidden entries (default shown in Machine files). */
  showHidden?: boolean;
}

export interface MachineBookmark {
  machine: MachineRef;
  path: string;
  label: string;
}

export interface MachineRecent {
  machine: MachineRef;
  path: string;
  at: number;
}

/** One finished machine transfer kept across restarts (tray history). */
export interface MachineTransferHistoryEntry {
  transferId: string;
  repoKey: string;
  direction: string;
  phase: string;
  currentFile: string;
  bytesTransferred: number;
  totalBytes: number;
  filesCompleted: number;
  totalFiles: number;
  pct: number | null;
  error: string | null;
  destDir: string;
  createdPaths: string[];
  sourceLabel?: string;
  destLabel?: string;
  at: number;
  /** Serializable retry descriptor (survives restart; see store). */
  retry?: MachineJobDescriptor | null;
}

/** History entries retained across restarts (ADR 0011). */
export const MACHINE_TRANSFER_HISTORY_LIMIT = 50;

export interface MachineFilesPrefsData {
  enabled: boolean;
  left: MachinePanePref;
  right: MachinePanePref;
  collapsed: CollapsedPane;
  lastPathByMachine: Record<string, string>;
  bookmarks: MachineBookmark[];
  recents: MachineRecent[];
  transferHistory: MachineTransferHistoryEntry[];
}

const DEFAULT_PANE: MachinePanePref = { machine: { kind: "local" }, path: "" };

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null;
}

function parsePane(v: unknown): MachinePanePref {
  if (!isRecord(v) || !isMachineRef(v.machine)) {
    return { ...DEFAULT_PANE, sortKey: "name", sortDesc: false, showHidden: true };
  }
  const sortKeys = ["name", "size", "modified", "kind"];
  return {
    machine: v.machine,
    path: typeof v.path === "string" ? v.path : "",
    sortKey:
      typeof v.sortKey === "string" && sortKeys.includes(v.sortKey) ? v.sortKey : "name",
    sortDesc: v.sortDesc === true,
    showHidden: v.showHidden !== false,
  };
}

function parseJobDescriptor(v: unknown): MachineJobDescriptor | null {
  if (!isRecord(v)) return null;
  if (v.kind !== "copy" && v.kind !== "move" && v.kind !== "compress" && v.kind !== "extract") {
    return null;
  }
  if (!isMachineRef(v.source) || !isMachineRef(v.dest)) return null;
  if (!Array.isArray(v.sourcePaths) || !v.sourcePaths.every((p) => typeof p === "string")) {
    return null;
  }
  if (typeof v.destDir !== "string") return null;
  const strMap = (x: unknown): Record<string, string> | undefined => {
    if (!isRecord(x)) return undefined;
    const out: Record<string, string> = {};
    for (const [k, val] of Object.entries(x)) {
      if (typeof val === "string") out[k] = val;
    }
    return out;
  };
  return {
    kind: v.kind,
    source: v.source,
    sourcePaths: v.sourcePaths as string[],
    dest: v.dest,
    destDir: v.destDir,
    operation: v.operation === "cut" ? "cut" : v.operation === "copy" ? "copy" : undefined,
    decisions: strMap(v.decisions),
    archiveName: typeof v.archiveName === "string" ? v.archiveName : undefined,
    format: typeof v.format === "string" ? v.format : undefined,
    policy: typeof v.policy === "string" ? v.policy : undefined,
    topPolicies: strMap(v.topPolicies),
  };
}

function parseTransferHistoryEntry(v: unknown): MachineTransferHistoryEntry | null {
  if (!isRecord(v)) return null;
  const num = (x: unknown): number =>
    typeof x === "number" && Number.isFinite(x) ? x : 0;
  if (typeof v.transferId !== "string" || v.transferId === "") return null;
  return {
    transferId: v.transferId,
    repoKey: typeof v.repoKey === "string" ? v.repoKey : "",
    direction: typeof v.direction === "string" ? v.direction : "within_repo",
    phase: typeof v.phase === "string" ? v.phase : "done",
    currentFile: typeof v.currentFile === "string" ? v.currentFile : "",
    bytesTransferred: num(v.bytesTransferred),
    totalBytes: num(v.totalBytes),
    filesCompleted: num(v.filesCompleted),
    totalFiles: num(v.totalFiles),
    pct: typeof v.pct === "number" && Number.isFinite(v.pct) ? v.pct : null,
    error: typeof v.error === "string" ? v.error : null,
    destDir: typeof v.destDir === "string" ? v.destDir : "",
    createdPaths: Array.isArray(v.createdPaths)
      ? v.createdPaths.filter((p): p is string => typeof p === "string")
      : [],
    sourceLabel: typeof v.sourceLabel === "string" ? v.sourceLabel : undefined,
    destLabel: typeof v.destLabel === "string" ? v.destLabel : undefined,
    at: num(v.at),
    retry: parseJobDescriptor(v.retry),
  };
}

function parseBookmark(v: unknown): MachineBookmark | null {
  if (!isRecord(v) || !isMachineRef(v.machine) || typeof v.path !== "string") return null;
  return {
    machine: v.machine,
    path: v.path,
    label: typeof v.label === "string" && v.label !== "" ? v.label : v.path,
  };
}

function parseRecent(v: unknown): MachineRecent | null {
  if (!isRecord(v) || !isMachineRef(v.machine) || typeof v.path !== "string") return null;
  return {
    machine: v.machine,
    path: v.path,
    at: typeof v.at === "number" && Number.isFinite(v.at) ? v.at : 0,
  };
}

/** Validates a payload field-by-field; never returns null (defaults fill gaps). */
export function parseMachineFilesPrefs(data: unknown): MachineFilesPrefsData {
  const out: MachineFilesPrefsData = {
    enabled: false,
    left: parsePane(undefined),
    right: parsePane(undefined),
    collapsed: "none",
    lastPathByMachine: {},
    bookmarks: [],
    recents: [],
    transferHistory: [],
  };
  if (!isRecord(data)) return out;
  out.enabled = data.enabled === true;
  out.left = parsePane(data.left);
  out.right = parsePane(data.right);
  if (data.collapsed === "left" || data.collapsed === "right") out.collapsed = data.collapsed;
  if (isRecord(data.lastPathByMachine)) {
    for (const [k, v] of Object.entries(data.lastPathByMachine)) {
      if (typeof v === "string") out.lastPathByMachine[k] = v;
    }
  }
  if (Array.isArray(data.bookmarks)) {
    out.bookmarks = data.bookmarks.flatMap((b) => {
      const parsed = parseBookmark(b);
      return parsed ? [parsed] : [];
    });
  }
  if (Array.isArray(data.recents)) {
    out.recents = data.recents.flatMap((r) => {
      const parsed = parseRecent(r);
      return parsed ? [parsed] : [];
    });
  }
  if (Array.isArray(data.transferHistory)) {
    out.transferHistory = data.transferHistory
      .flatMap((h) => {
        const parsed = parseTransferHistoryEntry(h);
        return parsed ? [parsed] : [];
      })
      .slice(0, MACHINE_TRANSFER_HISTORY_LIMIT);
  }
  return out;
}

/** Returns `localStorage` when available, else `null` (never throws). */
function defaultStorage(): StorageLike | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

export class MachineFilesPrefsStore {
  enabled = $state(false);
  left = $state<MachinePanePref>({ ...DEFAULT_PANE });
  right = $state<MachinePanePref>({ ...DEFAULT_PANE });
  collapsed = $state<CollapsedPane>("none");
  lastPathByMachine = $state<Record<string, string>>({});
  bookmarks = $state<MachineBookmark[]>([]);
  recents = $state<MachineRecent[]>([]);
  transferHistory = $state<MachineTransferHistoryEntry[]>([]);

  readonly #storage: StorageLike | null;

  constructor(storage: StorageLike | null = defaultStorage()) {
    this.#storage = storage;
    const loaded = loadVersioned<MachineFilesPrefsData>({
      storage,
      key: MACHINE_FILES_KEY,
      parse: parseMachineFilesPrefs,
    });
    if (loaded !== null) {
      this.enabled = loaded.enabled;
      this.left = loaded.left;
      this.right = loaded.right;
      this.collapsed = loaded.collapsed;
      this.lastPathByMachine = loaded.lastPathByMachine;
      this.bookmarks = loaded.bookmarks;
      this.recents = loaded.recents;
      this.transferHistory = loaded.transferHistory;
    }
  }

  /** Shows/hides the Machine files screen (persisted active-screen flag). */
  setEnabled(v: boolean): void {
    if (this.enabled === v) return;
    this.enabled = v;
    this.#persist();
  }

  /** Records a pane's Machine + current path (also the per-Machine last path). */
  setPane(side: MachinePaneSide, pane: MachinePanePref): void {
    // Preserve sort/hidden choices when callers only update machine/path.
    const prev = side === "left" ? this.left : this.right;
    pane = {
      sortKey: "name",
      sortDesc: false,
      showHidden: true,
      ...prev,
      ...pane,
    };
    if (side === "left") this.left = pane;
    else this.right = pane;
    this.lastPathByMachine = {
      ...this.lastPathByMachine,
      [machineKey(pane.machine)]: pane.path,
    };
    if (pane.path !== "") this.#pushRecent(pane.machine, pane.path);
    this.#persist();
  }

  /** Last visited path for a Machine (`""` when never visited). */
  lastPathFor(machine: MachineRef): string {
    return this.lastPathByMachine[machineKey(machine)] ?? "";
  }

  /** Collapses one pane (`"none"` = both visible). */
  setCollapsed(v: CollapsedPane): void {
    if (this.collapsed === v) return;
    this.collapsed = v;
    this.#persist();
  }

  /** Toggles a bookmark; returns the new bookmarked state. */
  toggleBookmark(machine: MachineRef, path: string, label?: string): boolean {
    const key = machineKey(machine);
    const idx = this.bookmarks.findIndex(
      (b) => machineKey(b.machine) === key && b.path === path,
    );
    if (idx >= 0) {
      this.bookmarks = this.bookmarks.filter((_, i) => i !== idx);
      this.#persist();
      return false;
    }
    this.bookmarks = [...this.bookmarks, { machine, path, label: label ?? path }];
    this.#persist();
    return true;
  }

  /** True when this exact Machine+path is bookmarked. */
  isBookmarked(machine: MachineRef, path: string): boolean {
    const key = machineKey(machine);
    return this.bookmarks.some((b) => machineKey(b.machine) === key && b.path === path);
  }

  /** Recents for one Machine, newest first. */
  recentsFor(machine: MachineRef): MachineRecent[] {
    const key = machineKey(machine);
    return this.recents
      .filter((r) => machineKey(r.machine) === key)
      .sort((a, b) => b.at - a.at);
  }

  /** Replaces the durable transfer history (newest first, capped). */
  setTransferHistory(entries: MachineTransferHistoryEntry[]): void {
    this.transferHistory = entries.slice(0, MACHINE_TRANSFER_HISTORY_LIMIT);
    this.#persist();
  }

  /** Clears recents (one Machine, or all when omitted). */
  clearRecents(machine?: MachineRef): void {
    if (machine === undefined) {
      this.recents = [];
    } else {
      const key = machineKey(machine);
      this.recents = this.recents.filter((r) => machineKey(r.machine) !== key);
    }
    this.#persist();
  }

  #pushRecent(machine: MachineRef, path: string): void {
    const key = machineKey(machine);
    const rest = this.recents.filter(
      (r) => !(machineKey(r.machine) === key && r.path === path),
    );
    const mine = rest
      .filter((r) => machineKey(r.machine) === key)
      .sort((a, b) => b.at - a.at)
      .slice(0, MACHINE_RECENTS_PER_MACHINE - 1);
    const others = rest.filter((r) => machineKey(r.machine) !== key);
    this.recents = [...others, ...mine, { machine, path, at: Date.now() }];
  }

  #persist(): void {
    writeEnvelope(this.#storage, MACHINE_FILES_KEY, {
      enabled: this.enabled,
      left: this.left,
      right: this.right,
      collapsed: this.collapsed,
      lastPathByMachine: this.lastPathByMachine,
      bookmarks: this.bookmarks,
      recents: this.recents,
      transferHistory: this.transferHistory,
    } satisfies MachineFilesPrefsData);
  }
}

/** The application-wide Machine files preferences store. */
export const machineFilesPrefs = new MachineFilesPrefsStore();
