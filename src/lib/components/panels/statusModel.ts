/**
 * Pure logic for the working-copy StatusPanel (no runes, no DOM).
 *
 * Everything testable about the panel lives here: the section classifier
 * (one entry can appear in Staged Changes and Changes), the path splitter, the
 * change-kind letter/color map, the prebuilt search index and the
 * substring filter that must stay under a frame on 10k entries.
 *
 * Section semantics (mirrors VS Code's two source-control groups):
 *   - Staged Changes: `index` side is a real change.
 *   - Changes: `worktree` side changed, the path is untracked, or either
 *              status side is conflicted.
 *   - Ignored: ignored entries only (`ignored` on a status side, no real
 *              change anywhere). The engine always sends them; the panel
 *              renders this group only behind its persisted show-toggle,
 *              and they never count as changes.
 */

import type {
  ChangeKind,
  DiffSide,
  RepoStatus,
  StatusEntry,
  SubmoduleInfo,
} from "$lib/ipc/types";
import { compareNames } from "./fileTreeModel";

export type SectionId = "staged" | "changes" | "ignored";

/**
 * Which working-copy comparison a diff pane shows (VSCode semantics):
 * `staged` rows compare HEAD→index, `unstaged` rows compare index→worktree.
 */
export type DiffScope = "staged" | "unstaged";

/**
 * The IPC diff sides a scope streams: staged scope = HEAD vs index (what
 * `git diff --cached` shows), unstaged scope = index vs worktree (what plain
 * `git diff` shows). When nothing is staged, index == HEAD, so the unstaged
 * view equals the old head→worktree one.
 */
export function diffScopeSides(
  scope: DiffScope,
): { oldSide: DiffSide; newSide: DiffSide } {
  return scope === "staged"
    ? { oldSide: "head", newSide: "index" }
    : { oldSide: "index", newSide: "worktree" };
}

/** Diff scope for a status row's section (staged group vs changes group). */
export function diffScopeForSection(section: SectionId): DiffScope {
  return section === "staged" ? "staged" : "unstaged";
}

/**
 * Diff scope for an entry opened without a section (auto-open, prev/next,
 * the file workspace). A staged-only change (index differs, worktree clean)
 * has nothing on the unstaged side — its diff lives entirely in HEAD→index,
 * so it opens staged; everything else opens unstaged (the default that
 * equals the old head→worktree view when the index is clean).
 */
export function diffScopeForEntry(entry: StatusEntry): DiffScope {
  return entry.worktree === "unmodified" && entry.index !== "unmodified"
    ? "staged"
    : "unstaged";
}

/**
 * Hunk-level actions offered for `entry` viewed at `scope`. Both sides of the
 * pair mirror the backend's selection engine: "stage" hunks are computed from
 * index→workdir, "unstage" hunks from HEAD→index, and hunk *discard* always
 * operates on index→workdir hunks — so it is only offered in the unstaged
 * scope.
 */
export function diffHunkActions(
  entry: StatusEntry,
  scope: DiffScope,
): { staging: "stage" | "unstage" | undefined; discard: boolean } {
  // Conflicted paths cannot be staged from a diff (unmerged index entries);
  // they open in the conflict editor anyway.
  if (entry.index === "conflicted" || entry.worktree === "conflicted") {
    return { staging: undefined, discard: false };
  }
  // Ignored paths have no diff on either side and are never staged.
  if (entry.index === "ignored" || entry.worktree === "ignored") {
    return { staging: undefined, discard: false };
  }
  if (scope === "staged") {
    // HEAD→index hunks pair with the unstage direction. Hunk discard stays
    // off: the backend's discard engine reads index→workdir hunks, which the
    // staged view does not show.
    return { staging: "unstage", discard: false };
  }
  // Untracked workdir files: whole-file discard has a dedicated path (the
  // file is deleted); hunk surgery would only empty it.
  const untracked = entry.index === "untracked" || entry.worktree === "untracked";
  return { staging: "stage", discard: !untracked };
}

/** VS Code displays the index group above the working tree group; the
 *  opt-in Ignored group sits last. */
export const SECTION_ORDER: readonly SectionId[] = [
  "staged",
  "changes",
  "ignored",
];

/** VSCode source-control wording. */
export const SECTION_LABELS: Record<SectionId, string> = {
  staged: "Staged Changes",
  changes: "Changes",
  ignored: "Ignored",
};

