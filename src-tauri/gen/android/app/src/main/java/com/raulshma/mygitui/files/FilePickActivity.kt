package com.raulshma.mygitui.files

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.provider.OpenableColumns
import androidx.appcompat.app.AppCompatActivity
import java.io.File

/**
 * System-picker trampoline (Milestone 5/7, spec Q40/Q46): launches
 * `ACTION_OPEN_DOCUMENT` (multi-select, any type), copies each picked
 * `content://` URI into `cacheDir/pick-inbox/` under a sanitized
 * display name, then forwards the absolute paths to MainActivity as a
 * `mygitui://share?file=…` VIEW deep link — the same synthesized
 * shape MainActivity builds for system shares, so the frontend's
 * share-import (into the active repo, cut semantics) handles pickup
 * unchanged. Cancelling the picker just finishes.
 *
 * The copy helper mirrors MainActivity's share-inbox copy (kept
 * local: the two flows have different inboxes and caps, and touching
 * the shipped share path for a shared util risks an M5 regression).
 */
// AppCompatActivity with FilePickTheme (AppCompat descendant,
// translucent) — the platform Translucent theme crashed AppCompat.
class FilePickActivity : AppCompatActivity() {

  override fun onCreate(savedInstanceState: Bundle?) {
    super.onCreate(savedInstanceState)
    if (savedInstanceState == null) {
      val picker = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
        addCategory(Intent.CATEGORY_OPENABLE)
        type = "*/*"
        putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
      }
      startActivityForResult(picker, REQUEST_PICK)
    }
  }

  override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
    super.onActivityResult(requestCode, resultCode, data)
    if (requestCode != REQUEST_PICK || resultCode != Activity.RESULT_OK) {
      finish()
      return
    }
    val uris = mutableListOf<Uri>()
    data?.data?.let { uris.add(it) }
    val clip = data?.clipData
    if (clip != null) {
      for (i in 0 until clip.itemCount) {
        clip.getItemAt(i).uri?.let { uris.add(it) }
      }
    }
    // De-dupe while preserving order (single + clip overlap).
    val copies = uris.distinct().take(MAX_PICK_STREAMS).mapIndexedNotNull { index, uri ->
      copyPickedUriToCache(uri, index)
    }
    if (copies.isNotEmpty()) {
      val builder = Uri.Builder().scheme("mygitui").authority("share")
      copies.forEach { file -> builder.appendQueryParameter("file", file.absolutePath) }
      val viewIntent = Intent(Intent.ACTION_VIEW, builder.build()).apply {
        flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP
        setClass(this@FilePickActivity, Class.forName("com.raulshma.mygitui.MainActivity"))
      }
      startActivity(viewIntent)
    }
    finish()
  }

  private fun copyPickedUriToCache(uri: Uri, index: Int): File? {
    val resolver = contentResolver
    var displayName: String? = null
    try {
      resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
        if (cursor.moveToFirst()) displayName = cursor.getString(0)
      }
    } catch (_: Exception) {
      // Fall through to the generated name below.
    }
    val sanitized = (displayName ?: "picked-$index")
      .replace(Regex("[^A-Za-z0-9._-]"), "_")
      .trim('_', '.')
      .ifBlank { "picked-$index" }
    val dir = File(cacheDir, "pick-inbox").apply { mkdirs() }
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
    private const val REQUEST_PICK = 9412
    private const val MAX_PICK_STREAMS = 20
  }
}
