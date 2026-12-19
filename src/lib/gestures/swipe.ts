/**
 * Touch gesture intent recognizers (spec Q30, Milestone 4): pure
 * functions over pointer-motion samples so the thresholds are
 * unit-testable without a DOM. The DOM side lives in `swipeRow.ts`
 * (Svelte actions `swipeRow` / `pullRefresh`); mouse pointers are
 * ignored there — desktop keeps right-click, buttons, and drag.
 */

export type SwipeDirection = "right" | "left";

/** Horizontal travel (px) a swipe must cover to count. */
export const SWIPE_MIN_DISTANCE_PX = 56;
/** A swipe slower than this reads as a drag, not a flick. */
export const SWIPE_MAX_DURATION_MS = 800;
/** Horizontal dominance: |dx| must be at least this many times |dy|,
 * so mostly-vertical scrolls never become swipes. */
export const SWIPE_DOMINANCE = 2;

/** Hold time (ms) that turns an unmoved touch into a long press. */
export const LONG_PRESS_MS = 500;
/** Movement (px) beyond which a pending long press cancels. */
export const LONG_PRESS_MAX_MOVE_PX = 10;

/** Downward travel (px) from the top of a scroller that refreshes. */
export const PULL_REFRESH_DISTANCE_PX = 72;

/**
 * Classify a completed pointer gesture from its total displacement
 * and duration. Returns null for scrolls, taps, and slow drags.
 */
export function swipeIntent(
  dx: number,
  dy: number,
  durationMs: number,
): SwipeDirection | null {
  if (durationMs > SWIPE_MAX_DURATION_MS) return null;
  const adx = Math.abs(dx);
  if (adx < SWIPE_MIN_DISTANCE_PX) return null;
  if (adx < SWIPE_DOMINANCE * Math.abs(dy)) return null;
  return dx > 0 ? "right" : "left";
}

/** A long press fires only if the pointer stayed near its origin. */
export function longPressFired(movedPx: number, heldMs: number): boolean {
  return heldMs >= LONG_PRESS_MS && movedPx <= LONG_PRESS_MAX_MOVE_PX;
}

/** Pull-to-refresh counts only from the very top of the scroller. */
export function pullIntent(dy: number, atTop: boolean): boolean {
  return atTop && dy >= PULL_REFRESH_DISTANCE_PX;
}
