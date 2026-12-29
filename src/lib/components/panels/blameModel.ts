/**
 * Pure logic for BlameView's age heat (M12, lane C): maps each authoring
 * commit's signature time to a 0..1 "freshness" ratio (1 = newest commit in
 * the blame result) and renders it as a background tint — newest rows get
 * the strongest accent, the oldest fade to nothing.
 *
 * Computed ONCE per blame result (per unique sha), never per rendered row;
 * the color strings are static `color-mix` derivations of the theme's
 * `--primary`, so dark/light themes adapt for free. No runes, no DOM.
 */

import type { BlameLine, BlameQuery } from "$lib/ipc/types";

/** Blame age scale: accent share at ratio 1 (newest). */
export const AGE_HEAT_MAX_PCT = 28;

/** Minimum input for the ratio map (structural subset of BlameLine). */
export interface ShaTime {
  sha: string;
  signature: { time: number };
}

/**
 * Per-sha freshness ratio in [0, 1] — 1 for the newest commit, 0 for the
 * oldest. When every commit shares one timestamp all rows count as newest
 * (ratio 1) rather than dividing by zero. Later duplicates of a sha are
 * ignored (first wins).
 */
export function ageRatios(lines: readonly ShaTime[]): Map<string, number> {
  return indexBlame(lines);
}

// Share the SHA comparison across the heat scale and group boundaries.
function indexBlame(lines: readonly ShaTime[], headers?: number[]) {
  const ratios = new Map<string, number>();
  let min = Infinity;
  let max = -Infinity;
  let previous: string | undefined;
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (line.sha === previous) continue;
    previous = line.sha;
    headers?.push(i + headers.length);
    if (ratios.has(line.sha)) continue;
    const time = line.signature.time;
    ratios.set(line.sha, time);
    if (time < min) min = time;
    if (time > max) max = time;
  }
  for (const [sha, time] of ratios) {
    ratios.set(sha, max === min ? 1 : (time - min) / (max - min));
  }
  return ratios;
}

/**
 * Background for a freshness ratio: the newest lines carry the strongest
 * primary accent, older ones fade to transparent. Ratios outside [0, 1]
 * clamp.
 */
export function ageBackground(ratio: number): string {
  const clamped = Math.min(1, Math.max(0, ratio));
  const pct = Math.round(clamped * AGE_HEAT_MAX_PCT);
  if (pct <= 0) return "transparent";
  return `color-mix(in srgb, var(--primary) ${pct}%, transparent)`;
}

// ---------------------------------------------------------------------------
// Extended blame query (repo_blame's optional BlameQuery)
// ---------------------------------------------------------------------------

/** FE-side blame option inputs (BlameView toolbar toggles + oldest bound). */
export interface BlameQueryInputs {
  /** Revision to blame at (`None`/empty = HEAD; rides the query's `from`). */
  from?: string | null;
  /** Oldest bound (`git blame <oldest>..<from>`); trimmed, empty = none. */
  oldest?: string | null;
  ignoreWhitespace?: boolean;
  firstParent?: boolean;
  ignoreRevs?: boolean;
}

/**
 * Builds the backend `BlameQuery` from the toolbar inputs, or `null` when
 * every option is at its default — a null query keeps the IPC request to
 * the legacy shape (the arg stays off the wire) instead of sending a
 * structurally-identical no-op object.
 */
export function buildBlameQuery(
  inputs: BlameQueryInputs,
): BlameQuery | null {
  const ignoreWhitespace = inputs.ignoreWhitespace ?? false;
  const firstParent = inputs.firstParent ?? false;
  const ignoreRevs = inputs.ignoreRevs ?? false;
  const oldest = inputs.oldest?.trim() || null;
  if (!ignoreWhitespace && !firstParent && !ignoreRevs && oldest === null) {
    return null;
  }
  return {
    from: inputs.from ?? null,
    oldest,
    ignore_whitespace: ignoreWhitespace,
    first_parent: firstParent,
    ignore_revs: ignoreRevs,
  };
}

export interface BlameRow {
  kind: "group" | "line";
  sha: string;
  line: BlameLine;
  count?: number;
}

/** Store just the flat positions of headers. Every preceding header shifts
 * the source line index back by one, even when the window starts mid-group. */
export function blameRows(lines: readonly BlameLine[]) {
  const headers: number[] = [];
  const heat = indexBlame(lines, headers);
  const length = lines.length + headers.length;
  return {
    length,
    heat,
    slice(start: number, end: number): BlameRow[] {
      let group = 0;
      let high = headers.length;
      while (group < high) {
        const mid = (group + high) >>> 1;
        if (headers[mid] < start) group = mid + 1;
        else high = mid;
      }
      const rows: BlameRow[] = [];
      for (let i = start; i < Math.min(length, end); i++) {
        const line = lines[i - group];
        if (i === headers[group]) {
          group++;
          const count = (headers[group] ?? length) - i - 1;
          rows.push({ kind: "group", sha: line.sha, count, line });
        } else {
          rows.push({ kind: "line", sha: line.sha, line });
        }
      }
      return rows;
    },
  };
}
