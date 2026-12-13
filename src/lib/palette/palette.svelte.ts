/**
 * Command-palette store (M4 F2).
 *
 * Lives in a `.svelte.ts` module because the open/closed flag is a `$state`
 * rune. Hosts the palette's pure pieces so they are unit-testable without a
 * DOM: a small fuzzy scorer (own implementation — deliberately not the
 * switcher's), ranking, section grouping with a "Recent" block, the last-5
 * recents list (localStorage `mygitui.palette.recents`) and command
 * execution (close → record recent → run → toast failures).
 */

import { getToasts, toast } from "$lib/toast";
import {
  COMMANDS,
  activeCtx,
  type Command,
  type CommandCtx,
} from "$lib/palette/commands";
import { formatCombo, getBinding } from "$lib/palette/keybinds";

/** localStorage key holding the last-run command ids. */
export const PALETTE_RECENTS_KEY = "mygitui.palette.recents";

/** How many recent commands the palette pins to the top. */
export const RECENTS_LIMIT = 5;

// ---------------------------------------------------------------------------
// Fuzzy scoring (own scorer, switcher-independent)
// ---------------------------------------------------------------------------

/** A scored match: total score plus the matched haystack indexes. */
export interface FuzzyHit {
  score: number;
  positions: number[];
}

/**
 * Case-insensitive greedy subsequence scorer with bonuses for consecutive
 * runs and word starts (separator or camelCase boundaries) and a capped gap
 * penalty. Returns `null` when `needle` is not a subsequence of `haystack`.
 */
export function fuzzyScore(needle: string, haystack: string): FuzzyHit | null {
  if (needle.length === 0) return { score: 0, positions: [] };
  const n = needle.toLowerCase();
  const h = haystack.toLowerCase();
  let score = 0;
  let from = 0;
  let prev = -2;
  const positions: number[] = [];
  for (let ni = 0; ni < n.length; ni++) {
    const found = h.indexOf(n[ni]!, from);
    if (found === -1) return null;
    positions.push(found);
    score += 1;
    if (found === prev + 1) score += 3;
    if (isWordStart(haystack, found)) score += 2;
    score -= Math.min(found - from, 8) * 0.25;
    from = found + 1;
    prev = found;
  }
  return { score, positions };
}

/** True when `haystack[i]` starts a word (string start / separator / camel). */
function isWordStart(haystack: string, index: number): boolean {
  if (index === 0) return true;
  const prev = haystack[index - 1]!;
  if (/[\s/\\._\-:]/.test(prev)) return true;
  const current = haystack[index]!;
  return prev === prev.toLowerCase() && current !== current.toLowerCase();
}

// ---------------------------------------------------------------------------
// Ranking + sections
// ---------------------------------------------------------------------------

/** A command with its palette score, ready to render. */
export interface RankedCommand {
  command: Command;
  score: number;
}

/** One rendered group: a section heading and its ranked commands. */
export interface PaletteSection {
  name: string;
  commands: RankedCommand[];
}

/**
 * The fields a query term ranks against: title, keywords and section.
 * A term matches when it is a fuzzy subsequence of ANY field (best field
 * wins) — so `stash pop` finds "Pop latest stash" even though the words
 * are reversed, and `repo alpha` finds a repository command by path.
 */
function searchFields(command: Command): string[] {
  return [command.title, (command.keywords ?? []).join(" "), command.section];
}

/** Query split into terms (whitespace-separated; empty query = no terms). */
export function queryTerms(query: string): string[] {
  return query.trim().split(/\s+/).filter((term) => term !== "");
}

/**
 * Ranks `commands` against `query`, dropping non-matches and sorting by
 * score descending (stable: ties keep registry order). Multi-term
 * queries require EVERY term to match some field; scores sum the
 * per-term best-field hits (title hits get a small positional bonus via
 * the scorer's word-start/consecutive bonuses). An empty query keeps
 * everything at score 0.
 */
