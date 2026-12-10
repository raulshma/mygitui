/**
 * Persisted diff-viewer preferences beyond wrap/mode (those live in the
 * plain wrapPref/modePref modules): whitespace handling (items: the
 * whitespace MODE changes the backend diff query, "hide whitespace changes"
 * is a row-model filter), the hunk context size (backend query), and
 * word-level highlight rendering.
 *
 * Same localStorage conventions as the other prefs (`mygitui.diff.*` keys,
 * parse-validated reads, guarded writes), plus a reactive mirror so the
 * streaming parents (which build the diff query) and every mounted viewer
 * stay in sync without prop drilling.
 *
 * Whitespace (task 1.9): `wsMode` is the source of truth, persisted under
 * `mygitui.diff.ws-mode`. The legacy boolean key `mygitui.diff.ignore-ws`
 * is still read as a migration fallback (stored `true` → `ignore_all`) and
 * kept written in sync (`true` iff the mode is `ignore_all`) so older
 * builds sharing the profile keep a sane value. `diffPrefs.ignoreWs` is a
 * derived getter (`wsMode !== "all"`) kept for existing readers.
 *
 * Context (task 1.8): `contextLines` is the EFFECTIVE hunk context sent on
 * diff queries (default 3 = the backend default); the toolbar offers
 * 3/5/10 presets plus All ({@link ALL_CONTEXT_LINES}, hunk-merge-everything).
 */
import type { WhitespaceMode } from "$lib/ipc/gen/WhitespaceMode";

export type { WhitespaceMode };

/** All whitespace modes, in toolbar order. */
export const WHITESPACE_MODES: readonly WhitespaceMode[] = [
  "all",
  "ignore_all",
  "ignore_at_eol",
  "ignore_space_change",
  "ignore_blank_lines",
];

/** Toolbar labels per whitespace mode. */
export const WHITESPACE_MODE_LABELS: Record<WhitespaceMode, string> = {
  all: "All whitespace",
  ignore_all: "Ignore all whitespace",
  ignore_at_eol: "Ignore at end of line",
  ignore_space_change: "Ignore space change",
  ignore_blank_lines: "Ignore blank lines",
};

/** The backend's default hunk context when a query omits it. */
export const DEFAULT_CONTEXT_LINES = 3;

/**
 * The "all context" preset (task 1.8): effectively unbounded hunk context,
 * so every change in a file merges into one hunk. Sent verbatim as the
 * query's `context_lines` (libgit2 `u32` / git `-U<n>` both accept it).
 */
export const ALL_CONTEXT_LINES = 1_000_000;

/** Type guard for a stored/foreign whitespace-mode value. */
export function isWhitespaceMode(value: unknown): value is WhitespaceMode {
  return typeof value === "string" && (WHITESPACE_MODES as readonly string[]).includes(value);
}

/** Reads a stored boolean; missing/garbled values fall back to `fallback`. */
function readBool(key: string, fallback: boolean): boolean {
  try {
    const raw = localStorage.getItem(key);
    if (raw === null) return fallback;
    const value: unknown = JSON.parse(raw);
    return typeof value === "boolean" ? value : fallback;
  } catch {
    return fallback;
  }
}

/** Writes a stored boolean (persistence is best-effort). */
function writeBool(key: string, value: boolean): void {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch {
    // Persistence is best-effort.
  }
}

const IGNORE_WS_KEY = "mygitui.diff.ignore-ws";
const WS_MODE_KEY = "mygitui.diff.ws-mode";
const CONTEXT_LINES_KEY = "mygitui.diff.context-lines";
const HIDE_WS_KEY = "mygitui.diff.hide-ws";
const WORD_HL_KEY = "mygitui.diff.word-hl";

/**
 * Read the persisted whitespace mode. A valid stored mode wins; otherwise
 * the legacy `ignore-ws` boolean migrates (`true` → `ignore_all`, the
 * historical `git diff -w` meaning); anything else defaults to `all`.
 */