/** Kinds that count as a change on a status side (drives both groups).
 *  `typechanged` (file ↔ symlink/gitlink) is a real change like `modified`;
 *  `ignored`/`unmodified`/`untracked` never are (untracked is handled
 *  separately in the classifier). */
const CHANGE_KINDS: ReadonlySet<ChangeKind> = new Set([
  "added",
  "deleted",
  "modified",
  "renamed",
  "copied",
  "typechanged",
]);

/** One rendered row: an entry placed into one or both status sections. */
export interface StatusRow {
  /** `${section}:${path}` or `${prefix}:${section}:${path}` — unique. */
  key: string;
  section: SectionId;
  entry: StatusEntry;
  /** The side's kind that put this entry into this section. */
  kind: ChangeKind;
  /** Directory portion of the path ("" when the file is at the root). */
  dir: string;
  /** Final path segment (the bolded basename). */
  base: string;
  /** Lowercased `path` (+ `old_path`) — the prebuilt search index. */
  search: string;
  /** Submodule path if this row belongs to a submodule. */
  submodulePath?: string;
}

/** Search index built once per status snapshot (not per keystroke). */
export interface StatusIndex {
  /** All rows in section order. */
  rows: StatusRow[];
  bySection: Record<SectionId, StatusRow[]>;
  /** Total rows across sections (an entry in two sections counts twice). */
  total: number;
}

/** A section ready to render (already filtered). */
export interface StatusSectionView {
  id: SectionId;
  label: string;
  rows: StatusRow[];
}

/**
 * Classifies one entry into its sections, in SECTION_ORDER order.
 * `unmodified` sides never produce a section; an `ignored` side lands the
 * entry in the Ignored group only when nothing else classified it (an
 * ignored path never carries a real change, so this is just defensive).
 */
export function classifyEntry(entry: StatusEntry): SectionId[] {
  const sections: SectionId[] = [];
  const { index, worktree } = entry;
  if (CHANGE_KINDS.has(index)) sections.push("staged");
  if (
    index === "conflicted" ||
    worktree === "conflicted" ||
    CHANGE_KINDS.has(worktree) ||
    index === "untracked" ||
    worktree === "untracked"
  ) {
    sections.push("changes");
  }
  if (
    sections.length === 0 &&
    (index === "ignored" || worktree === "ignored")
  ) {
    sections.push("ignored");
  }
  return sections;
}

/** Splits a repo path into `{dir, base}` on `/` or `\` (dir "" at root). */
export function splitPath(path: string): { dir: string; base: string } {
  const cut = Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"));
  if (cut === -1) return { dir: "", base: path };
  return { dir: path.slice(0, cut + 1), base: path.slice(cut + 1) };
}

/** One-character change-kind letter (A/M/D/R/C/T/U, `!` for conflicts). */
export function kindLetter(kind: ChangeKind): string {
  switch (kind) {
    case "added":
      return "A";
    case "deleted":
      return "D";
    case "modified":
      return "M";
    case "renamed":
      return "R";
    case "copied":
      return "C";
    case "typechanged":
      return "T";
    case "untracked":
      return "U";
    case "conflicted":
      return "!";
    default:
      return "·";
  }
}

/** CSS modifier class for a change kind (colors live in StatusPanel.svelte). */
export function kindClass(kind: ChangeKind): string {
  switch (kind) {
    case "added":
      return "k-added";
    case "deleted":
      return "k-deleted";
    case "renamed":
      return "k-renamed";
    case "copied":
      return "k-renamed";
    case "typechanged":
      return "k-modified";
    case "untracked":
      return "k-untracked";
    case "conflicted":
      return "k-conflicted";
    case "ignored":
      return "k-ignored";
    default:
      return "k-modified";
  }
}

/** Human-readable change-kind label (row tooltips / screen readers). */
export function kindLabel(kind: ChangeKind): string {
  switch (kind) {
    case "added":
      return "Added";
    case "deleted":
      return "Deleted";
    case "modified":
      return "Modified";
    case "renamed":
      return "Renamed";
    case "copied":
      return "Copied";
    case "typechanged":
      return "Typechanged";
    case "untracked":
      return "Untracked";
    case "conflicted":
      return "Conflicted";
    case "ignored":
      return "Ignored";
    default:
      return "Unmodified";
  }
}

/** Minimal submodule shape the compact display helpers need. */
export interface SubmoduleState {
  initialized: boolean;
  status: string;
}

