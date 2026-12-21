/**
 * Pure model for the Search panel (VS Code-style repository search).
 *
 * No runes, no DOM, no IPC: query building (comma/newline-separated glob
 * lists that keep `{a,b}` brace alternations intact), grouped result rows
 * (collapsible file headers + matching lines), highlight segmentation
 * (UTF-16 offsets from `repo_search`), status summaries and the persisted
 * history list — all unit-testable.
 */
import type {
  SearchFileResult,
  SearchLineMatch,
  SearchQuery,
  SearchRange,
  SearchResponse,
} from "$lib/ipc/types";

/** Maximum remembered search terms (most recent first). */
export const MAX_SEARCH_HISTORY = 20;

/**
 * Split a glob list on commas or newlines, keeping brace alternations
 * (`*.{ts,tsx}`) whole. Trims entries and drops empties/duplicates.
 */
export function parseGlobList(raw: string): string[] {
  const out: string[] = [];
  let current = "";
  let depth = 0;
  const push = (): void => {
    const token = current.trim();
    current = "";
    if (token !== "" && !out.includes(token)) out.push(token);
  };
  for (const ch of raw) {
    if (ch === "{") {
      depth += 1;
      current += ch;
    } else if (ch === "}") {
      if (depth > 0) depth -= 1;
      current += ch;
    } else if (depth === 0 && (ch === "," || ch === "\n" || ch === "\r")) {
      push();
    } else {
      current += ch;
    }
  }
  push();
  return out;
}

/** Raw UI state feeding one search request. */
export interface SearchInput {
  pattern: string;
  caseSensitive: boolean;
  wholeWord: boolean;
  regex: boolean;
  includeText: string;
  excludeText: string;
}

/** Builds the `repo_search` query from the panel's controls. */
export function buildSearchQuery(input: SearchInput): SearchQuery {
  return {
    pattern: input.pattern,
    case_sensitive: input.caseSensitive,
    whole_word: input.wholeWord,
    regex: input.regex,
    include: parseGlobList(input.includeText),
    exclude: parseGlobList(input.excludeText),
  };
}

/**
 * Stable identity for a query — compared to decide whether a new request
 * is needed (a toggle that does not change the effective query is a no-op).
 */
export function searchQueryKey(query: SearchQuery): string {
  return JSON.stringify([
    query.pattern,
    query.case_sensitive,
    query.whole_word,
    query.regex,
    query.include,
    query.exclude,
  ]);
}

/** File-header row key. */
export function fileRowKey(path: string): string {
  return `file:${path}`;
}

/** Match-line row key (path + index within the file). */
export function matchRowKey(path: string, matchIndex: number): string {
  return `match:${path}#${matchIndex}`;
}

/** One flattened row in the results tree. */
export type SearchRow =
  | {
      kind: "file";
      key: string;
      path: string;
      /** Occurrences represented in this file (see {@link countFileMatches}). */
      occurrences: number;
      /** Number of matching lines. */
      lineCount: number;
      collapsed: boolean;
    }
  | {
      kind: "match";
      key: string;
      path: string;
      match: SearchLineMatch;
      matchIndex: number;
    };

/**
 * Occurrences counted for a file header. The backend `match_count` is
 * authoritative (it includes occurrences cropped out of long-line
 * previews, so header badges sum to the response `total_matches`); the
 * ranges heuristic is only a fallback for older daemons that do not
 * send the field (each recorded match highlights at least one range,
 * but ranges may omit cropped occurrences).
 */
export function countFileMatches(file: SearchFileResult): number {
  if (file.match_count > 0) return file.match_count;
  let count = 0;
  for (const match of file.matches) {
    count += Math.max(1, match.ranges.length);
  }
  return count;
}

/**
 * Flatten grouped results into virtual-list rows: a file header for every
 * file with matches, followed by its matching lines unless collapsed.
 */
