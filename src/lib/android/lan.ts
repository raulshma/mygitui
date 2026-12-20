/**
 * Android local-network access, frontend surface over the `lan` Tauri
 * plugin (Rust bridge in `src-tauri/src/plugins/lan.rs`, Kotlin
 * `LanPlugin` in the app module).
 *
 * Android 17 blocks LAN access for apps targeting API 37 — mDNS Host
 * discovery and outgoing TCP to paired Hosts on private addresses
 * included — until the user grants the `ACCESS_LOCAL_NETWORK` runtime
 * permission. Screens that find or pair Hosts ask in context
 * ({@link requestLanAccess}); a denial the system no longer prompts for
 * gets {@link openAppSettings}. Nothing is required anywhere else:
 * every call resolves as granted outside Android.
 */

import { invoke } from "@tauri-apps/api/core";
import { isTauriAndroid } from "$lib/android/background";

export interface LanAccess {
  /** The platform gates LAN access behind a runtime permission. */
  required: boolean;
  granted: boolean;
  /** The system dialog can still be shown (not asked yet, or still explaining). */
  canAsk: boolean;
  /** The user denied before and the system would show a rationale. */
  shouldExplain: boolean;
}

/** Access state where nothing is required (desktop, browser). */
export const LAN_ACCESS_OPEN: Readonly<LanAccess> = Object.freeze({
  required: false,
  granted: true,
  canAsk: false,
  shouldExplain: false,
});

function normalize(raw: Partial<LanAccess> | null | undefined): LanAccess {
  const required = raw?.required === true;
  const granted = !required || raw?.granted === true;
  return {
    required,
    granted,
    // Asking is allowed until the platform says otherwise.
    canAsk: !granted && raw?.canAsk !== false,
    shouldExplain: !granted && raw?.shouldExplain === true,
  };
}

/** Current access state. Never rejects: an unreachable bridge reports open. */
export async function lanAccess(): Promise<LanAccess> {
  if (!isTauriAndroid()) return { ...LAN_ACCESS_OPEN };
  try {
    return normalize(await invoke<Partial<LanAccess>>("plugin:lan|status"));
  } catch {
    // Without the bridge there is nothing to ask for either; leaving the
    // features unblocked beats parking them behind a prompt that cannot show.
    return { ...LAN_ACCESS_OPEN };
  }
}

/**
 * Shows the system dialog when it can still be shown; resolves when it
 * closes with the resulting state. Never rejects.
 */
export async function requestLanAccess(): Promise<LanAccess> {
  if (!isTauriAndroid()) return { ...LAN_ACCESS_OPEN };
  try {
    return normalize(await invoke<Partial<LanAccess>>("plugin:lan|request"));
  } catch {
    return lanAccess();
  }
}

/** Opens the app's system settings page (for a denial the dialog no longer covers). */
export async function openAppSettings(): Promise<boolean> {
  if (!isTauriAndroid()) return false;
  try {
    const result = await invoke<{ opened?: boolean }>("plugin:lan|open_settings");
    return result?.opened === true;
  } catch {
    return false;
  }
}

/**
 * Makes sure LAN access is granted before dialing or browsing for a
 * Host: resolves `true` when it is (immediately where nothing is
 * required), `false` when the user declined or the dialog cannot be
 * shown — the caller then points at the address entry / settings.
 */
export async function ensureLanAccess(): Promise<boolean> {
  const status = await lanAccess();
  if (status.granted) return true;
  if (!status.canAsk) return false;
  return (await requestLanAccess()).granted;
}