/** How a submodule should read inside a dense source-control row. */
export interface SubmoduleDisplay {
  /** Compact tag ("" when clean). */
  tag: string;
  /** Full sentence for tooltips / the submodule panel. */
  detail: string;
  tone: "clean" | "dirty" | "danger";
}

/** Short, VSCode-like wording for git's submodule status string. */
function shortenSubmoduleStatus(status: string): string {
  return status
    .split(" / ")
    .map((part) => {
      switch (part) {
        case "modified content":
          return "modified";
        case "untracked content":
          return "untracked";
        default:
          return part;
      }
    })
    .join(" · ");
}

/**
 * Maps a `SubmoduleInfo` to compact display text. Uninitialized modules are
 * reported before `status`: `submodules_impl` cannot open them, so its
 * "broken" marker would otherwise read as an error instead of "not
 * initialized".
 */
export function submoduleDisplay(info: SubmoduleState): SubmoduleDisplay {
  if (!info.initialized) {
    return {
      tag: "not initialized",
      detail: "Submodule is not initialized",
      tone: "danger",
    };
  }
  const status = info.status.trim();
  if (status === "broken") {
    return { tag: "broken", detail: "Submodule cannot be opened", tone: "danger" };
  }
  if (status === "") {
    return { tag: "", detail: "Up to date", tone: "clean" };
  }
  return {
    tag: shortenSubmoduleStatus(status),
    detail: status,
    tone: "dirty",
  };
}

/** Whether a submodule needs a row in the source-control list. */
export function submoduleNeedsAttention(info: SubmoduleState): boolean {
  return !info.initialized || info.status.trim() !== "";
}

/** Summarizes change counts for a repo/submodule. */
export function submoduleChangeCounts(status: RepoStatus | null): {
  staged: number;
  changes: number;
  total: number;
} {
  if (!status) return { staged: 0, changes: 0, total: 0 };
  let staged = 0;
  let changes = 0;
  for (const entry of status.entries) {
    const sections = classifyEntry(entry);
    if (sections.includes("staged")) staged += 1;
    if (sections.includes("changes")) changes += 1;
  }
  return { staged, changes, total: staged + changes };
}

/** Computes a human-readable branch/head label for a submodule. */
export function submoduleBranchLabel(
  info: SubmoduleInfo,
  status: RepoStatus | null,
): string {
  if (!info.initialized) return "not initialized";
  if (status?.branch) return status.branch;
  if (status?.detached) {
    const sha = status.head ?? info.head_sha ?? info.recorded_sha;
    return sha ? `detached at ${sha.slice(0, 7)}` : "detached";
  }
  if (status?.head) return status.head.slice(0, 7);
  if (info.head_sha) return info.head_sha.slice(0, 7);
  if (info.recorded_sha) return info.recorded_sha.slice(0, 7);
  return "clean";
}

/** Side kind that represents `entry` inside `section` (letter/color source). */
function rowKind(entry: StatusEntry, section: SectionId): ChangeKind {
  if (section === "staged") return entry.index;
  if (section === "ignored") return "ignored";
  if (entry.index === "conflicted" || entry.worktree === "conflicted") {
    return "conflicted";
  }
  if (entry.worktree !== "unmodified" && entry.worktree !== "ignored") {
    return entry.worktree;
  }
  return entry.index === "untracked" ? "untracked" : entry.worktree;
}

/**
 * Builds the per-status search index: one row per (entry, section) pair,
 * precomputing lowercase search text so filtering is a substring scan.
 */
export function buildStatusIndex(
  entries: readonly StatusEntry[],
  keyPrefix?: string,
  submodulePath?: string,
): StatusIndex {
  const bySection: Record<SectionId, StatusRow[]> = {
    staged: [],
    changes: [],
    ignored: [],
  };
  let total = 0;
  for (const entry of entries) {
    const { dir, base } = splitPath(entry.path);
    const search = (
      entry.old_path ? `${entry.path} ${entry.old_path}` : entry.path
    ).toLowerCase();
    for (const section of classifyEntry(entry)) {
      const key = keyPrefix
        ? `${keyPrefix}:${section}:${entry.path}`
        : `${section}:${entry.path}`;
      bySection[section].push({
        key,
        section,
        entry,
        kind: rowKind(entry, section),
        dir,
        base,
        search,
        submodulePath,
      });
      total += 1;
    }
  }
  const rows: StatusRow[] = [];
  for (const section of SECTION_ORDER) rows.push(...bySection[section]);
  return { rows, bySection, total };
}

