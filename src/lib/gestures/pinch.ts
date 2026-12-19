/**
 * Pinch-to-text-size recognizer (spec Q30, Milestone 4): pure math
 * over two-pointer samples so the scaling/clamping rules are
 * unit-testable without a DOM. The DOM side lives in
 * `pinchScale.ts` (Svelte action `pinchScale`); touch and pen
 * pointers only — mouse keeps wheel/zoom and buttons as before.
 *
 * One shared scale drives both surfaces that expose pinch: the
 * code editor (via the `--editor-font-size` CSS variable) and the
 * diff viewer (via its row-geometry scale). The scale persists in
 * localStorage so a reader's preference survives relaunch.
 */

export const PINCH_MIN_SCALE = 0.7;
export const PINCH_MAX_SCALE = 2.2;
/** Scale 1.0 = the surfaces' designed sizes. */
export const PINCH_DEFAULT_SCALE = 1;

/** localStorage key for the persisted code-text scale. */
export const CODE_TEXT_SCALE_KEY = "mygitui-code-text-scale";

export interface PinchPoint {
  x: number;
  y: number;
}

/** Euclidean distance between the two pinch pointers (px). */
export function pinchDistance(a: PinchPoint, b: PinchPoint): number {
  return Math.hypot(a.x - b.x, a.y - b.y);
}

/** Clamps a scale into the supported pinch range. */
export function clampPinchScale(scale: number): number {
  if (!Number.isFinite(scale)) return PINCH_DEFAULT_SCALE;
  return Math.min(PINCH_MAX_SCALE, Math.max(PINCH_MIN_SCALE, scale));
}

/**
 * Scale for a pinch in progress: `baseScale` (the scale when the
 * gesture started) times the distance ratio, clamped. A zero or
 * non-finite start distance (degenerate first frame) keeps the base.
 */
export function pinchScaleAt(
  startDistance: number,
  currentDistance: number,
  baseScale: number,
): number {
  if (!(startDistance > 0) || !Number.isFinite(currentDistance)) {
    return clampPinchScale(baseScale);
  }
  return clampPinchScale(baseScale * (currentDistance / startDistance));
}

/** Minimal storage surface (localStorage in the app). */
export interface ScaleStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
}

function defaultStorage(): ScaleStorage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/** Loads the persisted code-text scale (default 1, clamped). */
export function loadCodeTextScale(
  storage: ScaleStorage | null = defaultStorage(),
): number {
  try {
    const raw = storage?.getItem(CODE_TEXT_SCALE_KEY);
    if (raw == null) return PINCH_DEFAULT_SCALE;
    return clampPinchScale(Number.parseFloat(raw));
  } catch {
    return PINCH_DEFAULT_SCALE;
  }
}

/** Persists the code-text scale (best-effort; storage may deny). */
export function saveCodeTextScale(
  scale: number,
  storage: ScaleStorage | null = defaultStorage(),
): void {
  try {
    storage?.setItem(CODE_TEXT_SCALE_KEY, String(clampPinchScale(scale)));
  } catch {
    // Private mode / quota: the scale just won't persist.
  }
}
