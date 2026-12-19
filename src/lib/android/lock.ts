/**
 * Android app lock (Milestone 5, spec Q64), frontend surface over the
 * `lock` Tauri plugin (Rust bridge in `src-tauri/src/plugins/lock.rs`,
 * Kotlin `LockPlugin` BiometricPrompt bridge in the app module).
 *
 * Opt-in pref (`mygitui.androidAppLock.enabled`, default off): when
 * on, returning to the app after backgrounding shows the lock screen
 * (App.svelte) until authentication succeeds. Locking intervals
 * (immediate/1m/5m/15m from Q64) collapse to immediate-on-return in
 * this slice; unavailable biometrics fail closed at the lock screen
 * with an explanatory message rather than silently unlocking.
 * No-ops outside Tauri-Android.
 */

import { invoke } from "@tauri-apps/api/core";
import { isTauriAndroid } from "$lib/android/background";

/** Preference key for the opt-in app lock. */
export const APP_LOCK_PREF_KEY = "mygitui.androidAppLock.enabled";

/** True when app lock can be offered (Tauri Android). */
export function canAppLock(): boolean {
  return isTauriAndroid();
}

function prefStorage(): Pick<Storage, "getItem" | "setItem" | "removeItem"> | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/** Stored app-lock opt-in (default off). */
export function getAppLockEnabled(): boolean {
  try {
    return prefStorage()?.getItem(APP_LOCK_PREF_KEY) === "1";
  } catch {
    return false;
  }
}

/** Persists the app-lock opt-in. */
export function setAppLockEnabled(on: boolean): void {
  try {
    const store = prefStorage();
    if (!store) return;
    if (on) store.setItem(APP_LOCK_PREF_KEY, "1");
    else store.removeItem(APP_LOCK_PREF_KEY);
  } catch {
    // Storage unavailable — the toggle simply does not persist.
  }
}

export interface AuthenticateResult {
  authenticated: boolean;
  /** No biometric/credential setup exists to authenticate with. */
  unavailable: boolean;
  code: number;
  error: string | null;
}

/**
 * Shows the system biometric prompt. Resolves (never rejects) with
 * the outcome; outside Android resolves unavailable.
 */
export async function authenticateForUnlock(): Promise<AuthenticateResult> {
  if (!canAppLock()) {
    return { authenticated: false, unavailable: true, code: -1, error: null };
  }
  try {
    const result = await invoke<AuthenticateResult>("plugin:lock|authenticate");
    return {
      authenticated: result.authenticated === true,
      unavailable: result.unavailable === true,
      code: typeof result.code === "number" ? result.code : -1,
      error: result.error ?? null,
    };
  } catch (err) {
    return {
      authenticated: false,
      unavailable: true,
      code: -1,
      error: err instanceof Error ? err.message : String(err),
    };
  }
}