/**
 * Filters the index to renderable sections. Case-insensitive substring over
 * the prebuilt lowercase index (path + old_path); an empty needle returns
 * everything. Single pass, no allocations beyond the result rows.
 *
 * Extended (tasks 1.3/1.4) with an options bag: a match `mode`
 * (substring/fuzzy/regex), a set of kind chips filtering by either status
 * side, and — via {@link filterSectionsDetailed} — the regex error state.
 * The two-argument behaviour is unchanged: substring, index order, and the
 * all-rows identity fast path for an empty needle with no kind chips.
 */
export function filterSections(
  index: StatusIndex,
  needle: string,
  options?: StatusFilterOptions,
): StatusSectionView[] {
  return filterSectionsDetailed(index, needle, options).sections;
}

// ---------------------------------------------------------------------------
// Richer filtering (task 1.4): match modes + kind chips
// ---------------------------------------------------------------------------

/** How the filter needle is matched against the prebuilt search text. */
export type StatusFilterMode = "substring" | "fuzzy" | "regex";

/** Every selectable match mode, in UI order. */
export const STATUS_FILTER_MODES: readonly StatusFilterMode[] = [
  "substring",
  "fuzzy",
  "regex",
];

/**
 * Change-kind chips offered next to the filter. `copied` rides the Renamed
 * chip and `typechanged` the Modified chip (the same normalization the
 * Files-panel badges use); `ignored`/`unmodified` have no chip.
 */
export type StatusKindFilter =
  | "added"
  | "modified"
  | "deleted"
  | "renamed"
  | "untracked"
  | "conflicted";

/** Every kind chip, in UI / sort order. */
export const STATUS_KIND_FILTERS: readonly StatusKindFilter[] = [
  "added",
  "modified",
  "deleted",
  "renamed",
  "untracked",
  "conflicted",
];

/** Options for {@link filterSections} / {@link filterSectionsDetailed}. */
export interface StatusFilterOptions {
  /** Match mode (default `substring` — the historical behaviour). */
  mode?: StatusFilterMode;
  /**
   * Kind chips to keep (either status side matches). Empty/absent keeps
   * every kind. Message order is irrelevant.
   */
  kinds?: ReadonlySet<StatusKindFilter> | readonly StatusKindFilter[];
}

/** Filter result plus the inline regex error, when there is one. */
export interface FilterSectionsResult {
  sections: StatusSectionView[];
  /** Non-null only for an uncompilable regex needle; sections is then []. */
  error: string | null;
}

const NO_KINDS: ReadonlySet<StatusKindFilter> = new Set();

/** Chip kind for one raw status side, or null when no chip covers it. */
function kindFilterOf(kind: ChangeKind): StatusKindFilter | null {
  switch (kind) {
    case "added":
      return "added";
    case "deleted":
      return "deleted";
    case "modified":
    case "typechanged":
      return "modified";
    case "renamed":
    case "copied":
      return "renamed";
    case "untracked":
      return "untracked";
    case "conflicted":
      return "conflicted";
    default:
      return null;
  }
}

/**
 * Whether either side of `entry` (index or worktree) carries one of the
 * selected chip kinds. An empty set matches everything (no chip filter).
 */
export function entryMatchesKindFilter(
  entry: StatusEntry,
  kinds: ReadonlySet<StatusKindFilter>,
): boolean {
  if (kinds.size === 0) return true;
  const indexKind = kindFilterOf(entry.index);
  if (indexKind !== null && kinds.has(indexKind)) return true;
  const worktreeKind = kindFilterOf(entry.worktree);
  return worktreeKind !== null && kinds.has(worktreeKind);
}

const FUZZY_BOUNDARY_CHARS: ReadonlySet<string> = new Set([
  "/",
  "\\",
  "-",
  "_",
  ".",
  " ",
]);

/**
 * Fuzzy subsequence score of `needle` against `search` (both expected
 * lowercase — `StatusRow.search` is prebuilt lowercase and callers
 * lowercase the needle once). `null` when `needle` is not a subsequence.
 * Scoring: +10 per matched char, +15 at a word boundary (start of string
 * or after `/ - _ .` / space), +12 for a consecutive match, −1 per skipped
 * char (capped at 10 per gap), +50 when the needle occurs verbatim. Small
 * and allocation-free so a 10k-row scan stays inside the frame budget.
 */
