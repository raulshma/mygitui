package com.raulshma.mygitui.qrscan

import android.app.Activity
import android.content.Intent
import app.tauri.annotation.Command
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin

/**
 * QR pairing scan bridge (Milestone 5, spec Q9/Q52). Registered from
 * Rust via `register_android_plugin("com.raulshma.mygitui.qrscan",
 * "QrScanPlugin")`. `scanQr` opens [QrScanActivity]; a decoded
 * `mygitui://pair?…` payload is handed back to MainActivity as a VIEW
 * deep link, so the existing deep-link plugin + frontend router own
 * the pairing ceremony from there (no payload crosses this bridge).
 */
@TauriPlugin
class QrScanPlugin(private val activity: Activity) : Plugin(activity) {

  @Command
  fun scanQr(invoke: Invoke) {
    val intent = Intent(activity, QrScanActivity::class.java)
    // The scan activity stacks above MainActivity; CLEAR_TOP is not
    // wanted here (back should return to the pairing screen).
    intent.flags = Intent.FLAG_ACTIVITY_NEW_TASK
    activity.startActivity(intent)
    val ret = JSObject()
    ret.put("launched", true)
    invoke.resolve(ret)
  }
}
