/**
 * Android shell integration for the phone UI, frontend surface over the
 * `shell` Tauri plugin (Rust bridge in `src-tauri/src/plugins/shell.rs`,
 * Kotlin `ShellPlugin` in the app module).
 */

import { invoke } from "@tauri-apps/api/core";
import { isTauriAndroid } from "$lib/android/background";

/**
 * Back at a root screen (Home, Machines, Settings with nothing pushed
 * over it): puts the app behind the launcher the way Home does, so open
 * repositories, terminals and streams survive and the next launch resumes
 * instantly. Resolves `false` anywhere else, or when the task could not
 * be moved — the app then simply stays in front. Never rejects.
 */
export async function backgroundApp(): Promise<boolean> {
  if (!isTauriAndroid()) return false;
  try {
    const result = await invoke<{ moved?: boolean }>("plugin:shell|move_to_back");
    return result?.moved !== false;
  } catch {
    return false;
  }
}
