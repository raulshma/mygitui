/**
 * History lane index structures — `LogIndex` and log filtering.
 *
 * Everything here is plain, synchronous and side-effect free (no runes, no
 * IPC) so it can be unit tested directly; the reactive wrapper lives in
 * `./history.svelte` and the UI in `$lib/components/panels/HistoryView`.
 */

import type { CommitInfo, GraphRow, LogFilter, LogPage } from "$lib/ipc/types";
import { dayToUnixSeconds } from "$lib/git/format";

// ---------------------------------------------------------------------------
// Filter state → LogFilter serialization
// ---------------------------------------------------------------------------

/** Editable filter-bar fields (strings, as typed; dates are `YYYY-MM-DD`). */
export interface HistoryFilterFields {
  text: string;
  /** When true, `text` is a regex (M9). */
  regex: boolean;
  author: string;
  path: string;
  after: string;
  before: string;
  /** Pickaxe -S: patches must add or remove this string (M10). */
  pickaxe: string;
  /**
   * Pickaxe -G: patches must match this regex (M12). Optional (default "")
   * so persisted older filter literals stay type-compatible.
   */
  pickaxeRegex?: string;
  /**
   * Branch scope (backend `LogFilter.refs` walk roots): `""` = all branches
   * + HEAD (backend default), `"HEAD"` = the checked-out branch, otherwise
   * a branch name (the walk starts at that ref only). Git cannot create a
   * branch literally named "HEAD", so the sentinel is unambiguous.
   * Optional (default "") so persisted older filter literals stay
   * type-compatible.
   */
  scopeRef?: string;
  // --- History filter parity batch 1 (task 1.13) ---------------------------
  // All optional (default unset/false/"all") so persisted older filter
  // literals stay type-compatible, exactly like `pickaxeRegex`/`scopeRef`.
  /** `--first-parent`: follow only the first-parent chain from each root. */
  firstParent?: boolean;
  /** Merge-commit filter (`--merges`/`--no-merges`); "all" = no filter. */
  mergeMode?: HistoryMergeMode;
  /**
   * `^ref` exclusions as typed (comma/newline separated, optional leading
   * `^` per entry): commits reachable from these refs are hidden.
   */
  excludeRefs?: string;
  /**
   * Convenience range `A..B` / `A...B` as typed. Applied on Submit
   * (Enter/blur) by HistoryView — see `parseLogRange`; `toLogFilter`
   * converts it into `refs` roots + `exclude_refs` entries. A range
   * supersedes `scopeRef` for the walk roots while both are set.
   */
  range?: string;
  /**
   * Merge-base sha resolved by HistoryView when a symmetric `A...B` range
   * is submitted (`repo_merge_base` IPC); `toLogFilter` hides it as an
   * exclusion. Persisted with the range — resubmitting the range
   * re-resolves it when the refs have moved since.
   */
  rangeBaseSha?: string;
  /** `--invert-grep`: show commits NOT matching `text`/`regex`. */
  invertGrep?: boolean;
  /** `--committer`: substring on the committer's `Name <email>`. */
  committer?: string;
  /**
   * Date bounds compare against the author time instead of the committer
   * time (the default, matching git's `--since`/`--until`).
   */
  authorDate?: boolean;
  /** `-i` for regex text search (no effect in substring mode). */
  regexCaseInsensitive?: boolean;
}

/**
 * The merge-commit filter's value domain, derived from the generated
 * backend type (`LogFilter.merge_mode`), so the FE never hand-mirrors the
 * Rust enum: "all" | "merges" | "no_merges".
 */
export type HistoryMergeMode = NonNullable<LogFilter["merge_mode"]>;

export const EMPTY_FILTER: HistoryFilterFields = {
  text: "",
  regex: false,
  author: "",
  path: "",
  after: "",
  before: "",
  pickaxe: "",
  pickaxeRegex: "",
  scopeRef: "",
  firstParent: false,
  mergeMode: "all",
  excludeRefs: "",
  range: "",
  rangeBaseSha: "",
  invertGrep: false,
  committer: "",
  authorDate: false,
  regexCaseInsensitive: false,
};