export function readWsModePref(): WhitespaceMode {
  try {
    const raw = localStorage.getItem(WS_MODE_KEY);
    if (raw !== null) {
      const value: unknown = JSON.parse(raw);
      if (isWhitespaceMode(value)) return value;
    }
  } catch {
    // Fall through to the legacy migration below.
  }
  return readBool(IGNORE_WS_KEY, false) ? "ignore_all" : "all";
}

/**
 * Read the persisted hunk context (effective lines; default 3). Stored
 * values must be integers in [0, {@link ALL_CONTEXT_LINES}]; anything else
 * falls back.
 */
export function readContextLinesPref(): number {
  try {
    const raw = localStorage.getItem(CONTEXT_LINES_KEY);
    if (raw === null) return DEFAULT_CONTEXT_LINES;
    const value: unknown = JSON.parse(raw);
    return typeof value === "number" &&
      Number.isInteger(value) &&
      value >= 0 &&
      value <= ALL_CONTEXT_LINES
      ? value
      : DEFAULT_CONTEXT_LINES;
  } catch {
    return DEFAULT_CONTEXT_LINES;
  }
}

/**
 * Read the persisted legacy "ignore whitespace" flag (default off).
 * Derived from the whitespace mode: any non-`all` mode counts as ignoring
 * whitespace. Kept for existing readers; prefer {@link readWsModePref}.
 */
export function readIgnoreWsPref(): boolean {
  return readWsModePref() !== "all";
}

/** Read the persisted "hide whitespace changes" row filter (default off). */
export function readHideWsPref(): boolean {
  return readBool(HIDE_WS_KEY, false);
}

/** Read the persisted word-highlight rendering gate (default on). */
export function readWordHighlightPref(): boolean {
  return readBool(WORD_HL_KEY, true);
}

/**
 * Reactive diff preferences. `ignoreWs` is the compat derivation of the
 * legacy boolean toggle (any non-`all` mode, task 1.9) so existing readers
 * keep working: it is a getter over `wsMode` in the state object (the
 * `$state` proxy has no source for accessor props and falls through to
 * `Reflect.get`, whose `wsMode` read stays tracked). Writes go through
 * {@link setWsMode}/{@link setIgnoreWs} (the getter has no setter).
 */
export const diffPrefs = $state({
  wsMode: readWsModePref(),
  contextLines: readContextLinesPref(),
  hideWs: readHideWsPref(),
  wordHighlights: readWordHighlightPref(),
  get ignoreWs() {
    return diffPrefs.wsMode !== "all";
  },
});

/** Sets the whitespace mode (persisted; legacy bool key kept in sync). */
export function setWsMode(mode: WhitespaceMode): void {
  diffPrefs.wsMode = mode;
  try {
    localStorage.setItem(WS_MODE_KEY, JSON.stringify(mode));
  } catch {
    // Persistence is best-effort.
  }
  writeBool(IGNORE_WS_KEY, mode === "ignore_all");
}

/**
 * Sets the legacy ignore-whitespace toggle (persisted): `true` selects
 * `ignore_all` (`git diff -w` parity), `false` selects `all`.
 */
export function setIgnoreWs(value: boolean): void {
  setWsMode(value ? "ignore_all" : "all");
}

/** Sets the effective hunk context lines (persisted, clamped to [0, {@link ALL_CONTEXT_LINES}]). */
export function setContextLines(lines: number): void {
  const clamped = Math.max(0, Math.min(ALL_CONTEXT_LINES, Math.trunc(lines) || 0));
  diffPrefs.contextLines = clamped;
  try {
    localStorage.setItem(CONTEXT_LINES_KEY, JSON.stringify(clamped));
  } catch {
    // Persistence is best-effort.
  }
}

/** Sets the hide-whitespace-rows filter (persisted). */
export function setHideWs(value: boolean): void {
  diffPrefs.hideWs = value;
  writeBool(HIDE_WS_KEY, value);
}

/** Sets the word-highlight rendering gate (persisted). */
export function setWordHighlights(value: boolean): void {
  diffPrefs.wordHighlights = value;
  writeBool(WORD_HL_KEY, value);
}
