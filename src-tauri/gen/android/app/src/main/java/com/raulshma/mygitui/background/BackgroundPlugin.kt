package com.raulshma.mygitui.background

import android.app.Activity
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import androidx.core.app.ActivityCompat
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin

@InvokeArg
class SetModeArgs {
  var mode: String = "off"
}

@InvokeArg
class PostNotificationArgs {
  var id: Int = 0
  var title: String = ""
  var body: String = ""
  var deepLink: String? = null
  var ongoing: Boolean = false
}

@InvokeArg
class CancelNotificationArgs {
  var id: Int = 0
}

/**
 * Android background connection + notifications bridge (Milestone 5,
 * spec Q19/Q20/Q45). Registered from Rust via
 * `register_android_plugin("com.raulshma.mygitui.background",
 * "BackgroundPlugin")`; commands arrive as mobile-plugin invokes:
 * `setMode` starts/stops the persistent-connection foreground service,
 * `postNotification` posts a Host-alert notification whose tap target
 * is a `mygitui://` deep link (routed by the existing deep-link
 * plugin + frontend router), `cancelNotification` dismisses one.
 *
 * Modes: "off" stops the service (battery saver — reconnect on next
 * open); "active" and "always" both keep the service running — the
 * frontend decides lifetime ("active" starts it while tasks run and
 * stops it when they finish; "always" leaves it up). The service
 * itself only holds an ongoing notification; the Rust Host client in
 * the app process does the actual reconnect work.
 */
@TauriPlugin
class BackgroundPlugin(private val activity: Activity) : Plugin(activity) {

  @Command
  fun setMode(invoke: Invoke) {
    val args = invoke.parseArgs(SetModeArgs::class.java)
    // Notification permission is requested the first time a mode that
    // shows foreground-service/alert notifications is enabled; the
    // result is asynchronous and unhandled in this slice (the system
    // prompt simply appears, and posting no-ops until granted).
    maybeRequestNotificationPermission()
    val intent = Intent(activity, ConnectionService::class.java)
    try {
      if (args.mode == "off") {
        activity.stopService(intent)
      } else {
        ContextCompat.startForegroundService(activity, intent)
      }
    } catch (_: Exception) {
      // Foreground-service start can be refused (background-start
      // rules); the frontend surfaces connection state regardless.
    }
    val ret = JSObject()
    ret.put("mode", args.mode)
    invoke.resolve(ret)
  }

  @Command
  fun postNotification(invoke: Invoke) {
    val args = invoke.parseArgs(PostNotificationArgs::class.java)
    maybeRequestNotificationPermission()
    ensureAlertsChannel()
    val builder = NotificationCompat.Builder(activity, ALERTS_CHANNEL_ID)
      .setSmallIcon(android.R.drawable.ic_dialog_info)
      .setContentTitle(args.title)
      .setContentText(args.body)
      .setStyle(NotificationCompat.BigTextStyle().bigText(args.body))
      .setAutoCancel(!args.ongoing)
      .setOngoing(args.ongoing)
    val deepLink = args.deepLink
    if (!deepLink.isNullOrEmpty()) {
      val openIntent = Intent(Intent.ACTION_VIEW, Uri.parse(deepLink)).apply {
        flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP
        setPackage(activity.packageName)
      }
      val pending = PendingIntent.getActivity(
        activity,
        args.id,
        openIntent,
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
      )
      builder.setContentIntent(pending)
    }
    try {
      NotificationManagerCompat.from(activity).notify(args.id, builder.build())
    } catch (_: SecurityException) {
      // POST_NOTIFICATIONS not granted (API 33+): posting no-ops.
    }
    val ret = JSObject()
    ret.put("id", args.id)
    invoke.resolve(ret)
  }

  @Command
  fun cancelNotification(invoke: Invoke) {
    val args = invoke.parseArgs(CancelNotificationArgs::class.java)
    NotificationManagerCompat.from(activity).cancel(args.id)
    invoke.resolve()
  }

  private fun ensureAlertsChannel() {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
    val manager =
      activity.getSystemService(NotificationManager::class.java) ?: return
    if (manager.getNotificationChannel(ALERTS_CHANNEL_ID) == null) {
      manager.createNotificationChannel(
        NotificationChannel(
          ALERTS_CHANNEL_ID,
          "Host alerts",
          NotificationManager.IMPORTANCE_DEFAULT,
        ).apply {
          description = "Approvals, task results and connection alerts from your Host"
        },
      )
    }
  }

  private fun maybeRequestNotificationPermission() {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
    val granted = ContextCompat.checkSelfPermission(
      activity,
      android.Manifest.permission.POST_NOTIFICATIONS,
    ) == PackageManager.PERMISSION_GRANTED
    if (!granted) {
      ActivityCompat.requestPermissions(
        activity,
        arrayOf(android.Manifest.permission.POST_NOTIFICATIONS),
        REQUEST_POST_NOTIFICATIONS,
      )
    }
  }

  companion object {
    const val ALERTS_CHANNEL_ID = "mygitui-alerts"
    private const val REQUEST_POST_NOTIFICATIONS = 9410
  }
}
