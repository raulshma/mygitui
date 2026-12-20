package com.raulshma.mygitui.lan

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.provider.Settings
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.util.concurrent.atomic.AtomicReference

@InvokeArg
class MulticastLockArgs {
  var acquire: Boolean = false
}

/**
 * Local-network access bridge for Host discovery and direct-TCP
 * pairing. Registered from Rust via
 * `register_android_plugin("com.raulshma.mygitui.lan", "LanPlugin")`.
 *
 * Android 17 blocks LAN access for apps targeting API 37 until the user
 * grants the `ACCESS_LOCAL_NETWORK` runtime permission: mDNS resolution
 * and outgoing TCP to private addresses included, so without it the app
 * neither finds Hosts nor pairs with a typed address. `status` reports
 * the state, `request` shows the system dialog and resolves when it
 * closes (MainActivity forwards the result here), and `openSettings`
 * covers a denial the system will no longer prompt for. Separately,
 * mDNS answers are multicast, which Android screens out over Wi-Fi
 * unless a MulticastLock is held (`multicastLock`, taken while a
 * discovery browse runs).
 */
@TauriPlugin
class LanPlugin(private val activity: Activity) : Plugin(activity) {

  init {
    owner.set(this)
  }

  // `{required, granted, canAsk, shouldExplain}`: `required` is false
  // before Android 17 (LAN access is implicit there, `granted` follows).
  @Command
  fun status(invoke: Invoke) {
    invoke.resolve(state())
  }

  @Command
  fun request(invoke: Invoke) {
    if (!required() || granted()) {
      invoke.resolve(state())
      return
    }
    // The dialog outlives this command: hold the invoke and resolve it
    // from MainActivity's permission-result callback. A second request
    // settles the first one instead of leaving it open forever.
    pending.getAndSet(invoke)?.let { previous -> previous.resolve(state(granted = false)) }
    markRequested()
    activity.runOnUiThread {
      try {
        ActivityCompat.requestPermissions(activity, arrayOf(PERMISSION), REQUEST_LOCAL_NETWORK)
      } catch (e: Exception) {
        pending.getAndSet(null)?.let { stuck ->
          stuck.resolve(state(granted = false).also { it.put("error", "permission request failed: ${e.message}") })
        }
      }
    }
  }

  @Command
  fun openSettings(invoke: Invoke) {
    activity.runOnUiThread {
      val ret = JSObject()
      try {
        val intent = Intent(
          Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
          Uri.fromParts("package", activity.packageName, null),
        ).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        activity.startActivity(intent)
        ret.put("opened", true)
      } catch (e: Exception) {
        ret.put("opened", false)
        ret.put("error", e.message)
      }
      invoke.resolve(ret)
    }
  }

  @Command
  fun multicastLock(invoke: Invoke) {
    val args = invoke.parseArgs(MulticastLockArgs::class.java)
    val ret = JSObject()
    try {
      // Releasing never creates one: there is nothing to release.
      val lock = if (args.acquire) multicastLock() else lock
      if (args.acquire) {
        if (lock?.isHeld == false) lock.acquire()
      } else if (lock?.isHeld == true) {
        lock.release()
      }
      ret.put("held", lock?.isHeld == true)
    } catch (e: Exception) {
      // No Wi-Fi or the service refused: discovery degrades to manual
      // address entry, never a failure of the app.
      ret.put("held", false)
      ret.put("error", e.message)
    }
    invoke.resolve(ret)
  }

  @Volatile
  private var lock: WifiManager.MulticastLock? = null

  // One lock for the plugin's life: two threads creating it would hold
  // one of them for good, the plugin being none the wiser.
  @Synchronized
  private fun multicastLock(): WifiManager.MulticastLock? {
    lock?.let { return it }
    val wifi = activity.applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
    return wifi?.createMulticastLock("mygitui-mdns")?.also { lock = it }
  }

  private fun state(granted: Boolean = granted()): JSObject {
    val ret = JSObject()
    ret.put("required", required())
    ret.put("granted", granted)
    // Rationale is only meaningful while denied; asking for it on a
    // granted permission reports false regardless.
    val shouldExplain = !granted && required() &&
      ActivityCompat.shouldShowRequestPermissionRationale(activity, PERMISSION)
    // The system stops showing the dialog after repeated denials; until
    // the first request, and while it still explains, asking is allowed.
    ret.put("canAsk", !granted && required() && (!requestedBefore() || shouldExplain))
    ret.put("shouldExplain", shouldExplain)
    return ret
  }

  private fun granted(): Boolean =
    !required() ||
      ContextCompat.checkSelfPermission(activity, PERMISSION) == PackageManager.PERMISSION_GRANTED

  private fun markRequested() {
    activity.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit().putBoolean(KEY_REQUESTED, true).apply()
  }

  private fun requestedBefore(): Boolean =
    activity.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getBoolean(KEY_REQUESTED, false)

  companion object {
    // Introduced by the Android 17 SDK (API 37); the literal keeps the
    // source buildable against an older compile SDK.
    private const val PERMISSION = "android.permission.ACCESS_LOCAL_NETWORK"
    // Request codes are app-wide: 9410 is POST_NOTIFICATIONS, 9411 the
    // camera (QrScanActivity), 9412 the file pick.
    private const val REQUEST_LOCAL_NETWORK = 9413
    private const val PREFS = "mygitui_lan"
    private const val KEY_REQUESTED = "local_network_requested"
    // Android 17 (API 37): LAN access becomes an opt-in runtime permission.
    private const val API_LOCAL_NETWORK_PERMISSION = 37

    private val pending = AtomicReference<Invoke?>(null)
    private val owner = AtomicReference<LanPlugin?>(null)

    fun required(): Boolean = Build.VERSION.SDK_INT >= API_LOCAL_NETWORK_PERMISSION

    /**
     * Result of the runtime request, forwarded from MainActivity's
     * `onRequestPermissionsResult`. Resolves the invoke held by
     * `request`. Returns false when the request code is not ours.
     */
    fun onPermissionResult(requestCode: Int, grantResults: IntArray): Boolean {
      if (requestCode != REQUEST_LOCAL_NETWORK) return false
      val granted = grantResults.isNotEmpty() && grantResults[0] == PackageManager.PERMISSION_GRANTED
      val invoke = pending.getAndSet(null)
      val plugin = owner.get()
      if (invoke != null && plugin != null) invoke.resolve(plugin.state(granted))
      return true
    }
  }
}
