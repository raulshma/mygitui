/**
 * Android system file picker (Milestone 5/7, spec Q40/Q46), frontend
 * surface over the `files` Tauri plugin (Rust bridge in
 * `src-tauri/src/plugins/files.rs`, Kotlin `FilePickActivity` in the
 * app module).
 *
 * Picked files never cross this bridge as bytes: the activity copies
 * them into the cache inbox and forwards a synthetic
 * `mygitui://share?file=…` deep link, so the existing share-import
 * (into the active repository, cut semantics) owns delivery — same
 * path as system shares. Access is per-URI via the system picker;
 * no broad storage permission. No-ops outside Tauri-Android.
 */

import { invoke } from "@tauri-apps/api/core";
import { isTauriAndroid } from "$lib/android/background";

/** True when the file picker action can be offered (Tauri Android). */
export function canPickFiles(): boolean {
  return isTauriAndroid();
}

/**
 * Opens the system multi-select file picker on Android. Resolves once
 * launched (picked files arrive via the share-import deep link).
 * No-op elsewhere.
 */
export async function pickFiles(): Promise<void> {
  if (!canPickFiles()) return;
  try {
    await invoke("plugin:files|pick_files");
  } catch {
    // Plugin unavailable (older APK): shares/drag-drop still work.
  }
}