export function rankCommands(
  commands: readonly Command[],
  query: string,
): RankedCommand[] {
  const terms = queryTerms(query);
  const ranked: RankedCommand[] = [];
  for (const command of commands) {
    if (terms.length === 0) {
      ranked.push({ command, score: 0 });
      continue;
    }
    const fields = searchFields(command);
    let score = 0;
    let matched = true;
    for (const term of terms) {
      let best: number | null = null;
      for (const field of fields) {
        const hit = fuzzyScore(term, field);
        if (hit !== null && (best === null || hit.score > best)) best = hit.score;
      }
      if (best === null) {
        matched = false;
        break;
      }
      score += best;
    }
    if (matched) ranked.push({ command, score });
  }
  ranked.sort((a, b) => b.score - a.score);
  return ranked;
}

/** Palette query modes, VS Code style: `>` commands, `@` go-to targets. */
export type PaletteMode = "command" | "goto";

/**
 * Splits a raw palette query into its mode + searchable text: a leading
 * `@` selects go-to entries (open tabs, recent/favorite repositories,
 * panel jumps); a leading `>` (or no prefix) selects commands. The
 * prefix is stripped so term matching/ranking sees only the text.
 */
export function parsePaletteQuery(query: string): { mode: PaletteMode; text: string } {
  const trimmed = query.trim();
  if (trimmed.startsWith("@")) return { mode: "goto", text: trimmed.slice(1).trim() };
  if (trimmed.startsWith(">")) return { mode: "command", text: trimmed.slice(1).trim() };
  return { mode: "command", text: trimmed };
}

/** True for go-to entries: tagged `goto` commands + the panel jumps. */
export function isGotoCommand(command: Command): boolean {
  return command.goto === true || command.id.startsWith("panel.focus-");
}

/**
 * Builds the palette's section list from already-filtered commands:
 * with a query — ranked matches grouped under their section headings
 * (registry order); without — the full registry grouped, optionally with a
 * "Recent" block on top (recents that still exist, recency order) and those
 * commands removed from their home sections. The `@`/`>` prefix modes
 * (see {@link parsePaletteQuery}) pool either go-to entries or commands;
 * dynamic go-to entries never pollute the default command list.
 */
export function paletteSections(
  commands: readonly Command[],
  ctx: CommandCtx,
  query: string,
  recents: readonly string[] = [],
): PaletteSection[] {
  const { mode, text } = parsePaletteQuery(query);
  const visible = commands
    .filter((command) => command.when?.(ctx) ?? true)
    .filter((command) => (mode === "goto" ? isGotoCommand(command) : !command.goto));

  if (text === "") {
    const recentIds = new Set(
      recents.filter((id) => visible.some((command) => command.id === id)),
    );
    const sections: PaletteSection[] = [];
    if (recentIds.size > 0) {
      sections.push({
        name: "Recent",
        commands: recents
          .filter((id) => recentIds.has(id))
          .map((id) => visible.find((command) => command.id === id))
          .filter((command): command is Command => command !== undefined)
          .map((command) => ({ command, score: 0 })),
      });
    }
    sections.push(...groupBySection(visible, (id) => !recentIds.has(id)));
    return sections;
  }

  return groupByRanked(rankCommands(visible, text));
}

/** Groups registry-ordered commands, keeping order inside each section. */
function groupBySection(
  commands: readonly Command[],
  keep: (id: string) => boolean = () => true,
): PaletteSection[] {
  const sections: PaletteSection[] = [];
  const byName = new Map<string, PaletteSection>();
  for (const command of commands) {
    if (!keep(command.id)) continue;
    let section = byName.get(command.section);
    if (section === undefined) {
      section = { name: command.section, commands: [] };
      byName.set(command.section, section);
      sections.push(section);
    }
    section.commands.push({ command, score: 0 });
  }
  return sections;
}

/** Groups ranked commands by section without disturbing the ranking. */
function groupByRanked(ranked: readonly RankedCommand[]): PaletteSection[] {
  const sections: PaletteSection[] = [];
  const byName = new Map<string, PaletteSection>();
  for (const entry of ranked) {
    let section = byName.get(entry.command.section);
    if (section === undefined) {
      section = { name: entry.command.section, commands: [] };
      byName.set(entry.command.section, section);
      sections.push(section);
    }
    section.commands.push(entry);
  }
  return sections;
}

/** Flattens sections into the arrow-key navigation order. */
export function flattenSections(
  sections: readonly PaletteSection[],
): RankedCommand[] {
  return sections.flatMap((section) => section.commands);
}

// ---------------------------------------------------------------------------
// Recents
// ---------------------------------------------------------------------------

