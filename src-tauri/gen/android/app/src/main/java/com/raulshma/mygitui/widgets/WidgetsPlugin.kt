package com.raulshma.mygitui.widgets

import android.app.Activity
import android.content.Context
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin

@InvokeArg
class UpdateStateArgs {
  var hostName: String = ""
  var connected: Boolean = false
  // -1 = unknown (frontend has no count seam); rendered as … .
  var pendingApprovals: Int = -1
}

/**
 * Widget-state bridge (Milestone 5, spec Q44): registered from Rust
 * via `register_android_plugin("com.raulshma.mygitui.widgets",
 * "WidgetsPlugin")`. `updateState` stores the frontend-published
 * snapshot and re-renders every placed [StatusWidget].
 */
@TauriPlugin
class WidgetsPlugin(private val activity: Activity) : Plugin(activity) {

  @Command
  fun updateState(invoke: Invoke) {
    val args = invoke.parseArgs(UpdateStateArgs::class.java)
    activity.getSharedPreferences(StatusWidget.PREFS_NAME, Context.MODE_PRIVATE)
      .edit()
      .putString(StatusWidget.KEY_HOST, args.hostName)
      .putBoolean(StatusWidget.KEY_CONNECTED, args.connected)
      .putInt(StatusWidget.KEY_APPROVALS, args.pendingApprovals)
      .apply()
    StatusWidget.updateAll(activity)
    val ret = JSObject()
    ret.put("updated", true)
    invoke.resolve(ret)
  }
}
