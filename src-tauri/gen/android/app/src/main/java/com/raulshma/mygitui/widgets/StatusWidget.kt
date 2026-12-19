package com.raulshma.mygitui.widgets

import android.app.PendingIntent
import android.appwidget.AppWidgetManager
import android.appwidget.AppWidgetProvider
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.widget.RemoteViews
import com.raulshma.mygitui.R

/**
 * Home-screen status widget (Milestone 5, spec Q44): Host connection
 * state + pending AI approvals, fed by the frontend via
 * [WidgetsPlugin.updateState] into SharedPreferences (the widget
 * process reads them on every update — no service needed). Tapping
 * the widget opens the app at the resume shortcut
 * (`mygitui://shortcut/resume`, existing deep-link route). Sensitive
 * detail stays behind the app-lock gate: the widget only ever shows
 * counts/status the frontend chose to publish.
 */
class StatusWidget : AppWidgetProvider() {

  override fun onUpdate(
    context: Context,
    appWidgetManager: AppWidgetManager,
    appWidgetIds: IntArray,
  ) {
    for (id in appWidgetIds) {
      appWidgetManager.updateAppWidget(id, buildViews(context))
    }
  }

  companion object {
    const val PREFS_NAME = "mygitui-widget"
    const val KEY_HOST = "hostName"
    const val KEY_CONNECTED = "connected"
    const val KEY_APPROVALS = "pendingApprovals"

    /** Rebuilds every placed widget from the stored snapshot. */
    fun updateAll(context: Context) {
      val manager = AppWidgetManager.getInstance(context)
      val ids = manager.getAppWidgetIds(
        ComponentName(context, StatusWidget::class.java),
      )
      for (id in ids) {
        manager.updateAppWidget(id, buildViews(context))
      }
    }

    private fun buildViews(context: Context): RemoteViews {
      val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
      val host = prefs.getString(KEY_HOST, null)
      val connected = prefs.getBoolean(KEY_CONNECTED, false)
      // -1 = frontend has not published a count yet (shown as …,
      // never as a fabricated zero).
      val approvals = prefs.getInt(KEY_APPROVALS, -1)

      val views = RemoteViews(context.packageName, R.layout.widget_status)
      views.setTextViewText(
        R.id.widget_title,
        if (host.isNullOrEmpty()) "mygitui" else "mygitui · $host",
      )
      views.setTextViewText(
        R.id.widget_status,
        if (connected) "Connected" else "Not connected",
      )
      views.setTextViewText(
        R.id.widget_approvals,
        if (approvals < 0) "Approvals: …" else "Approvals: $approvals",
      )

      val openIntent = Intent(Intent.ACTION_VIEW, Uri.parse("mygitui://shortcut/resume")).apply {
        flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP
        setPackage(context.packageName)
      }
      val pending = PendingIntent.getActivity(
        context,
        0,
        openIntent,
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
      )
      views.setOnClickPendingIntent(R.id.widget_root, pending)
      return views
    }
  }
}
