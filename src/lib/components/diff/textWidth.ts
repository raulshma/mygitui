/**
 * Pixel measurement for diff line text (the scroller's horizontal extent).
 *
 * The row model knows the widest line as a *string*; the scroller needs
 * pixels. Canvas measureText with the exact row font stack is exact (wide
 * glyphs included), and tab characters advance to 8-column stops to match
 * the rows' `white-space: pre; tab-size: 8` rendering. jsdom has no canvas —
 * the fallback estimates from visual column count, which is all tests need.
 */

import { registerRepoEvictor } from "$lib/state/repoEvictors";

/** Must match the row text style in DiffRow.svelte (font + tab-size) —
 * i.e. the T3-matching --font-mono-static stack in src/app.css. */
const MONO_FONT =
  '12px ui-monospace, "SF Mono", "SFMono-Regular", Menlo, Consolas, "Liberation Mono", monospace';
const TAB_SIZE = 8;

/** Fallback advance per column when no canvas exists (≈ 12px monospace). */
const FALLBACK_CH_PX = 7.2;

let ctx: CanvasRenderingContext2D | null = null;
let ctxTried = false;

function measurer(): CanvasRenderingContext2D | null {
  if (ctxTried) return ctx;
  ctxTried = true;
  try {
    const candidate = document.createElement("canvas").getContext("2d");
    if (candidate && typeof candidate.measureText === "function") {
      candidate.font = MONO_FONT;
      ctx = candidate;
    }
  } catch {
    ctx = null;
  }
  return ctx;
}

const cache = new Map<string, number>();

/** Bounded memo for [`visualColumns`]: wrap-mode height estimates re-walk
 * every diff line's characters on every viewport-width change — a splitter
 * drag re-runs the whole estimate pipeline per pointermove. Line texts are
 * stable across re-wraps (and repeat across rows), so hit rates are ~100%
 * after the first pass. */
const vcCache = new Map<string, number>();
const VC_CACHE_MAX = 4_096;

/** Clears cached line-width measurements when a repo tab closes. */
export function clearTextWidthCaches(): void {
  cache.clear();
  vcCache.clear();
}

registerRepoEvictor(() => clearTextWidthCaches());

/** Cached advance of one monospace column ("0"), canvas-measured. The row
 * font never changes at runtime (and canvas px are DPR-independent), so one
 * measurement lasts the session. */
let cachedCharWidth: number | null = null;

/** Cached advance of one monospace column ("0"), canvas-measured. */
export function charWidth(): number {
  if (cachedCharWidth !== null) return cachedCharWidth;
  const c = measurer();
  cachedCharWidth = c ? c.measureText("0").width || FALLBACK_CH_PX : FALLBACK_CH_PX;
  return cachedCharWidth;
}

/** Rendered width of one diff line in px (tab stops included). */
export function measureLineWidth(text: string): number {
  const hit = cache.get(text);
  if (hit !== undefined) return hit;
  const px = computeWidth(text);
  if (cache.size > 512) cache.clear();
  cache.set(text, px);
  return px;
}

function computeWidth(text: string): number {
  const c = measurer();
  const ch = c ? c.measureText("0").width || FALLBACK_CH_PX : FALLBACK_CH_PX;
  const widthOf = (s: string): number =>
    c ? c.measureText(s).width : visualColumns(s) * FALLBACK_CH_PX;
  let px = 0;
  let col = 0;
  let i = 0;
  while (i < text.length) {
    const tab = text.indexOf("\t", i);
    const end = tab === -1 ? text.length : tab;
    px += widthOf(text.slice(i, end));
    col += end - i;
    if (tab === -1) break;
    const next = (Math.floor(col / TAB_SIZE) + 1) * TAB_SIZE;
    px += (next - col) * ch;
    col = next;
    i = tab + 1;
  }
  return px;
}

/** Visual columns of `text`: each tab advances to the next `tabSize` stop. */
export function visualColumns(text: string, tabSize = TAB_SIZE): number {
  if (tabSize !== TAB_SIZE) return computeVisualColumns(text, tabSize);
  const hit = vcCache.get(text);
  if (hit !== undefined) return hit;
  const col = computeVisualColumns(text, tabSize);
  if (vcCache.size > VC_CACHE_MAX) vcCache.clear();
  vcCache.set(text, col);
  return col;
}

function computeVisualColumns(text: string, tabSize: number): number {
  let col = 0;
  const n = text.length;
  for (let i = 0; i < n; i++) {
    const cu = text.charCodeAt(i);
    if (cu === 9) {
      col = (Math.floor(col / tabSize) + 1) * tabSize;
    } else {
      if (cu >= 0xd800 && cu <= 0xdbff && i + 1 < n) {
        const next = text.charCodeAt(i + 1);
        if (next >= 0xdc00 && next <= 0xdfff) i++;
      }
      col++;
    }
  }
  return col;
}