/**
 * Splits the path filter field into its pathspec list — comma and/or
 * newline separated entries, trimmed, empties dropped. `""` → `[]`.
 */
export function parsePathsFilter(raw: string): string[] {
  return raw
    .split(/[\n,]/)
    .map((part) => part.trim())
    .filter((part) => part !== "");
}

/**
 * Splits the exclude-refs field into its ref list (comma/newline separated,
 * trimmed, empties dropped). A leading `^` per entry is accepted and
 * stripped — `^main` and `main` both mean "hide main's reachable set".
 */
export function parseRefList(raw: string): string[] {
  return parsePathsFilter(raw)
    .map((part) => (part.startsWith("^") ? part.slice(1).trim() : part))
    .filter((part) => part !== "");
}

/** A parsed `A..B` / `A...B` range input (task 1.13). */
export interface ParsedLogRange {
  /** Left side (an empty side defaults to HEAD, git-style). */
  a: string;
  /** Right side (an empty side defaults to HEAD, git-style). */
  b: string;
  /** True for `A...B` (symmetric difference), false for `A..B`. */
  symmetric: boolean;
}

/**
 * Parses a range input: `A..B` → `{a, b, symmetric: false}`, `A...B` →
 * `{..., symmetric: true}`. Plain text without `..` is not a range
 * (`null`); an empty side means HEAD (git semantics: `..B` = HEAD..B,
 * `A..` = A..HEAD). Conversion into roots/exclusions lives in
 * `toLogFilter` (two-dot hides A and roots at B; three-dot roots at both
 * sides and hides the merge base HistoryView resolved via
 * `repo_merge_base` into `rangeBaseSha`).
 */
export function parseLogRange(raw: string): ParsedLogRange | null {
  const text = raw.trim();
  if (text === "") return null;
  const three = text.indexOf("...");
  if (three >= 0) {
    return {
      a: text.slice(0, three).trim() || "HEAD",
      b: text.slice(three + 3).trim() || "HEAD",
      symmetric: true,
    };
  }
  const two = text.indexOf("..");
  if (two >= 0) {
    return {
      a: text.slice(0, two).trim() || "HEAD",
      b: text.slice(two + 2).trim() || "HEAD",
      symmetric: false,
    };
  }
  return null;
}

/**
 * Inline regex check for the filter popover (task 1.13): returns an error
 * message, or `null` when `pattern` is valid syntax for the BACKEND Rust
 * `regex` engine (or empty). Two translations make the JS-side check
 * faithful instead of heuristic:
 *  - Rust-only `(?P<name>…)` groups are rewritten to the JS `(?<name>…)`
 *    spelling before compiling (JS rejects the `P` form outright);
 *  - constructs JS accepts but Rust rejects — lookahead/lookbehind,
 *    atomic groups, backreferences (incl. `\k<name>`) — are rejected up
 *    front by {@link rustUnsupportedRegexReason}, so they surface inline
 *    instead of as a backend stream error after the debounce restart.
 * The backend remains the final arbiter for anything subtler.
 */
export function regexSyntaxError(pattern: string): string | null {
  if (pattern === "") return null;
  const unsupported = rustUnsupportedRegexReason(pattern);
  if (unsupported !== null) return unsupported;
  try {
    new RegExp(pattern.replaceAll("(?P<", "(?<"));
    return null;
  } catch (err) {
    return err instanceof Error ? err.message : String(err);
  }
}

/**
 * The first construct in `pattern` that Rust's `regex` crate rejects but
 * JS accepts, or null. Scans outside character classes with escape
 * awareness. Named groups (`(?<name>…)`, `(?P<name>…)`) are supported by
 * both engines and pass.
 */
