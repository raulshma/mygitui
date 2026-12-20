/**
 * Android system-back routing.
 *
 * In the Tauri Android app a back press reaches the frontend as the
 * `back-button` event of Tauri's own `AppPlugin` (it registers the
 * `OnBackPressedCallback`; the generated `TauriActivity` disables
 * wry's WebView-history back, so nothing else handles the press). It
 * is a plugin-listener event — `onBackButtonPress` from
 * `@tauri-apps/api/app` — not a global one: `App.svelte` subscribes
 * there and routes each press through {@link routeBack}, topmost
 * concern first:
 *
 * 1. a registered {@link registerBackHandler} — a surface that owns its
 *    own "up" (the assistant panel, a view with inner history, …);
 * 2. whatever floats over the content — a dialog, menu, bottom sheet or
 *    palette is dismissed by {@link pressEscape}, the same path the
 *    keyboard takes, so every overlay's own rules apply (a busy wizard
 *    that ignores Escape ignores Back too);
 * 3. the open repository, then the Machine files screen — Back returns
 *    to whatever they were entered from, a pushed detail included, which
 *    is why both are read before the stack;
 * 4. a detail screen pushed over the current destination (phone shell);
 * 5. a root destination — the app goes to the background, as every
 *    Android app does on Back at its root.
 *
 * A phone-sized browser tab (the Host-served bundle, an installed PWA)
 * has no Tauri event, so `App.svelte` keeps a sentinel history entry
 * and routes `popstate` through the same decision instead of letting the
 * browser leave the page. Desktop is untouched.
 */

import { overlayStack } from "$lib/state/overlays.svelte";

export type BackAction =
  | "handled"
  | "stay"
  | "close-overlay"
  | "pop-detail"
  | "leave-repo"
  | "leave-machine-files"
  | "finish";

/**
 * What is showing, and how to perform each navigation. The shell
 * (`App.svelte`) implements it over its own state; the reads run in the
 * decision order below, so a read is never asked for once an earlier
 * concern consumed the press.
 */
export interface BackHost {
  /** The lock screen covers the UI: nothing may be dismissed under it. */
  isLocked(): boolean;
  /** Detail screens pushed over the current destination (phone shell). */
  detailDepth(): number;
  /** The repository workspace is the showing screen. */
  inRepo(): boolean;
  /** The Machine files screen is showing. */
  machineFilesVisible(): boolean;
  /** Leaves the showing detail screen. */
  popDetail(): void;
  /** Leaves the repository for where it was opened from. */
  leaveRepo(): void;
  /** Leaves the Machine files screen. */
  leaveMachineFiles(): void;
  /** Puts the app in the background (Back at a root destination). */
  finish(): void;
}

/**
 * Routes one back press (see the module doc for the order) and performs
 * it. Returns the action taken.
 */
export function routeBack(host: BackHost): BackAction {
  if (host.isLocked()) return "stay";
  if (runBackHandlers()) return "handled";
  if (pressEscape()) return "close-overlay";
  if (host.inRepo()) {
    host.leaveRepo();
    return "leave-repo";
  }
  if (host.machineFilesVisible()) {
    host.leaveMachineFiles();
    return "leave-machine-files";
  }
  if (host.detailDepth() > 0) {
    host.popDetail();
    return "pop-detail";
  }
  host.finish();
  return "finish";
}

/** True only inside the Tauri Android WebView (never desktop/web). */
export function isAndroidWebView(userAgent: string, tauri: boolean): boolean {
  return tauri && /Android/i.test(userAgent);
}

// -- registered handlers ------------------------------------------------------

/**
 * A surface's own back behavior. Return `false` to decline (the press
 * falls through to the next concern); anything else consumes it.
 */
export type BackHandler = () => boolean | void;

/** Most recently registered last: that one sees the press first. */
let handlers: BackHandler[] = [];

/**
 * Routes Back through `handler` until the returned function is called.
 * Register while the surface is showing (an effect that returns the
 * unregister fn), so the registry is also the record of what is open.
 */
