/**
 * Android background-connection modes + notifications (Milestone 5,
 * spec Q19/Q20/Q45), frontend surface over the `background` Tauri
 * plugin (Rust bridge in `src-tauri/src/plugins/background.rs`,
 * Kotlin `BackgroundPlugin`/`ConnectionService` in the app module).
 *
 * Modes (Q19):
 * - `off` — battery saver: no service; reconnect on next open.
 * - `active` — default: service runs while Host tasks are active
 *   (callers start/stop via {@link applyBackgroundMode} transitions).
 * - `always` — persistent connection with the ongoing notification.
 *
 * Everything no-ops outside Tauri-Android (desktop/browser), so Hosts
 * UI can call these unconditionally behind {@link isTauriAndroid}.
 */

import { invoke } from "@tauri-apps/api/core";
import { isTauri } from "$lib/entry/dragdrop";

export type BackgroundMode = "off" | "active" | "always";

/** Preference key mirroring the other `mygitui.*` client prefs. */
export const BACKGROUND_MODE_PREF_KEY = "mygitui.androidBackgroundMode";

/**
 * True inside the Tauri Android WebView. Detection: Tauri internals
 * present AND an Android UA (the Android system WebView always
 * carries `Android` in its UA string; desktop/browsers do not).
 */
export function isTauriAndroid(): boolean {
  return (
    isTauri() &&
    typeof navigator !== "undefined" &&
    /Android/.test(navigator.userAgent)
  );
}

function prefStorage(): Pick<Storage, "getItem" | "setItem" | "removeItem"> | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/** Stored mode; defaults to `active` (spec Q19) and tolerates junk. */
export function getBackgroundMode(): BackgroundMode {
  try {
    const raw = prefStorage()?.getItem(BACKGROUND_MODE_PREF_KEY);
    if (raw === "off" || raw === "always" || raw === "active") return raw;
  } catch {
    // Storage unavailable — fall through to the default.
  }
  return "active";
}

/**
 * Persists the mode and applies it to the Android service: `off`
 * stops it; `active`/`always` start it. (The active-vs-always
 * lifetime difference is caller-driven: an `active` client stops the
 * service when no tasks run; see module doc.)
 */
export async function setBackgroundMode(mode: BackgroundMode): Promise<void> {
  try {
    const store = prefStorage();
    if (store) {
      if (mode === "active") store.removeItem(BACKGROUND_MODE_PREF_KEY);
      else store.setItem(BACKGROUND_MODE_PREF_KEY, mode);
    }
  } catch {
    // Best effort persistence; the in-memory apply below still runs.
  }
  await applyBackgroundMode(mode);
}

/** Applies a mode to the native service without touching the pref. */
export async function applyBackgroundMode(mode: BackgroundMode): Promise<void> {
  if (!isTauriAndroid()) return;
  try {
    await invoke("plugin:background|set_mode", { mode });
  } catch {
    // Plugin unavailable (older APK): connection behavior is unchanged.
  }
}

export interface PostNotificationArgs {
  /** Stable per-alert id so updates replace, not stack. */
  id: number;
  title: string;
  body: string;
  /** `mygitui://…` URL opened on tap (routed by the deep-link router). */
  deepLink?: string;
  /** Ongoing (non-dismissable) notification, e.g. connection status. */
  ongoing?: boolean;
}

/** Posts a Host-alert notification on Android; no-op elsewhere. */
export async function postAndroidNotification(
  args: PostNotificationArgs,
): Promise<void> {
  if (!isTauriAndroid()) return;
  try {
    await invoke("plugin:background|post_notification", {
      id: args.id,
      title: args.title,
      body: args.body,
      deepLink: args.deepLink ?? null,
      ongoing: args.ongoing ?? false,
    });
  } catch {
    // Older APK without the plugin: alerts remain in-app only.
  }
}

/** Dismisses a posted notification by id; no-op outside Android. */
export async function cancelAndroidNotification(id: number): Promise<void> {
  if (!isTauriAndroid()) return;
  try {
    await invoke("plugin:background|cancel_notification", { id });
  } catch {
    // See postAndroidNotification.
  }
}