function rustUnsupportedRegexReason(pattern: string): string | null {
  let inClass = false;
  for (let i = 0; i < pattern.length; i++) {
    const ch = pattern[i]!;
    if (ch === "\\") {
      const next = pattern[i + 1];
      if (!inClass && next !== undefined && next >= "1" && next <= "9") {
        return `backreference \\${next} is not supported by the Rust regex engine`;
      }
      if (!inClass && next === "k" && pattern[i + 2] === "<") {
        return "named backreference \\k<…> is not supported by the Rust regex engine";
      }
      i++; // skip the escaped char (e.g. `\(` must not open a group)
      continue;
    }
    if (ch === "[") inClass = true;
    else if (ch === "]") inClass = false;
    else if (!inClass && ch === "(") {
      if (pattern.startsWith("?=", i + 1)) {
        return "lookahead (?=…) is not supported by the Rust regex engine";
      }
      if (pattern.startsWith("?!", i + 1)) {
        return "negative lookahead (?!…) is not supported by the Rust regex engine";
      }
      if (pattern.startsWith("?<=", i + 1)) {
        return "lookbehind (?<=…) is not supported by the Rust regex engine";
      }
      if (pattern.startsWith("?<!", i + 1)) {
        return "negative lookbehind (?<!…) is not supported by the Rust regex engine";
      }
      if (pattern.startsWith("?>", i + 1)) {
        return "atomic group (?>…) is not supported by the Rust regex engine";
      }
    }
  }
  return null;
}

/**
 * Serializes filter-bar fields into the exact backend `LogFilter` shape.
 * `refs` carries the branch scope (empty = all refs + HEAD, `["HEAD"]` =
 * the checked-out branch, `[name]` = that branch only); `follow` marks a
 * file-history walk (rename-following, single path — always unscoped).
 * `pickaxe_regex` is only emitted when set (keeps the serialized default
 * shape identical to the M10 contract, and `-S`/`-G` may both be present —
 * the backend intersects them).
 *
 * The path field accepts a comma/newline separated list (multi-pathspec
 * walk). A SINGLE path keeps the legacy `path` field byte-identical — that
 * is how rename-following (`follow`) keeps working. Two or more paths go
 * out as `paths` (`path` cleared): the backend ignores `follow` for a
 * multi-path walk — there is no single name to shift through renames.
 */
