/**
 * Status-panel tree state: per-repo collapsed sections and accordions
 * (Staged Changes / Changes headers, the repository accordion in
 * submodule mode, and per-submodule accordions + sections), persisted
 * so the list reopens the way you left it.
 *
 * Storage follows the per-feature localStorage convention (try/catch —
 * never throws; injectable `StorageLike` for tests). The collapsed map
 * is stored per repo root under `mygitui.status.collapsed.<root>` in
 * the versioned envelope (`$lib/state/persist`), parse-and-drop like
 * every other store: a malformed payload re-defaults to all-expanded,
 * never throws. Writes are debounced so flipping ten chevrons in a
 * second costs one write, like `fileTreePrefs.svelte.ts`. Values are
 * flat string→boolean records — the component owns the key vocabulary
 * (`section:<id>`, `repo`, `mod:<path>`, `sub:<path>:<section>`).
 */

import {
  loadVersioned,
  writeEnvelope,
  type StorageLike,
} from "$lib/state/persist";
import {
  STATUS_FILTER_MODES,
  STATUS_SORT_MODES,
  type StatusFilterMode,
  type StatusSortMode,
} from "./statusModel";

const COLLAPSED_KEY_PREFIX = "mygitui.status.collapsed.";

/** Debounce window for persisted writes (exported for tests). */
export const STATUS_TREE_PREFS_DEBOUNCE_MS = 150;

function defaultStorage(): StorageLike | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

interface StatusTreePrefsOptions {
  storage?: StorageLike | null;
}

/** Parse-and-drop: booleans survive, anything else re-defaults to {} (all-expanded). */
export function parseCollapsedMap(data: unknown): Record<string, boolean> {
  if (typeof data !== "object" || data === null || Array.isArray(data)) return {};
  const out: Record<string, boolean> = {};
  for (const [key, value] of Object.entries(data)) {
    if (typeof value === "boolean") out[key] = value;
  }
  return out;
}

export class StatusTreePrefs {
  #storage: StorageLike | null;
  #timers = new Map<string, ReturnType<typeof setTimeout>>();
  #states = new Map<string, Record<string, boolean>>();

  constructor(options: StatusTreePrefsOptions = {}) {
    this.#storage =
      options.storage !== undefined ? options.storage : defaultStorage();
  }

  /**
   * Hydrate one repo's collapsed map and return it (cheap; called on
   * repo switch — never inside `$derived`, the store mutates its cache).
   */
  snapshot(root: string): Record<string, boolean> {
    let state = this.#states.get(root);
    if (!state) {
      state =
        loadVersioned<Record<string, boolean>>({
          storage: this.#storage,
          key: COLLAPSED_KEY_PREFIX + root,
          parse: parseCollapsedMap,
        }) ?? {};
      this.#states.set(root, state);
    }
    return state;
  }

  /** Record one key's collapsed state and persist (debounced). */
  set(root: string, key: string, collapsed: boolean): void {
    const state = this.snapshot(root);
    state[key] = collapsed;
    this.scheduleWrite(root, state);
  }

  private scheduleWrite(root: string, state: Record<string, boolean>): void {
    const existing = this.#timers.get(root);
    if (existing) clearTimeout(existing);
    this.#timers.set(
      root,
      setTimeout(() => {
        this.#timers.delete(root);
        writeEnvelope(this.#storage, COLLAPSED_KEY_PREFIX + root, state);
      }, STATUS_TREE_PREFS_DEBOUNCE_MS),
    );
  }
}

/** App singleton (localStorage-backed). */
export const statusTreePrefs = new StatusTreePrefs();

// ---------------------------------------------------------------------------
// Show-ignored toggle (task 1.7): whether the Status panel renders its
// Ignored group at all. Global (not per-repo like the collapsed map): the
// engine always sends ignored entries, the panel just chooses to hide the
// group — default hidden, VS Code style. Same storage convention as
// `shortcutsHintPrefs.svelte.ts`: versioned envelope, parse-and-drop,
// never throws.
// ---------------------------------------------------------------------------

/** localStorage key for the show-ignored envelope. */
export const SHOW_IGNORED_KEY = "mygitui.status.showIgnored";

/** Parse-and-drop: only the boolean survives; junk re-defaults to hidden. */
export function parseShowIgnored(data: unknown): { show: boolean } | null {
  if (typeof data !== "object" || data === null) return null;
  const show = (data as { show?: unknown }).show;
  return typeof show === "boolean" ? { show } : null;
}

/**
 * The show-ignored store — construct for tests; the app uses the
 * module-level {@link statusIgnoredPrefs} singleton.
 */
export class StatusIgnoredPrefs {
  #show = $state(false);
  readonly #storage: StorageLike | null;

