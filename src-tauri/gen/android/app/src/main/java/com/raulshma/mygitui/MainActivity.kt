package com.raulshma.mygitui

import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.provider.OpenableColumns
import androidx.activity.enableEdgeToEdge
import com.raulshma.mygitui.lan.LanPlugin
import java.io.File

class MainActivity : TauriActivity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    // Edge-to-edge: the WebView draws behind the status/navigation
    // bars and the display cutout (cutout mode "shortEdges" in the
    // manifest); the web app pads by env(safe-area-inset-*) itself
    // (viewport-fit=cover in index.html, .app-shell in src/app.css),
    // and adjustResize in the manifest makes the layout viewport
    // shrink for the keyboard. Must run before super.onCreate,
    // which creates the WebView.
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    // Cold-start share (Milestone 5): the launch intent may be
    // ACTION_SEND; forward it through the deep-link channel as a
    // synthetic mygitui://share VIEW intent.
    forwardShareIntent(intent)
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    setIntent(intent)
    forwardShareIntent(intent)
  }

  // The generated activity chain has no override for this; the lan
  // plugin holds its `request` invoke open until the local-network
  // permission dialog closes, and this is where that result lands.
  override fun onRequestPermissionsResult(
    requestCode: Int,
    permissions: Array<out String>,
    grantResults: IntArray,
  ) {
    super.onRequestPermissionsResult(requestCode, permissions, grantResults)
    LanPlugin.onPermissionResult(requestCode, grantResults)
  }

  // The deep-link plugin only forwards ACTION_VIEW data URLs
  // (DeepLinkPlugin.onNewIntent / load), so system share-sheet
  // payloads are re-packaged as mygitui://share?text=…&file=… VIEW
  // intents and re-dispatched through the same PluginManager.
  // Cold-start delivery is recovered by the frontend's getCurrent()
  // replay (the plugin stores currentUrl even pre-channel).
  //
  // Shared file URIs are content:// streams the webview cannot open,
  // so each is first copied into cacheDir/shared-inbox/ and only the
  // resulting absolute path crosses the bridge; the frontend imports
  // those paths into the active repo (cut semantics clean the cache).
  @Suppress("DEPRECATION")
  private fun forwardShareIntent(intent: Intent?) {
    if (intent == null) return
    val uris = mutableListOf<Uri>()
    val text: String? = when (intent.action) {
      Intent.ACTION_SEND -> {
        intent.getParcelableExtra<Uri>(Intent.EXTRA_STREAM)?.let { uris.add(it) }
        intent.getStringExtra(Intent.EXTRA_TEXT)
      }
      Intent.ACTION_SEND_MULTIPLE -> {
        intent.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM)?.let { uris.addAll(it) }
        intent.getStringExtra(Intent.EXTRA_TEXT)
      }
      else -> return
    }
    if (text.isNullOrEmpty() && uris.isEmpty()) return

    val builder = Uri.Builder().scheme("mygitui").authority("share")
    if (!text.isNullOrEmpty()) {
      builder.appendQueryParameter("text", text.take(MAX_SHARE_TEXT_CHARS))
    }
    uris.take(MAX_SHARE_STREAMS).forEachIndexed { index, uri ->
      copySharedUriToCache(uri, index)?.let { file ->
        builder.appendQueryParameter("file", file.absolutePath)
      }
    }

    val viewIntent = Intent(Intent.ACTION_VIEW, builder.build())
    getPluginManager().onNewIntent(viewIntent)
  }

  // Copies one shared content URI into the inbox cache under a
  // sanitized, de-duplicated display name. Null on any failure (the
  // payload is dropped from the bridge URL, never half-forwarded).
  // Runs on the main thread from the intent callbacks — share files
  // are user-paced and typical sizes are small; a future slice can
  // move this to a background thread + queued delivery.
  private fun copySharedUriToCache(uri: Uri, index: Int): File? {
    val resolver = contentResolver
    var displayName: String? = null
    try {
      resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
        if (cursor.moveToFirst()) displayName = cursor.getString(0)
      }
    } catch (_: Exception) {
      // Fall through to the generated name below.
    }
    val sanitized = (displayName ?: "shared-$index")
      .replace(Regex("[^A-Za-z0-9._-]"), "_")
      .trim('_', '.')
      .ifBlank { "shared-$index" }
    val dir = File(cacheDir, "shared-inbox").apply { mkdirs() }
    var dest = File(dir, sanitized)
    var suffix = 2
    while (dest.exists()) {
      dest = File(dir, "${sanitized}_$suffix")
      suffix++
    }
    return try {
      val input = resolver.openInputStream(uri) ?: return null
      input.use { stream -> dest.outputStream().use { stream.copyTo(it) } }
      dest
    } catch (_: Exception) {
      dest.delete()
      null
    }
  }

  companion object {
    // Keep the synthesized URL well under intent-size limits; the
    // frontend re-validates everything it routes anyway.
    private const val MAX_SHARE_TEXT_CHARS = 10_000
    private const val MAX_SHARE_STREAMS = 20
  }
}