export function toLogFilter(
  fields: HistoryFilterFields,
  opts: { follow?: boolean; limit?: number } = {},
): LogFilter {
  const pickaxeRegex = fields.pickaxeRegex?.trim() || null;
  // File-history walks (follow) are single-path and never branch-scoped.
  const scopeRef = opts.follow ? "" : fields.scopeRef?.trim() || "";
  const paths = parsePathsFilter(fields.path);
  const singlePath = paths.length === 1 ? (paths[0] as string) : null;
  const limit =
    typeof opts.limit === "number" && Number.isFinite(opts.limit) && opts.limit > 0
      ? Math.round(opts.limit)
      : undefined;
  // --- Range conversion (task 1.13) --------------------------------------
  // `A..B`  = reachable from B but not A      -> roots [B],   hide [A]
  // `A...B` = both sides minus the merge base -> roots [A,B], hide [base]
  // The merge-base sha is resolved by HistoryView on submit (repo_merge_base
  // IPC) into `rangeBaseSha`; without one a symmetric range degrades to
  // roots [A,B] with only the plain exclusions hidden. A parsed range
  // supersedes the branch scope for the roots; file-history walks ignore
  // the range (like the scope) but still honour plain exclusions.
  const parsedRange = opts.follow ? null : parseLogRange(fields.range ?? "");
  const plainExcludes = parseRefList(fields.excludeRefs ?? "");
  let refs: string[];
  let excludeRefs: string[];
  if (parsedRange?.symmetric) {
    refs = [...new Set([parsedRange.a, parsedRange.b])];
    const base = fields.rangeBaseSha?.trim() || "";
    excludeRefs = [...plainExcludes, ...(base !== "" ? [base] : [])];
  } else if (parsedRange) {
    refs = [parsedRange.b];
    excludeRefs = [...plainExcludes, parsedRange.a];
  } else {
    refs = scopeRef === "" ? [] : [scopeRef];
    excludeRefs = plainExcludes;
  }
  excludeRefs = [...new Set(excludeRefs)];
  const committer = fields.committer?.trim() || null;
  const mergeMode = fields.mergeMode ?? "all";
  return {
    text: fields.text.trim() || null,
    regex: fields.regex,
    author: fields.author.trim() || null,
    path: singlePath,
    ...(paths.length > 1 ? { paths } : {}),
    after_unix: dayToUnixSeconds(fields.after, "start"),
    before_unix: dayToUnixSeconds(fields.before, "end"),
    refs,
    follow: opts.follow ?? false,
    pickaxe: fields.pickaxe.trim() || null,
    ...(pickaxeRegex !== null ? { pickaxe_regex: pickaxeRegex } : {}),
    ...(limit !== undefined ? { limit } : {}),
    // Task 1.13 batch-1 fields: emitted only when non-default, so the
    // default serialized shape stays byte-identical to the pre-1.13
    // contract asserted by the toLogFilter tests.
    ...(fields.firstParent ? { first_parent: true } : {}),
    ...(mergeMode !== "all" ? { merge_mode: mergeMode } : {}),
    ...(excludeRefs.length > 0 ? { exclude_refs: excludeRefs } : {}),
    ...(fields.invertGrep ? { invert_grep: true } : {}),
    ...(committer !== null ? { committer } : {}),
    ...(fields.authorDate ? { author_date: true } : {}),
    ...(fields.regexCaseInsensitive ? { regex_case_insensitive: true } : {}),
  };
}

// ---------------------------------------------------------------------------
// Incremental flatten cache
// ---------------------------------------------------------------------------

/** Cached flattened view: commits and their index-aligned graph rows. */
export interface FlatLog {
  commits: CommitInfo[];
  rows: GraphRow[];
}

/**
 * Incrementally flattened log — the store's derived-commits cache.
 *
 * `append` is strictly incremental (per-page pushes; the arrays are never
 * rebuilt), so appending is O(page size) regardless of log size: appending
 * 100 pages × 500 commits stays in the low-millisecond range (tested — the
 * hot path deliberately avoids hashing every sha; see the dedupe note).
 *
 * Dedupe: an incoming page may resend the tail of the previous one, so only
 * the head of each page is checked against the kept tail (plain string
 * compares). Anything duplicated deeper inside a page is a backend bug and
 * passes through.
 *
 * Rows are matched to commits by sha — index-aligned fast path, sha-map
 * fallback, synthesized single-lane row as last resort — so `rows[i]` always
 * corresponds to `commits[i]`.
 *
 * `indexOf`/`has` use a sha→index map that is materialized lazily on first
 * query and then extended incrementally, keeping `append` free of per-commit
 * hashing (50k `Map.set`s of 40-char shas cost ~12ms — more than the whole
 * append budget).
 */
export class LogIndex {
  /** Commits that can overlap at a page boundary (kept tail). */
  static readonly TAIL_SIZE = 16;
  /** How many leading commits of an incoming page to dedupe-check. */
  static readonly BOUNDARY_CHECK = 64;

  readonly commits: CommitInfo[] = [];
  readonly rows: GraphRow[] = [];
  #tail: string[] = [];
  #index: Map<string, number> | null = null;
  #indexedUpTo = 0;

  get size(): number {
    return this.commits.length;
  }

  /** Index of a sha in the flattened commit list, or -1. */
  indexOf(sha: string): number {
    return this.#ensureIndex().get(sha) ?? -1;
  }

  /** Whether the sha is already in the flattened list. */
  has(sha: string): boolean {
    return this.#ensureIndex().has(sha);
  }