export function fuzzyScore(search: string, needle: string): number | null {
  if (needle === "") return 0;
  let score = 0;
  let cursor = 0;
  let prev = -2;
  for (let n = 0; n < needle.length; n++) {
    const idx = search.indexOf(needle[n]!, cursor);
    if (idx === -1) return null;
    score += 10;
    if (idx === 0 || FUZZY_BOUNDARY_CHARS.has(search[idx - 1]!)) score += 15;
    if (idx === prev + 1) score += 12;
    if (prev >= 0) score -= Math.min(10, idx - prev - 1);
    prev = idx;
    cursor = idx + 1;
  }
  if (search.indexOf(needle) !== -1) score += 50;
  return score;
}

/** Codepoint comparison (git's byte order for ASCII paths). */
function cmpStr(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

/**
 * Filters the index to renderable sections with the match modes and kind
 * chips of {@link StatusFilterOptions}.
 *
 * - substring: the historical prebuilt-index scan, order preserved.
 * - fuzzy: subsequence gate via {@link fuzzyScore}; rows are ranked by
 *   score (descending), ties broken by path, so the best match leads.
 * - regex: `new RegExp(needle, "i")` over the search text, compiled once.
 *   An invalid pattern yields `error` (message for the inline hint) and no
 *   sections — never a throw.
 * - kinds: either-side chip test on the entry (see
 *   {@link entryMatchesKindFilter}); applies in every mode, needle or not.
 *
 * With no needle and no kinds this is the identity (the index's own row
 * arrays, no copy) in every mode.
 */
export function filterSectionsDetailed(
  index: StatusIndex,
  needle: string,
  options?: StatusFilterOptions,
): FilterSectionsResult {
  const mode = options?.mode ?? "substring";
  const kinds = options?.kinds ? new Set(options.kinds) : NO_KINDS;
  const raw = needle.trim();
  const q = raw.toLowerCase();
  let regex: RegExp | null = null;
  if (mode === "regex" && raw !== "") {
    try {
      regex = new RegExp(raw, "i");
    } catch (err) {
      return {
        sections: [],
        error: `Invalid regex: ${err instanceof Error ? err.message : String(err)}`,
      };
    }
  }
  const out: StatusSectionView[] = [];
  for (const id of SECTION_ORDER) {
    const all = index.bySection[id];
    if (all.length === 0) continue;
    let rows: StatusRow[];
    if (kinds.size === 0 && q === "") {
      rows = all;
    } else if (mode === "fuzzy" && q !== "") {
      const scored: Array<{ row: StatusRow; score: number }> = [];
      for (const row of all) {
        if (kinds.size > 0 && !entryMatchesKindFilter(row.entry, kinds)) {
          continue;
        }
        const score = fuzzyScore(row.search, q);
        if (score !== null) scored.push({ row, score });
      }
      scored.sort(
        (a, b) =>
          b.score - a.score || cmpStr(a.row.entry.path, b.row.entry.path),
      );
      rows = scored.map((s) => s.row);
    } else {
      rows = all.filter((row) => {
        if (kinds.size > 0 && !entryMatchesKindFilter(row.entry, kinds)) {
          return false;
        }
        if (q === "") return true;
        return regex !== null
          ? regex.test(row.search)
          : row.search.indexOf(q) !== -1;
      });
    }
    if (rows.length === 0) continue;
    out.push({ id, label: SECTION_LABELS[id], rows });
  }
  return { sections: out, error: null };
}

// ---------------------------------------------------------------------------
// Sorting (task 1.3)
// ---------------------------------------------------------------------------

/** Row ordering offered by the Status header sort select. */
export type StatusSortMode = "path" | "status" | "name";

/** Every selectable sort mode, in UI order. */
export const STATUS_SORT_MODES: readonly StatusSortMode[] = [
  "path",
  "status",
  "name",
];

/**
 * Rank of a row kind under the `status` sort: added, deleted, modified
 * (typechanged with it), renamed (copied with it), untracked, conflicted,
 * then anything else (ignored/unmodified). Task order, verbatim.
 */
const KIND_RANKS: Partial<Record<ChangeKind, number>> = {
  added: 0,
  deleted: 1,
  modified: 2,
  typechanged: 2,
  renamed: 3,
  copied: 3,
  untracked: 4,
  conflicted: 5,
};

/** Sort rank of a raw change kind under the `status` sort (see KIND_RANKS). */
export function statusKindRank(kind: ChangeKind): number {
  return KIND_RANKS[kind] ?? 6;
}

/**
 * Returns a sorted copy of `rows` (input order untouched; sort is stable).
 * `path` is the full repo path in codepoint order (git's own order — the
 * order snapshots already arrive in); `name` is the basename in the Files
 * panel's natural case-insensitive order, ties by full path; `status`
 * groups by {@link statusKindRank} of the row's section-side kind, ties by
 * path.
 */
export function sortStatusRows(
  rows: readonly StatusRow[],
  mode: StatusSortMode,
): StatusRow[] {
  const out = [...rows];
  if (mode === "path") {
    out.sort(
      (a, b) =>
        cmpStr(a.entry.path, b.entry.path) ||
        cmpStr(a.entry.old_path ?? "", b.entry.old_path ?? ""),
    );
  } else if (mode === "name") {
    out.sort(
      (a, b) =>
        compareNames(a.base, b.base) || cmpStr(a.entry.path, b.entry.path),
    );
  } else {
    out.sort(
      (a, b) =>
        statusKindRank(a.kind) - statusKindRank(b.kind) ||
        cmpStr(a.entry.path, b.entry.path),
    );
  }
  return out;
}

// ---------------------------------------------------------------------------
// Folder-tree grouping (task 1.3)
// ---------------------------------------------------------------------------

/** One file inside a grouped section (rendered, selectable, focusable). */
export interface GroupedFileRow {
  type: "file";
  row: StatusRow;
  depth: number;
}

/**
 * One folder header inside a grouped section. Not selectable and never in
 * the keyboard navigation list; `key`/`path` are unique within the section
 * view the rows were grouped from.
 */
export interface GroupedFolderRow {
  type: "folder";
  /** `folder:<section>:<dir path>` — the render-list key (never a row key). */
  key: string;
  /** Last dir segment (display name). */
  name: string;
  /** Dir path without trailing separator (`src/lib`), the collapse key. */
  path: string;
  depth: number;
  /** Descendant file count (all levels). */
  fileCount: number;
  section: SectionId;
}

/** One display row of a tree-grouped section. */
export type GroupedStatusRow = GroupedFileRow | GroupedFolderRow;

interface FolderNode {
  name: string;
  path: string;
  folders: Map<string, FolderNode>;
  files: StatusRow[];
  fileCount: number;
}

/**
 * Groups one section's rows into a folder tree (VS Code tree view):
 * nested folders by `dir` segment, folders before files at every level,
 * folder names in natural alphabetical order, files ordered by `sort`
 * within their folder. `collapsed(dirPath)` hides a folder's subtree
 * (the folder row itself still renders, with its descendant count).
 *
 * Precondition: `rows` all belong to one section (Staged, Changes and
 * Ignored group independently) — the panel groups per section view.
 * File rows pass through untouched, so `section:path` keys, selection and
 * remap machinery are unaffected.
 */
export function groupRows(
  rows: readonly StatusRow[],
  options?: {
    collapsed?: (dirPath: string) => boolean;
    sort?: StatusSortMode;
  },
): GroupedStatusRow[] {
  if (rows.length === 0) return [];
  const sort = options?.sort ?? "path";
  const section = rows[0]!.section;
  const root: FolderNode = {
    name: "",
    path: "",
    folders: new Map(),
    files: [],
    fileCount: 0,
  };
  for (const row of rows) {
    const segments = row.dir
      ? row.dir.split(/[\\/]+/).filter((s) => s !== "")
      : [];
    let node = root;
    node.fileCount += 1;
    let path = "";
    for (const segment of segments) {
      path = path === "" ? segment : `${path}/${segment}`;
      let child = node.folders.get(segment);
      if (!child) {
        child = {
          name: segment,
          path,
          folders: new Map(),
          files: [],
          fileCount: 0,
        };
        node.folders.set(segment, child);
      }
      child.fileCount += 1;
      node = child;
    }
    node.files.push(row);
  }
  const out: GroupedStatusRow[] = [];
  const walk = (node: FolderNode, depth: number): void => {
    const folders = [...node.folders.values()].sort((a, b) =>
      compareNames(a.name, b.name),
    );
    for (const folder of folders) {
      out.push({
        type: "folder",
        key: `folder:${section}:${folder.path}`,
        name: folder.name,
        path: folder.path,
        depth,
        fileCount: folder.fileCount,
        section,
      });
      if (!(options?.collapsed?.(folder.path) ?? false)) {
        walk(folder, depth + 1);
      }
    }
    for (const row of sortStatusRows(node.files, sort)) {
      out.push({ type: "file", row, depth });
    }
  };
  walk(root, 0);
  return out;
}
