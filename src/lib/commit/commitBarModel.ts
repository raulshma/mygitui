/**
 * Pure logic for the commit bar's fixup quick action (M12, lane C).
 *
 * "Fixup into HEAD" commits the staged changes as `fixup! <HEAD summary>`.
 * The helpers here are the only nontrivial bits: detecting whether anything
 * is staged (from the tab store's status snapshot), locating HEAD inside a
 * streamed log page, and building the fixup message.
 */

import { writable } from "svelte/store";
import type { CommitInfo, LogPage, StatusEntry } from "$lib/ipc/types";

/** Status kinds that count as a staged change (index side). */
const STAGED_KINDS: ReadonlySet<string> = new Set([
  "added",
  "deleted",
  "modified",
  "renamed",
  "copied",
  "typechanged",
]);

/** True when at least one entry has a real change on the index side. */
export function hasStagedChanges(entries: readonly StatusEntry[]): boolean {
  return entries.some((entry) => STAGED_KINDS.has(entry.index));
}

/**
 * The HEAD commit inside a streamed log page: matched by sha (page order
 * is topological, not guaranteed HEAD-first across ref merges).
 */
export function headCommitInPage(
  page: LogPage,
  headSha: string | null,
): CommitInfo | null {
  if (!headSha) return null;
  return page.commits.find((c) => c.sha === headSha) ?? null;
}

/** The fixup commit message: `fixup! <first line of the HEAD summary>`. */
export function fixupMessage(summary: string): string {
  const firstLine = summary.split("\n", 1)[0]?.trim() ?? "";
  return `fixup! ${firstLine}`;
}

// ---------------------------------------------------------------------------
// Task 1.2: "Commit checked" — the Status-panel selection as commit paths.
// ---------------------------------------------------------------------------

/** Section ids that can head a status row key (see statusModel's SectionId). */
const ROW_KEY_SECTIONS = ["staged", "changes", "ignored"] as const;

/** One parsed status row key: `[prefix:]section:path`. */
export interface ParsedStatusRowKey {
  /** Submodule repo-relative path for prefixed keys, else `null`. */
  prefix: string | null;
  section: string;
  path: string;
}

/**
 * Parse a StatusPanel row key (`section:path`, or
 * `prefix:section:path` for submodule rows). The section is matched at the
 * head first, then as the first `:section:` marker — paths may themselves
 * contain `:` (rare) but the HEAD match keeps the common shape exact.
 * Returns `null` for keys that carry no known section.
 */
export function parseStatusRowKey(key: string): ParsedStatusRowKey | null {
  for (const section of ROW_KEY_SECTIONS) {
    const head = `${section}:`;
    if (key.startsWith(head)) {
      return { prefix: null, section, path: key.slice(head.length) };
    }
  }
  for (const section of ROW_KEY_SECTIONS) {
    const marker = `:${section}:`;
    const at = key.indexOf(marker);
    if (at > 0) {
      return {
        prefix: key.slice(0, at),
        section,
        path: key.slice(at + marker.length),
      };
    }
  }
  return null;
}

/** Paths with a real staged (index-side) change, in entry order. */
export function stagedPaths(entries: readonly StatusEntry[]): string[] {
  return entries
    .filter((entry) => STAGED_KINDS.has(entry.index))
    .map((entry) => entry.path);
}

/**
 * The unstaged paths a "Commit checked" uses for `scopeId` ("main" for the
 * owning repo — unprefixed keys — or the submodule's repo-relative path,
 * which is both its CommitBar scope id and its row-key prefix).
 *
 * Only `changes`-section rows qualify: a `staged` row names content that is
 * ALREADY in the index, and pre-staging its path would silently swap in the
 * newer worktree bytes. A changes row, by construction, names worktree
 * content that differs from the index — exactly what pre-staging commits.
 * Entries with a real index-side change (`AM`/`MM`) never qualify either:
 * their Changes row rides along as already-staged, because pre-staging
 * would overwrite the partial (line/hunk) index content with the whole
 * worktree file (QA2-#4). Conflicted and ignored entries never qualify (a
 * conflict must be resolved through the merge flow, an ignored path must
 * not be force-added).
 * Selection order is preserved; duplicates collapse.
 */
export function commitSelectedPaths(
  keys: readonly string[],
  scopeId: string,
  entries: readonly StatusEntry[],
): string[] {
  const byPath = new Map(entries.map((entry) => [entry.path, entry]));
  const out: string[] = [];
  for (const key of keys) {
    const parsed = parseStatusRowKey(key);
    if (!parsed || parsed.section !== "changes") continue;
    const keyScope = parsed.prefix ?? "main";
    if (keyScope !== scopeId) continue;
    const entry = byPath.get(parsed.path);
    if (!entry) continue;
    // Already (partially) staged: pre-staging would replace the index
    // content with the whole worktree file (QA2-#4).
    if (STAGED_KINDS.has(entry.index)) continue;
    if (entry.index === "conflicted" || entry.worktree === "conflicted") continue;
    if (entry.worktree === "unmodified" || entry.worktree === "ignored") continue;
    if (!out.includes(parsed.path)) out.push(parsed.path);
  }
  return out;
}

/**
 * Live Status-panel selection per MAIN repo id, published by RepoView (the
 * `bind:selected` owner) for the CommitBar rendered inside StatusPanel.
 * Keyed by repo id so simultaneously-mounted (keep-alive) RepoViews never
 * clobber each other's selection; the CommitBar reads only its own repo's
 * entry and ignores the rest.
 */
export const commitSelectionByRepo = writable<Record<string, string[]>>({});

/** Publishes `keys` for `repoId` (no-op when unchanged — effects stay quiet). */
export function publishCommitSelection(
  repoId: string,
  keys: readonly string[],
): void {
  if (!repoId) return;
  commitSelectionByRepo.update((current) => {
    const previous = current[repoId] ?? [];
    if (
      previous.length === keys.length &&
      previous.every((key, i) => key === keys[i])
    ) {
      return current;
    }
    return { ...current, [repoId]: [...keys] };
  });
}