  /** Appends one page; returns how many commits were actually added. */
  append(page: Pick<LogPage, "commits" | "rows">): number {
    const pageCommits = page.commits;
    const pageRows = page.rows;

    // Boundary dedupe (see class doc): skip the leading run of shas that
    // repeats the tail of the previous append.
    let skip = 0;
    const head = Math.min(LogIndex.BOUNDARY_CHECK, pageCommits.length);
    while (skip < head && this.#tail.includes(pageCommits[skip]?.sha ?? "")) {
      skip++;
    }

    let added: number;
    if (pageRows.length === pageCommits.length) {
      // Fast path — the backend contract aligns rows[i] with commits[i], so
      // bulk-append (spread push keeps this allocation-loop free; a per-
      // commit loop costs ~10× more on slow machines).
      if (skip === 0) {
        this.commits.push(...pageCommits);
        this.rows.push(...pageRows);
      } else {
        this.commits.push(...pageCommits.slice(skip));
        this.rows.push(...pageRows.slice(skip));
      }
      added = pageCommits.length - skip;
    } else {
      // Defensive slow path: rows missing/extra — match by sha, synthesize
      // a single-lane row when there is none for a commit.
      const bySha = new Map(pageRows.map((r) => [r.sha, r]));
      for (let i = skip; i < pageCommits.length; i++) {
        const commit = pageCommits[i] as CommitInfo;
        const row = bySha.get(commit.sha);
        this.commits.push(commit);
        this.rows.push(row ?? { sha: commit.sha, lane: 0, edges: [], lane_count: 1 });
      }
      added = pageCommits.length - skip;
    }

    const total = this.commits.length;
    this.#tail = this.commits
      .slice(Math.max(0, total - LogIndex.TAIL_SIZE), total)
      .map((c) => c.sha);
    return added;
  }

  /** Clears the cache (arrays keep their identity). */
  reset(): void {
    this.commits.length = 0;
    this.rows.length = 0;
    this.#tail = [];
    this.#index = null;
    this.#indexedUpTo = 0;
  }

