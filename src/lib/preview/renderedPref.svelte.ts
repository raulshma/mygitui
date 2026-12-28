/**
 * Persisted rendered-HTML preview preferences (per-path + global default).
 *
 * The File workspace and the Diff viewer both offer a rendered-HTML view
 * for `.html` paths; this module is the one store behind that toggle, so
 * the choice survives restarts and applies wherever the path is shown.
 *
 * - Per-path overrides live under `mygitui.preview.rendered` as a
 *   versioned envelope (`{ v: 1, data: { html: Record<path, boolean> } }`,
 *   keyed by the same workdir-relative path the diff's in-memory maps
 *   use). Bounded to the 500 most recently written paths; malformed
 *   payloads are dropped (parse-and-drop), never acted on.
 * - The global default lives under `mygitui.preview.html-default`
 *   (`false` = show source; rendered HTML is an opt-in affordance).
 *
 * Same conventions as the other prefs: parse-validated reads, guarded
 * best-effort writes, and a `$state`-backed export so mounted viewers
 * update live when a toggle writes the store.
 */
import { loadVersioned, writeEnvelope, type StorageLike } from "$lib/state/persist";

const HTML_KEY = "mygitui.preview.rendered";
const DEFAULT_KEY = "mygitui.preview.html-default";

/** Per-path override map size bound (oldest-written entries drop first). */
const MAX_PATH_ENTRIES = 500;

/** `localStorage` when reachable, `null` otherwise (SSR/tests, private mode). */
function safeStorage(): StorageLike | null {
  try {
    return globalThis.localStorage;
  } catch {
    return null;
  }
}

/** Validates the stored override map: booleans only, bounded. */
function parseHtmlMap(data: unknown): Record<string, boolean> | null {
  if (typeof data !== "object" || data === null) return null;
  const raw = (data as { html?: unknown }).html;
  if (typeof raw !== "object" || raw === null) return null;
  const out: Record<string, boolean> = {};
  let count = 0;
  for (const [path, value] of Object.entries(raw)) {
    if (typeof value !== "boolean" || count >= MAX_PATH_ENTRIES) continue;
    out[path] = value;
    count++;
  }
  return out;
}

function readHtmlMap(): Record<string, boolean> {
  return (
    loadVersioned<Record<string, boolean>>({
      storage: safeStorage(),
      key: HTML_KEY,
      parse: parseHtmlMap,
    }) ?? {}
  );
}

function readHtmlDefault(): boolean {
  try {
    const raw = safeStorage()?.getItem(DEFAULT_KEY);
    if (raw !== null && raw !== undefined) {
      const value: unknown = JSON.parse(raw);
      if (typeof value === "boolean") return value;
    }
  } catch {
    // Fall through to the default below.
  }
  return false;
}

let htmlDefault = $state(readHtmlDefault());
let htmlByPath = $state<Record<string, boolean>>(readHtmlMap());

/** Persists the current override map (write order is the eviction order). */
function persistHtmlMap(): void {
  writeEnvelope(safeStorage(), HTML_KEY, { html: { ...htmlByPath } });
}

/**
 * The rendered-preview prefs (File workspace toggle + Diff viewer's
 * "Rendered" header control read/write through this object; the reads are
 * tracked `$state`, so surfaces flip live when a toggle lands).
 */
export const renderedPrefs = {
  /** Global default when a path has no override (`false` = source). */
  get htmlDefault(): boolean {
    return htmlDefault;
  },
  /**
   * Whether `path` renders as HTML: its per-path override, else the
   * global default.
   */
  htmlFor(path: string): boolean {
    const override = htmlByPath[path];
    return override ?? htmlDefault;
  },
  /** Sets the per-path override (persisted; oldest entries drop past 500). */
  setHtml(path: string, value: boolean): void {
    // Re-insert to move the key to the write-order tail (plain objects
    // iterate in insertion order, so the oldest entries sit at the front).
    delete htmlByPath[path];
    htmlByPath[path] = value;
    const keys = Object.keys(htmlByPath);
    for (const oldest of keys.slice(0, Math.max(0, keys.length - MAX_PATH_ENTRIES))) {
      delete htmlByPath[oldest];
    }
    persistHtmlMap();
  },
  /** Sets the global default (persisted; applies to paths without an override). */
  setHtmlDefault(value: boolean): void {
    htmlDefault = value;
    try {
      safeStorage()?.setItem(DEFAULT_KEY, JSON.stringify(value));
    } catch {
      // Persistence is best-effort; the session keeps the in-memory value.
    }
  },
};

/**
 * Test helper: drop the in-memory state and re-read the persisted values.
 * With storage cleared (as in the tests' beforeEach/afterEach) this
 * resets everything to defaults; with seeded storage it exercises the
 * real load path.
 */
export function resetRenderedPrefs(): void {
  htmlDefault = readHtmlDefault();
  htmlByPath = readHtmlMap();
}
