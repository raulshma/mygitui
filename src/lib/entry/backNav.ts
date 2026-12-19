/**
 * Android hardware-back routing (spec Q30): in the Tauri Android
 * WebView the back button pops browser history — with no entries it
 * would finish the activity mid-task. App pushes a sentinel history
 * entry on Android only and routes each back press here: close the
 * topmost transient surface first, else fall back to the Overview,
 * else stay (re-push the sentinel; the app never exits mid-session —
 * Android Home/recents remain the way out, matching typical task
 * apps). Desktop is untouched: the listener only installs when
 * `isAndroidWebView` holds.
 */

export type BackAction =
  | "close-surface"
  | "close-machine-files"
  | "show-overview"
  | "stay";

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
export function backAction(ctx: BackContext): BackAction {
  if (ctx.hasOpenSurface) return "close-surface";
  if (ctx.machineFilesVisible) return "close-machine-files";
  if (!ctx.overviewVisible) return "show-overview";
  return "stay";
}

/** True only inside the Tauri Android WebView (never desktop/web). */
export function isAndroidWebView(userAgent: string, tauri: boolean): boolean {
  return tauri && /Android/i.test(userAgent);
}