  /** Materializes/extends the lazy sha→index map up to the current size. */
  #ensureIndex(): Map<string, number> {
    if (this.#index === null) this.#index = new Map();
    const index = this.#index;
    while (this.#indexedUpTo < this.commits.length) {
      index.set(
        (this.commits[this.#indexedUpTo] as CommitInfo).sha,
        this.#indexedUpTo,
      );
      this.#indexedUpTo++;
    }
    return index;
  }
}

// ---------------------------------------------------------------------------
// Restored-selection resolution
// ---------------------------------------------------------------------------

/** Outcome of the selection-restore machine (`resolveRestoredSelection`). */
export type RestoredSelection =
  /** The commit reached the loaded log at this row index. */
  | { kind: "resolved"; index: number }
  /** The stream may still deliver the commit — keep the selection parked. */
  | { kind: "pending" }
  /** The stream exhausted without the commit — drop the phantom selection. */
  | { kind: "dropped" };

/**
 * Pure decision core of the restored-selection machine: a hydrated
 * (per-root persisted) selection resolves once its commit reaches the loaded
 * log; a commit that never appears (outside the restored filter, gc'd, …)
 * is dropped ONLY once the stream has exhausted (`!loading && no buffered
 * pages`), so a still-arriving stream is never mistaken for "missing".
 *
 * Side effects stay with the caller: the store wraps this with the
 * page-release step (releasing buffered pages while the commit may sit
 * beyond the loaded window) and the view applies the view-state writes
 * (detail info, multi-select mirror, one-time scroll, phantom drop).
 */
export function resolveRestoredSelection(
  index: LogIndex,
  targetSha: string,
  streamExhausted: boolean,
): RestoredSelection {
  const at = index.indexOf(targetSha);
  if (at >= 0) return { kind: "resolved", index: at };
  return streamExhausted ? { kind: "dropped" } : { kind: "pending" };
}

// ---------------------------------------------------------------------------
// Selection parts: anchor range/single base + disjoint toggled set (task 1.15)
// ---------------------------------------------------------------------------

/**
 * The history multi-selection as two parts (all sha-owned, never row-index
 * owned, so a stream restart cannot repoint it at unclicked rows):
 *
 * - `baseShas` — the anchor selection: a plain click/keyboard move sets it
 *   to one sha, a shift-click/shift-arrow sets it to the anchor..target
 *   range in list order. This is the pre-1.15 behavior, unchanged.
 * - `toggledShas` — disjoint commits toggled on top of the base with
 *   Ctrl/Cmd-click (or Ctrl/Cmd+arrow/Space). Session-only by design: the
 *   persisted prefs (`historyPrefs`) store the single primary
 *   `selectedSha`, never this set, so a disjoint pick set does not survive
 *   a relaunch while the primary selection still does.
 *
 * Precedence (pinned by tests):
 * - A plain selection or a shift-range REPLACES the whole selection —
 *   `toggledShas` is cleared (see `singleSelection`/`rangeSelection`).
 * - A toggle operates on the EFFECTIVE selection: toggling a sha that is
 *   currently selected (base member or toggled member) removes it;
 *   toggling an unselected sha adds it to `toggledShas`. Re-toggling a
 *   removed range member therefore adds it back via the toggled set.
 *
 * Invariant: `baseShas` and `toggledShas` are disjoint; every constructor
 * below maintains it, and `toggleSelectionSha` tolerates (and repairs) an
 * overlapping input by removing the sha from both parts.
 */
export interface HistorySelectionParts {
  /** Anchor range/single selection, list order. */
  baseShas: string[];
  /** Ctrl/Cmd-toggled disjoint additions (session-only, never persisted). */
  toggledShas: ReadonlySet<string>;
}

/** A plain single pick: base = [sha], no disjoint toggles. */
export function singleSelection(sha: string): HistorySelectionParts {
  return { baseShas: [sha], toggledShas: new Set() };
}

/**
 * A shift-range pick (`shas` in list order): REPLACES any toggled set —
 * the range is the whole selection afterwards.
 */
export function rangeSelection(shas: readonly string[]): HistorySelectionParts {
  return { baseShas: [...shas], toggledShas: new Set() };
}

/** True when `sha` is in the effective selection (base ∪ toggled). */
export function selectionContains(parts: HistorySelectionParts, sha: string): boolean {
  return parts.toggledShas.has(sha) || parts.baseShas.includes(sha);
}

/**
 * Toggles one sha in the effective selection (Ctrl/Cmd-click semantics):
 * selected → removed from whichever part holds it (a range member leaves
 * the base, a disjoint toggle leaves the set); unselected → added to the
 * toggled set. Never mutates the input.
 */
export function toggleSelectionSha(
  parts: HistorySelectionParts,
  sha: string,
): HistorySelectionParts {
  if (selectionContains(parts, sha)) {
    const toggledShas = new Set(parts.toggledShas);
    toggledShas.delete(sha);
    return { baseShas: parts.baseShas.filter((s) => s !== sha), toggledShas };
  }
  const toggledShas = new Set(parts.toggledShas);
  toggledShas.add(sha);
  return { baseShas: [...parts.baseShas], toggledShas };
}

/**
 * The effective selection (base ∪ toggled) in loaded-list order:
 * `indexOf` maps a sha to its row index in the currently loaded log
 * (-1 when absent). Known shas sort ascending by that index regardless of
 * the order they were clicked in; shas outside the loaded window keep
 * their relative order at the end (consumers such as
 * `orderForCherryPick` drop those). Duplicates across parts collapse.
 */
export function effectiveSelectionShas(
  baseShas: readonly string[],
  toggledShas: ReadonlySet<string>,
  indexOf: (sha: string) => number,
): string[] {
  const seen = new Set<string>();
  const union: string[] = [];
  for (const sha of baseShas) {
    if (!seen.has(sha)) {
      seen.add(sha);
      union.push(sha);
    }
  }
  for (const sha of toggledShas) {
    if (!seen.has(sha)) {
      seen.add(sha);
      union.push(sha);
    }
  }
  const rank = (sha: string): number => {
    const at = indexOf(sha);
    return at >= 0 ? at : Number.POSITIVE_INFINITY;
  };
  // Array#sort is stable, so unknown shas keep base-then-toggled order.
  union.sort((a, b) => rank(a) - rank(b));
  return union;
}

// ---------------------------------------------------------------------------
// Jump-to-commit resolution (task 1.15; palette `history.jump-to-sha`)
// ---------------------------------------------------------------------------

/** True when `value` looks like a (full or short) hex sha — 4..40 chars. */
export function isShaLike(value: string): boolean {
  return /^[0-9a-f]{4,40}$/i.test(value);
}

/**
 * Outcome of resolving one "Go to commit" input:
 * - `resolved` — a loaded commit (exact sha, unique short-sha prefix, or a
 *   branch/tag/ref name); select + scroll to it.
 * - `parked` — a full 40-char sha that has not reached the loaded log yet;
 *   the caller parks it on the reveal machine (selects on delivery).
 * - `needsRefs` — refs were not consulted yet (`refs === null`); the
 *   caller fetches the ref list and retries. This preserves the historic
 *   precedence: refs are checked BEFORE the parked-full-sha fallback.
 * - `error` — inline failure message (empty input, ambiguous short sha,
 *   or no match); never a toast.
 */
export type JumpResolution =
  | { kind: "resolved"; sha: string }
  | { kind: "parked"; sha: string }
  | { kind: "needsRefs" }
  | { kind: "error"; message: string };

/**
 * Pure core of the header "Go to commit" field (extracted from the
 * palette-only jump bar): resolution order is exact loaded sha → unique
 * short-sha prefix among the loaded commits → ref name (branch/tag/remote,
 * short or fully qualified; `refs === null` means "not fetched yet") →
 * a 40-char sha the stream has not reached yet (parked) → inline error.
 *
 * All matching is case-insensitive; resolved shas keep the casing of the
 * loaded commit / ref target as stored.
 */
export function resolveJumpTarget(
  rawInput: string,
  loaded: readonly (string | Pick<CommitInfo, "sha">)[],
  refs: ReadonlyArray<readonly [string, string]> | null,
): JumpResolution {
  const raw = rawInput.trim();
  if (raw === "") {
    return { kind: "error", message: "Enter a sha, branch, or tag" };
  }
  const needle = raw.toLowerCase();
  // Only hex IDs can match a Git commit. Count prefixes in one pass,
  // keeping exact matches ahead of any earlier ambiguous prefixes.
  if (isShaLike(needle) || /^[0-9a-f]{64}$/.test(needle)) {
    let count = 0;
    let match = "";
    for (const entry of loaded) {
      const sha = typeof entry === "string" ? entry : entry.sha;
      if (sha.slice(0, needle.length).toLowerCase() !== needle) continue;
      if (sha.length === needle.length) return { kind: "resolved", sha };
      match = sha;
      count++;
    }
    if (count === 1) return { kind: "resolved", sha: match };
    if (count > 1) {
      return {
        kind: "error",
        message: `${count} commits share this short sha — enter more characters`,
      };
    }
  }
  if (refs === null) return { kind: "needsRefs" };
  const refHit =
    refs.find(([name]) => name.toLowerCase() === needle) ??
    refs.find(
      ([name]) =>
        name.toLowerCase() === `refs/heads/${needle}` ||
        name.toLowerCase() === `refs/tags/${needle}` ||
        name.toLowerCase() === `refs/remotes/${needle}`,
    );
  if (refHit !== undefined) return { kind: "resolved", sha: refHit[1] };
  if (needle.length === 40 && isShaLike(needle)) {
    return { kind: "parked", sha: needle };
  }
  return {
    kind: "error",
    message: `No commit, branch, or tag matches “${raw}”`,
  };
}