export function registerBackHandler(handler: BackHandler): () => void {
  handlers.push(handler);
  let active = true;
  return () => {
    if (!active) return;
    active = false;
    const index = handlers.indexOf(handler);
    if (index >= 0) handlers.splice(index, 1);
  };
}

/** Runs the most recently registered handler; true when it consumed the press. */
export function runBackHandlers(): boolean {
  const top = handlers[handlers.length - 1];
  if (top === undefined) return false;
  return top() !== false;
}

/** Drops every handler (tests). */
export function resetBackHandlers(): void {
  handlers = [];
}

// -- overlay detection + Escape ----------------------------------------------

/**
 * Selector of what floats over the content: bits-ui scrims (dialogs,
 * drawers, sheets). Menus, popovers and selects render no scrim and no
 * wrapper of their own (bits-ui mounts their content straight into the
 * body): the registries below are what counts those.
 *
 * A notification is not an overlay: the toaster is always mounted and
 * Escape closes none of it, so counting it (even by its
 * `data-floating-layer` marker) would report something open on every
 * screen and swallow every Back press.
 */
const OVERLAY_SELECTOR = '[data-slot$="-overlay"]';

/**
 * True when something floats over the content. Besides the DOM, two
 * registries count: the overlay stack (palette, context menu, the
 * assistant panel, panel-embedded editors) and bits-ui's open escape
 * layers (menus and popovers that render no scrim element).
 */
export function hasOpenOverlay(doc: Document = document): boolean {
  const layers = (globalThis as { bitsEscapeLayers?: Map<unknown, unknown> }).bitsEscapeLayers;
  if (layers !== undefined && layers.size > 0) return true;
  if (overlayStack.top !== null) return true;
  return doc.querySelector(OVERLAY_SELECTOR) !== null;
}

/**
 * Dismisses whatever floats on top by sending the Escape the keyboard
 * would have sent: the focused element first, else the topmost floating
 * surface (so a dialog with its own Escape handling still receives the
 * key), bubbling to the document listeners bits-ui and the app's
 * overlays use. A layer whose Escape behavior is "ignore" keeps ignoring
 * it. False when nothing is open (nothing was dispatched).
 */
export function pressEscape(doc: Document = document): boolean {
  if (!hasOpenOverlay(doc)) return false;
  const active = doc.activeElement;
  const target =
    active instanceof HTMLElement && active !== doc.body
      ? active
      : topmostSurface(doc) ?? doc.documentElement;
  target.dispatchEvent(
    new KeyboardEvent("keydown", {
      key: "Escape",
      code: "Escape",
      keyCode: 27,
      which: 27,
      bubbles: true,
      cancelable: true,
    }),
  );
  return true;
}

/** Selectors of what a floating surface's content is rendered as. */
const SURFACE_SELECTOR =
  '[data-slot$="-content"], [data-slot="drawer-content"], [role="dialog"], [role="menu"], [role="listbox"]';

/**
 * The last-mounted floating surface, or `null`. Portals append to
 * `<body>`, so the last in document order sits on top.
 */
function topmostSurface(doc: Document): HTMLElement | null {
  const surfaces = doc.querySelectorAll<HTMLElement>(SURFACE_SELECTOR);
  return surfaces.item(surfaces.length - 1) ?? null;
}

// -- superseded ----------------------------------------------------------------

/** Stays exported only until `App.svelte` moves to {@link routeBack}. */
export interface BackContext {
  /** A modal surface App owns is open (settings, folder picker, …). */
  hasOpenSurface: boolean;
  /**
   * The Machine files screen is showing. Its toggle lives in the
   * tab strip, which is absent with no repository tab open — and
   * the screen state persists across launches — so Back must be
   * able to leave it or the user is trapped (device-verified).
   */
  machineFilesVisible: boolean;
  /** The Overview (no active repository tab) is already showing. */
  overviewVisible: boolean;
}

/** Decide what one back press should do. */
export function backAction(
  ctx: BackContext,
): "close-surface" | "close-machine-files" | "show-overview" | "stay" {
  if (ctx.hasOpenSurface) return "close-surface";
  if (ctx.machineFilesVisible) return "close-machine-files";
  if (!ctx.overviewVisible) return "show-overview";
  return "stay";
}
