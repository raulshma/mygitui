/**
 * Search-panel preferences (Svelte 5 runes): match-mode toggles, include /
 * exclude glob fields' open state + text, and recent search history —
 * persisted per install under `mygitui.search.prefs` with the same
 * try/catch storage conventions as `fileTreePrefs` (never throws; injectable
 * `StorageLike` for tests).
 */
import {
  MAX_SEARCH_HISTORY,
  parseGlobList,
  pushSearchHistory,
} from "./searchModel";

export const SEARCH_PREFS_KEY = "mygitui.search.prefs";

/** Storage backend (localStorage in the app; injectable for tests). */
export interface StorageLike {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem?(key: string): void;
}

function defaultSearchStorage(): StorageLike | null {
  try {
    if (typeof localStorage !== "undefined") return localStorage;
  } catch {
    // Unavailable (tests / non-browser).
  }
  return null;
}

interface StoredSearchPrefs {
  caseSensitive: boolean;
  wholeWord: boolean;
  regex: boolean;
  include: string;
  exclude: string;
  showInclude: boolean;
  showExclude: boolean;
  history: string[];
}

export class SearchPrefs {
  private storage: StorageLike | null;

  caseSensitive = $state(false);
  wholeWord = $state(false);
  regex = $state(false);
  include = $state("");
  exclude = $state("");
  showInclude = $state(false);
  showExclude = $state(false);
  history = $state<string[]>([]);

  constructor(options: { storage?: StorageLike | null } = {}) {
    this.storage =
      options.storage !== undefined ? options.storage : defaultSearchStorage();
    const stored = this.read();
    this.caseSensitive = stored.caseSensitive;
    this.wholeWord = stored.wholeWord;
    this.regex = stored.regex;
    this.include = stored.include;
    this.exclude = stored.exclude;
    this.showInclude = stored.showInclude;
    this.showExclude = stored.showExclude;
    this.history = stored.history;
  }

  setCaseSensitive(value: boolean): void {
    this.caseSensitive = value;
    this.persist();
  }

  setWholeWord(value: boolean): void {
    this.wholeWord = value;
    this.persist();
  }

  setRegex(value: boolean): void {
    this.regex = value;
    this.persist();
  }

  setInclude(value: string): void {
    this.include = value;
    this.persist();
  }

  setExclude(value: string): void {
    this.exclude = value;
    this.persist();
  }

  setShowInclude(value: boolean): void {
    this.showInclude = value;
    this.persist();
  }

  setShowExclude(value: boolean): void {
    this.showExclude = value;
    this.persist();
  }

  /** Remember a completed search term (deduped, most recent first). */
  recordHistory(pattern: string): void {
    if (pattern === "" || this.history[0] === pattern) return;
    const next = pushSearchHistory(this.history, pattern, MAX_SEARCH_HISTORY);
    this.history = next;
    this.persist();
  }

  clearHistory(): void {
    if (this.history.length === 0) return;
    this.history = [];
    this.persist();
  }

  /** Number of include globs currently entered (for collapsed field hint). */
  get includeCount(): number {
    return parseGlobList(this.include).length;
  }

  /** Number of exclude globs currently entered. */
  get excludeCount(): number {
    return parseGlobList(this.exclude).length;
  }

  private read(): StoredSearchPrefs {
    const empty: StoredSearchPrefs = {
      caseSensitive: false,
      wholeWord: false,
      regex: false,
      include: "",
      exclude: "",
      showInclude: false,
      showExclude: false,
      history: [],
    };
    try {
      const raw = this.storage?.getItem(SEARCH_PREFS_KEY);
      if (!raw) return empty;
      const parsed: unknown = JSON.parse(raw);
      if (
        typeof parsed !== "object" ||
        parsed === null ||
        Array.isArray(parsed)
      ) {
        return empty;
      }
      const data = parsed as Record<string, unknown>;
      const bool = (value: unknown, fallback: boolean): boolean =>
        typeof value === "boolean" ? value : fallback;
      const str = (value: unknown, fallback: string): string =>
        typeof value === "string" ? value : fallback;
      const history: string[] = [];
      if (Array.isArray(data.history)) {
        for (const item of data.history) {
          if (typeof item !== "string" || item === "") continue;
          if (history.includes(item)) continue;
          history.push(item);
          if (history.length >= MAX_SEARCH_HISTORY) break;
        }
      }
      return {
        caseSensitive: bool(data.caseSensitive, false),
        wholeWord: bool(data.wholeWord, false),
        regex: bool(data.regex, false),
        include: str(data.include, ""),
        exclude: str(data.exclude, ""),
        showInclude: bool(data.showInclude, false),
        showExclude: bool(data.showExclude, false),
        history,
      };
    } catch {
      return empty;
    }
  }

  private persist(): void {
    try {
      this.storage?.setItem(
        SEARCH_PREFS_KEY,
        JSON.stringify({
          caseSensitive: this.caseSensitive,
          wholeWord: this.wholeWord,
          regex: this.regex,
          include: this.include,
          exclude: this.exclude,
          showInclude: this.showInclude,
          showExclude: this.showExclude,
          history: this.history,
        }),
      );
    } catch {
      // Keep the in-memory state if storage is unavailable.
    }
  }
}

/** App singleton (localStorage-backed). */
export const searchPrefs = new SearchPrefs();
