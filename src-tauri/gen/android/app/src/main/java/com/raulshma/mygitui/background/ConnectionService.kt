package com.raulshma.mygitui.background

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat

/**
 * Persistent-connection foreground service (Milestone 5, spec Q19):
 * its ongoing notification keeps the app process (and with it the
 * Rust Host client + WebSocket) alive while backgrounded, per the
 * frontend-selected mode ("active" while tasks run, "always" until
 * turned off). Declared `dataSync` in the manifest — the closest
 * foreground-service type for a long-lived network connection.
 */
class ConnectionService : Service() {

  override fun onBind(intent: Intent?): IBinder? = null

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    ensureChannel()
    val notification = NotificationCompat.Builder(this, CHANNEL_ID)
      .setSmallIcon(android.R.drawable.stat_sys_upload)
      .setContentTitle("mygitui connected")
      .setContentText("Keeping your Host connection alive")
      .setOngoing(true)
      .setContentIntent(openAppIntent())
      .build()
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
      startForeground(
        NOTIFICATION_ID,
        notification,
        ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
      )
    } else {
      startForeground(NOTIFICATION_ID, notification)
    }
    return START_STICKY
  }

  private fun openAppIntent(): PendingIntent {
    val intent = Intent(this, Class.forName("com.raulshma.mygitui.MainActivity")).apply {
      flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP
    }
    return PendingIntent.getActivity(
      this,
      NOTIFICATION_ID,
      intent,
      PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )
  }

  private fun ensureChannel() {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
    val manager = getSystemService(NotificationManager::class.java) ?: return
    if (manager.getNotificationChannel(CHANNEL_ID) == null) {
      manager.createNotificationChannel(
        NotificationChannel(
          CHANNEL_ID,
          "Connection",
          NotificationManager.IMPORTANCE_LOW,
        ).apply { description = "Persistent Host connection indicator" },
      )
    }
  }

  companion object {
    const val CHANNEL_ID = "mygitui-connection"
    const val NOTIFICATION_ID = 1001
  }
}
