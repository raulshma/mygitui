package com.raulshma.mygitui.shell

import android.app.Activity
import app.tauri.annotation.Command
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin

/**
 * Android shell integration for the phone UI. Registered from Rust via
 * `register_android_plugin("com.raulshma.mygitui.shell", "ShellPlugin")`.
 *
 * `moveToBack` is what the system back gesture does at a root screen
 * (Home, Machines, Settings with nothing pushed over it): the task goes
 * behind the launcher exactly as when Home is pressed, and this activity
 * with its WebView stays alive — open repositories, terminals and streams
 * survive the round trip and relaunching is instant. Finishing the
 * activity instead (Tauri's `app` plugin `exit`) would reload the whole
 * app on the next launch.
 */
@TauriPlugin
class ShellPlugin(private val activity: Activity) : Plugin(activity) {

  // `{moved, error?}`: `moved` is false when the task could not be moved
  // (the app then simply stays in front).
  @Command
  fun moveToBack(invoke: Invoke) {
    activity.runOnUiThread {
      val ret = JSObject()
      try {
        ret.put("moved", activity.moveTaskToBack(true))
      } catch (e: Exception) {
        ret.put("moved", false)
        ret.put("error", e.message)
      }
      invoke.resolve(ret)
    }
  }
}