/** Minimal storage surface (subset of DOM `Storage`). */
export interface StorageLike {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
}

/** Returns `localStorage` when available, else `null` (never throws). */
function defaultStorage(): StorageLike | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/** Parses the persisted recent list, dropping junk (ids are opaque strings). */
function parseRecents(raw: string | null): string[] {
  if (raw === null || raw === "") return [];
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return [];
  }
  if (!Array.isArray(parsed)) return [];
  return parsed.filter((id): id is string => typeof id === "string" && id !== "");
}

/** Loads the recent-command ids (newest first), capped at {@link RECENTS_LIMIT}. */
export function getRecents(storage: StorageLike | null = defaultStorage()): string[] {
  if (storage === null) return [];
  try {
    return parseRecents(storage.getItem(PALETTE_RECENTS_KEY)).slice(0, RECENTS_LIMIT);
  } catch {
    return [];
  }
}

/** Persists the recent list (storage failures are swallowed). */
function saveRecents(recents: readonly string[], storage: StorageLike | null): void {
  if (storage === null) return;
  try {
    storage.setItem(PALETTE_RECENTS_KEY, JSON.stringify(recents));
  } catch {
    // Storage may be full or unavailable; recents stay in memory.
  }
}

/** Moves `id` to the front of the recents list and persists it. */
export function recordRecent(id: string, storage: StorageLike | null = defaultStorage()): void {
  recentsCache = [id, ...recentsCache.filter((recent) => recent !== id)].slice(
    0,
    RECENTS_LIMIT,
  );
  saveRecents(recentsCache, storage);
}

/** In-memory recents (what the palette shows; refreshed by recordRecent). */
export function currentRecents(): string[] {
  return [...recentsCache];
}

/** Test helper: clears the in-memory recents cache. */
export function resetRecents(storage: StorageLike | null = defaultStorage()): void {
  recentsCache = storage === null ? [] : getRecents(storage);
}

// In-memory mirror of the persisted list (read once, kept fresh by
// recordRecent) so the palette does not touch localStorage per keystroke.
let recentsCache: string[] = loadRecentsCache();

function loadRecentsCache(): string[] {
  try {
    return getRecents();
  } catch {
    return [];
  }
}

// ---------------------------------------------------------------------------
// Open/close + execution
// ---------------------------------------------------------------------------

import { OverlayLayer, overlayStack } from "$lib/state/overlays.svelte";
import { describeError } from "$lib/errors";

let open = $state(false);

// Registry #10: the palette registers on the shared overlay stack so its
// close affordances defer to whatever visually sits above it (a context
// menu, a modal dialog).
const PALETTE_OVERLAY_ID = "palette";

export function isPaletteOpen(): boolean {
  return open;
}

export function openPalette(): void {
  open = true;
  overlayStack.open(PALETTE_OVERLAY_ID, OverlayLayer.palette);
}

export function closePalette(): void {
  open = false;
  overlayStack.close(PALETTE_OVERLAY_ID);
}

export function togglePalette(): void {
  if (open) closePalette();
  else openPalette();
}

/**
 * Runs `command` against `ctx`: closes the palette, records the recent, then
 * executes — failures toast (the palette is already closed by then).
 */
export async function runCommand(command: Command, ctx: CommandCtx): Promise<void> {
  closePalette();
  recordRecent(command.id);
  try {
    await command.run(ctx);
  } catch (err) {
    toast(`Command failed: ${describeError(err)}`, {
      kind: "error",
    });
  }
}

/**
 * Executes a command by id (registry order) against the current active-tab
 * context — the entry point the keybind engine's `onAction` calls. Unknown
 * ids are ignored silently (e.g. registry shrunk underneath an override).
 */
export async function executeCommandById(id: string): Promise<void> {
  const command = COMMANDS.find((entry) => entry.id === id);
  if (command === undefined) return;
  await runCommand(command, activeCtx());
}

/** The effective shortcut hint for a command, or `null` when unbound. */
export function shortcutHint(command: Command): string | null {
  const combo = getBinding(command.id);
  return combo === null ? null : formatCombo(combo);
}

/** Test seam: open flag + recents + toast count in one snapshot. */
export function paletteSnapshot(): {
  open: boolean;
  recents: string[];
  toastCount: number;
} {
  return { open, recents: [...recentsCache], toastCount: getToasts().length };
}
