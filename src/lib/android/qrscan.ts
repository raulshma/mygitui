/**
 * Android QR pairing scan (Milestone 5, spec Q9/Q52), frontend surface
 * over the `qrscan` Tauri plugin (Rust bridge in
 * `src-tauri/src/plugins/qrscan.rs`, Kotlin `QrScanActivity` in the
 * app module).
 *
 * The scan itself never crosses this bridge: the activity forwards a
 * decoded `mygitui://pair?…` payload to MainActivity as a VIEW deep
 * link, and the existing deep-link router + pairing form own the
 * ceremony from there (fingerprint pin check + Host approval,
 * Viewer grant on success). No-ops outside Tauri-Android.
 */

import { invoke } from "@tauri-apps/api/core";
import { isTauriAndroid } from "$lib/android/background";

/** True when the QR scan action can be offered (Tauri Android). */
export function canScanQr(): boolean {
  return isTauriAndroid();
}

/**
 * Opens the full-screen QR scanner on Android. Resolves once the
 * scanner is launched (the decoded payload arrives asynchronously
 * via the deep-link router). No-op elsewhere.
 */
export async function scanPairingQr(): Promise<void> {
  if (!canScanQr()) return;
  try {
    await invoke("plugin:qrscan|scan_qr");
  } catch {
    // Plugin unavailable (older APK): paste/manual pairing still works.
  }
}
