/**
 * Android home-screen widget state (Milestone 5, spec Q44), frontend
 * surface over the `widgets` Tauri plugin (Rust bridge in
 * `src-tauri/src/plugins/widgets.rs`, Kotlin `StatusWidget` in the
 * app module).
 *
 * The widget only ever displays what the frontend publishes here —
 * Host name, connection state, pending-approval count (-1 = unknown,
 * rendered as …; never a fabricated zero). Sensitive content stays
 * behind the in-app surfaces (and the app-lock gate). No-ops outside
 * Tauri-Android.
 */

import { invoke } from "@tauri-apps/api/core";
import { isTauriAndroid } from "$lib/android/background";

export interface WidgetState {
  hostName: string;
  connected: boolean;
  /** Pending AI approval count, or -1 when unknown. */
  pendingApprovals: number;
}

/** True when widget state can be published (Tauri Android). */
export function canUseWidgets(): boolean {
  return isTauriAndroid();
}

/** Publishes a fresh snapshot to every placed widget. */
export async function updateWidgetState(state: WidgetState): Promise<void> {
  if (!canUseWidgets()) return;
  try {
    await invoke("plugin:widgets|update_state", {
      hostName: state.hostName,
      connected: state.connected,
      pendingApprovals: state.pendingApprovals,
    });
  } catch {
    // Plugin unavailable (older APK): in-app surfaces unaffected.
  }
}