  constructor(storage: StorageLike | null = defaultStorage()) {
    this.#storage = storage;
    const loaded = loadVersioned<{ show: boolean }>({
      storage,
      key: SHOW_IGNORED_KEY,
      parse: parseShowIgnored,
    });
    if (loaded !== null) this.#show = loaded.show;
  }

  /** Whether ignored entries are shown (default false). */
  get show(): boolean {
    return this.#show;
  }

  /** Sets the flag and persists it. */
  setShow(next: boolean): void {
    this.#show = next;
    writeEnvelope(this.#storage, SHOW_IGNORED_KEY, { show: next });
  }
}

/** App singleton (localStorage-backed). */
export const statusIgnoredPrefs = new StatusIgnoredPrefs();

// ---------------------------------------------------------------------------
// View prefs (tasks 1.3/1.4): list-vs-tree grouping, row sort, and the
// filter match mode. Global (not per repo, like show-ignored): these are
// how the user likes to read any working copy, and the flat defaults
// (list / path / substring) reproduce the pre-1.3 panel byte-for-byte.
// Same convention as the siblings above: versioned envelope,
// parse-and-drop per field (a junk field re-defaults, valid siblings
// survive), never throws.
//
// The kind-filter chips are deliberately NOT here: they are a transient
// narrowing tied to the open filter box, so they live as session state in
// StatusPanel and reset with it.
// ---------------------------------------------------------------------------

/** Whether sections render as a flat list or a folder tree. */
export type StatusViewMode = "list" | "tree";

/** localStorage key for the view-prefs envelope. */
export const STATUS_VIEW_PREFS_KEY = "mygitui.status.viewPrefs";

/** The persisted view-prefs shape. */
export interface StatusViewPrefsData {
  view: StatusViewMode;
  sort: StatusSortMode;
  filterMode: StatusFilterMode;
}

/** Defaults when nothing (valid) is stored: today's flat behaviour. */
export const STATUS_VIEW_PREFS_DEFAULTS: StatusViewPrefsData = {
  view: "list",
  sort: "path",
  filterMode: "substring",
};

/**
 * Parse-and-drop, per field: each value survives only when it is one of
 * the model's enumerated modes; anything else re-defaults independently.
 */
export function parseStatusViewPrefs(data: unknown): StatusViewPrefsData {
  const obj =
    typeof data === "object" && data !== null && !Array.isArray(data)
      ? (data as Record<string, unknown>)
      : {};
  return {
    view: obj.view === "tree" || obj.view === "list" ? obj.view : "list",
    sort: (STATUS_SORT_MODES as readonly string[]).includes(obj.sort as string)
      ? (obj.sort as StatusSortMode)
      : "path",
    filterMode: (STATUS_FILTER_MODES as readonly string[]).includes(
      obj.filterMode as string,
    )
      ? (obj.filterMode as StatusFilterMode)
      : "substring",
  };
}

/**
 * The view-prefs store — construct for tests; the app uses the
 * module-level {@link statusViewPrefs} singleton.
 */
export class StatusViewPrefs {
  #view = $state<StatusViewMode>("list");
  #sort = $state<StatusSortMode>("path");
  #filterMode = $state<StatusFilterMode>("substring");
  readonly #storage: StorageLike | null;

  constructor(storage: StorageLike | null = defaultStorage()) {
    this.#storage = storage;
    const loaded = loadVersioned<StatusViewPrefsData>({
      storage,
      key: STATUS_VIEW_PREFS_KEY,
      parse: parseStatusViewPrefs,
    });
    if (loaded !== null) {
      this.#view = loaded.view;
      this.#sort = loaded.sort;
      this.#filterMode = loaded.filterMode;
    }
  }

  /** Flat list (`list`, default) or folder tree (`tree`) sections. */
  get view(): StatusViewMode {
    return this.#view;
  }

  /** Row ordering within sections (`path`, default). */
  get sort(): StatusSortMode {
    return this.#sort;
  }

  /** Filter needle match mode (`substring`, default). */
  get filterMode(): StatusFilterMode {
    return this.#filterMode;
  }

  /** Sets the grouping mode and persists it. */
  setView(next: StatusViewMode): void {
    this.#view = next;
    this.persist();
  }

  /** Sets the row sort and persists it. */
  setSort(next: StatusSortMode): void {
    this.#sort = next;
    this.persist();
  }

  /** Sets the filter match mode and persists it. */
  setFilterMode(next: StatusFilterMode): void {
    this.#filterMode = next;
    this.persist();
  }

  private persist(): void {
    writeEnvelope(this.#storage, STATUS_VIEW_PREFS_KEY, {
      view: this.#view,
      sort: this.#sort,
      filterMode: this.#filterMode,
    } satisfies StatusViewPrefsData);
  }
}

/** App singleton (localStorage-backed). */
export const statusViewPrefs = new StatusViewPrefs();