export function flattenSearchRows(
  files: readonly SearchFileResult[],
  collapsed: Readonly<Record<string, boolean>> = {},
): SearchRow[] {
  const rows: SearchRow[] = [];
  for (const file of files) {
    if (file.matches.length === 0) continue;
    const isCollapsed = collapsed[file.path] === true;
    rows.push({
      kind: "file",
      key: fileRowKey(file.path),
      path: file.path,
      occurrences: countFileMatches(file),
      lineCount: file.matches.length,
      collapsed: isCollapsed,
    });
    if (isCollapsed) continue;
    file.matches.forEach((match, matchIndex) => {
      rows.push({
        kind: "match",
        key: matchRowKey(file.path, matchIndex),
        path: file.path,
        match,
        matchIndex,
      });
    });
  }
  return rows;
}

/** First match-line row index (for keyboard entry from the search box). */
export function firstMatchRowIndex(rows: readonly SearchRow[]): number {
  return rows.findIndex((row) => row.kind === "match");
}

/** One plain/highlighted text segment produced by {@link splitHighlight}. */
export interface HighlightSegment {
  text: string;
  match: boolean;
}

/**
 * Split preview text into plain and match segments from backend UTF-16
 * ranges. Sorts, clamps and merges overlapping/out-of-bounds spans so a
 * malformed range can never break rendering.
 */
export function splitHighlight(
  text: string,
  ranges: readonly SearchRange[],
): HighlightSegment[] {
  const max = text.length;
  const spans: SearchRange[] = [];
  for (const range of ranges) {
    const rawStart = Number.isFinite(range.start) ? Math.floor(range.start) : 0;
    const rawEnd = Number.isFinite(range.end) ? Math.floor(range.end) : 0;
    const start = Math.max(0, Math.min(max, rawStart));
    const end = Math.max(0, Math.min(max, rawEnd));
    if (end > start) spans.push({ start, end });
  }
  spans.sort((a, b) => a.start - b.start || a.end - b.end);
  const merged: SearchRange[] = [];
  for (const span of spans) {
    const last = merged[merged.length - 1];
    if (last && span.start <= last.end) {
      last.end = Math.max(last.end, span.end);
    } else {
      merged.push({ ...span });
    }
  }
  const out: HighlightSegment[] = [];
  let cursor = 0;
  for (const span of merged) {
    if (span.start > cursor) {
      out.push({ text: text.slice(cursor, span.start), match: false });
    }
    out.push({ text: text.slice(span.start, span.end), match: true });
    cursor = span.end;
  }
  if (cursor < max) out.push({ text: text.slice(cursor), match: false });
  return out;
}

/** "N results in M files" summary for a completed search. */
export function searchSummary(response: SearchResponse): string {
  const files = response.files.length;
  const results = response.total_matches;
  return `${results} ${results === 1 ? "result" : "results"} in ${files} ${
    files === 1 ? "file" : "files"
  }`;
}

/** Caveats shown under the summary (truncation / cancellation). */
export function searchNotes(response: SearchResponse): string[] {
  const notes: string[] = [];
  if (response.truncated) {
    notes.push("Result limit reached — showing the first matches only.");
  }
  if (response.cancelled) {
    notes.push("Search was cancelled — showing partial results.");
  }
  return notes;
}

/**
 * Prepend a completed search term to the recent-history list: dedupes and
 * caps at {@link MAX_SEARCH_HISTORY}. Empty terms are ignored.
 */
export function pushSearchHistory(
  history: readonly string[],
  pattern: string,
  max = MAX_SEARCH_HISTORY,
): string[] {
  const list = history.filter((entry) => entry !== "").slice(0, Math.max(0, max));
  if (pattern === "" || max <= 0) return list;
  return [pattern, ...list.filter((entry) => entry !== pattern)].slice(0, max);
}

/** Basename (last path segment) for a repository-relative path. */
export function pathBasename(path: string): string {
  const idx = path.lastIndexOf("/");
  return idx === -1 ? path : path.slice(idx + 1);
}

/** Directory portion for a repository-relative path ("" at the root). */
export function pathDirname(path: string): string {
  const idx = path.lastIndexOf("/");
  return idx === -1 ? "" : path.slice(0, idx);
}
