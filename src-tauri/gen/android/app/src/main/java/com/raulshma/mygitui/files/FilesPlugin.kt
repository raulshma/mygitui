package com.raulshma.mygitui.files

import android.app.Activity
import android.content.Intent
import app.tauri.annotation.Command
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin

/**
 * Android file-picker bridge (Milestone 5/7, spec Q40/Q46): registered
 * from Rust via `register_android_plugin("com.raulshma.mygitui.files",
 * "FilesPlugin")`. `pickFiles` opens the system storage-access picker
 * ([FilePickActivity]); picked `content://` URIs are copied into the
 * cache inbox and forwarded to MainActivity as a synthetic
 * `mygitui://share?file=…` deep link, so the existing share-import
 * path (active-repo import with cut semantics) owns delivery. No
 * broad storage permission is ever requested — the picker grant is
 * per-URI and user-mediated.
 */
@TauriPlugin
class FilesPlugin(private val activity: Activity) : Plugin(activity) {

  @Command
  fun pickFiles(invoke: Invoke) {
    val intent = Intent(activity, FilePickActivity::class.java)
    intent.flags = Intent.FLAG_ACTIVITY_NEW_TASK
    activity.startActivity(intent)
    val ret = JSObject()
    ret.put("launched", true)
    invoke.resolve(ret)
  }
}
