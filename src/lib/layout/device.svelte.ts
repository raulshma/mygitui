/**
 * Device classes for the application shell.
 *
 * The shell has two layouts. The desktop one (title bar, tab strip,
 * Overview dashboard, centered dialogs) adapts down to the window's width
 * mode (see `widthMode.svelte.ts`). The phone one (top app bar, bottom
 * navigation, one screen at a time, bottom sheets) is for a hand-held
 * touch device — it is a different interaction model, not a narrower
 * desktop: no hover, no window controls, system back as the primary way
 * up, and reachability of the thumb.
 *
 * `phone` is true when the window is both touch-first and compact:
 *
 * - **touch-first** — the Tauri Android app, or a device whose primary
 *   pointer is coarse (`(pointer: coarse)`: a phone browser, an installed
 *   PWA on a phone). A desktop window with a touch screen keeps its fine
 *   pointer and the desktop layout.
 * - **compact** — narrower than {@link PHONE_MAX_WIDTH} CSS px (the
 *   Material compact/medium edge). An Android tablet or an unfolded
 *   foldable is wider and uses the desktop layout, without the window
 *   controls (see `TitleBar.svelte`).
 *
 * `App.svelte` primes the class during init (so the first paint is
 * already the right shell) and keeps it current through
 * {@link startDeviceMode}; the resolved phone mode is mirrored onto
 * `<html data-phone="true|false">` for CSS that cannot read the store
 * (global dialog restyles in `src/app.css`).
 *
 * Lives in a `.svelte.ts` module because `$state` only compiles here.
 */

/** Compact window class edge (px): the phone shell applies below it. */
export const PHONE_MAX_WIDTH = 600;

/** What the phone decision is made from (pure; tests inject fakes). */
export interface DeviceEnv {
  /** Inside the Tauri Android app. */
  android: boolean;
  /** The primary pointer is a finger (`(pointer: coarse)`). */
  coarsePointer: boolean;
  /** Window width in CSS px (`null` = unknown — keep the desktop shell). */
  width: number | null;
}

/**
 * Pure resolution. A broken width read fails open to the desktop shell
 * (the layout that cannot hide anything).
 */
export function resolvePhone(env: DeviceEnv): boolean {
  if (!env.android && !env.coarsePointer) return false;
  return env.width !== null && Number.isFinite(env.width) && env.width < PHONE_MAX_WIDTH;
}

const android =
  typeof navigator !== "undefined" &&
  /Android/.test(navigator.userAgent) &&
  typeof window !== "undefined" &&
  "__TAURI_INTERNALS__" in window &&
  Boolean((window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__);

const mode = $state<{ phone: boolean }>({ phone: false });

/** Device classes, reactive (reads are runes-reactive). */
export const device = {
  /** Inside the Tauri Android app (never desktop / a plain browser). */
  android,
  /**
   * The phone shell is active: app bar + bottom navigation, one screen
   * at a time. False until {@link primeDeviceMode} resolves it.
   */
  get phone(): boolean {
    return mode.phone;
  },
};

/** `<html>` attribute the resolved phone mode is mirrored to. */
export const PHONE_MODE_ATTR = "data-phone";

function coarsePointer(): boolean {
  try {
    return typeof matchMedia === "function" && matchMedia("(pointer: coarse)").matches;
  } catch {
    return false;
  }
}

function reflect(phone: boolean): void {
  try {
    document.documentElement.setAttribute(PHONE_MODE_ATTR, phone ? "true" : "false");
  } catch {
    // No document to reflect onto (defensive; tests inject the class).
  }
}

function apply(): void {
  const phone = resolvePhone({
    android,
    coarsePointer: coarsePointer(),
    width: typeof window === "undefined" ? null : window.innerWidth,
  });
  if (phone === mode.phone) return;
  mode.phone = phone;
  reflect(phone);
}

/**
 * Resolves the phone mode once, synchronously. `App.svelte` calls this
 * during init so the very first render is the right shell (a later
 * flip would flash the other layout). A no-op outside a browser.
 */
export function primeDeviceMode(): void {
  if (typeof window === "undefined") return;
  apply();
}

/**
 * Keeps the phone mode current (window resizes: rotation, foldables;
 * pointer-class changes) and mirrors it onto `<html>`. Idempotent;
 * returns the stop fn.
 */
export function startDeviceMode(): () => void {
  if (typeof window === "undefined") return () => {};
  let query: MediaQueryList | null = null;
  try {
    query = typeof matchMedia === "function" ? matchMedia("(pointer: coarse)") : null;
  } catch {
    query = null;
  }
  const onMediaChange = (): void => apply();
  window.addEventListener("resize", apply);
  query?.addEventListener("change", onMediaChange);
  return () => {
    window.removeEventListener("resize", apply);
    query?.removeEventListener("change", onMediaChange);
  };
}
