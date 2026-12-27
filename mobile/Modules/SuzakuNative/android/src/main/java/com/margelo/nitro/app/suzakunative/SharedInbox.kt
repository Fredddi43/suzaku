package com.margelo.nitro.app.suzakunative

import android.app.AlertDialog
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.OpenableColumns
import android.webkit.MimeTypeMap
import androidx.activity.ComponentActivity
import androidx.core.content.IntentCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import com.margelo.nitroui.runtime.R
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.util.UUID
import kotlin.coroutines.resume
import org.bouncycastle.crypto.digests.Blake3Digest
import org.json.JSONArray
import org.json.JSONObject

/**
 * Files other apps shared into Suzaku (the Android equivalent of the iOS Share extension). A
 * share-target intent copies each stream into `filesDir/Shared` with a UUID on name collisions. The Servers
 * screen lists, reviews and imports them. Unclaimed copies expire after 30 days. Never read a
 * path supplied by another app: only `content://` streams are copied.
 */
object SharedInbox {
  private val lock = Any()
  private const val EXPIRY_MS = 30L * 86_400_000

  val imports: File get() = File(SuzakuNativeModule.context.filesDir, "Shared").also { it.mkdirs() }

  /** `<uuid>-name` shows as `name`. */
  fun displayName(name: String): String =
    if (name.length > 37 && runCatching { UUID.fromString(name.take(36)) }.isSuccess && name[36] == '-') name.drop(37) else name

  fun file(name: String): File {
    val directory = imports.canonicalFile
    val file = File(directory, name).canonicalFile
    if (name.isEmpty() || file.name != name || file.parentFile != directory || !file.isFile) throw IllegalStateException(L10n.text(SuzakuNativeModule.context, R.string.suzaku_shared_file_unavailable))
    return file
  }

  fun names(): String = synchronized(lock) {
    val now = System.currentTimeMillis()
    val live = (imports.listFiles() ?: emptyArray()).filter { it.isFile && !it.name.startsWith(".") }.filter { file ->
      if (now - file.lastModified() > EXPIRY_MS) { file.delete(); false } else true
    }.map { it.name }.sorted()
    JSONArray(live).toString()
  }

  /** Copies the streams of a share-target intent. Returns true when at least one file arrived. */
  fun receive(context: Context, intent: Intent): Boolean {
    val uris = ArrayList<Uri>()
    when (intent.action) {
      Intent.ACTION_SEND -> IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java)?.let { uris.add(it) }
      Intent.ACTION_SEND_MULTIPLE -> IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java)?.let { uris.addAll(it) }
      else -> return false
    }
    intent.clipData?.let { clip -> for (i in 0 until clip.itemCount) clip.getItemAt(i).uri?.let { if (it !in uris) uris.add(it) } }
    intent.data?.let { if (it !in uris) uris.add(it) }
    var received = false
    for (uri in uris) {
      if (uri.scheme != "content") continue
      try { copy(context, uri); received = true } catch (_: IOException) {} catch (_: SecurityException) {}
    }
    return received
  }

  private fun copy(context: Context, uri: Uri) {
    val resolver = context.contentResolver
    var display: String? = null
    resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
      if (cursor.moveToFirst() && !cursor.isNull(0)) display = cursor.getString(0)
    }
    val mime = resolver.getType(uri)
    var name = Downloader.sanitizedFilename(display ?: "", uri.lastPathSegment ?: "")
    if (!name.contains('.')) MimeTypeMap.getSingleton().getExtensionFromMimeType(mime)?.let { name += ".$it" }
    val staging = File(imports, ".${UUID.randomUUID()}.part")
    try {
      (resolver.openInputStream(uri) ?: throw IOException("Could not open the shared file.")).use { input ->
        staging.outputStream().use { output ->
          val buffer = ByteArray(256 * 1024)
          var size = 0L
          while (true) {
            val read = input.read(buffer)
            if (read < 0) break
            size += read
            if (size > ImportPayload.MAX_BYTES) throw IOException("Shared file exceeds 8 GiB.")
            output.write(buffer, 0, read)
          }
          if (size == 0L) throw IOException("The shared file was empty.")
        }
      }
      synchronized(lock) {
        var target = File(imports, name)
        if (target.exists()) target = File(imports, UUID.randomUUID().toString() + "-" + name)
        if (!staging.renameTo(target)) throw IOException("Could not store the shared file.")
      }
    } finally {
      staging.delete()
    }
  }

  fun remove(name: String): Boolean {
    file(name).delete()
    return true
  }

  /** A list of shared files to review. Resolves the names the user chose, or none. */
  suspend fun review(names: List<String>, destination: String): List<String> =
    kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.Main) {
      review(SuzakuNativeModule.activity(), names, destination)
    }

  internal suspend fun review(activity: ComponentActivity, names: List<String>, destination: String): List<String> =
    kotlinx.coroutines.suspendCancellableCoroutine { continuation ->
      val remaining = names.toMutableList()
      var finished = false
      var prompt: AlertDialog? = null
      lateinit var dialog: AlertDialog
      fun finish(result: List<String>) {
        if (finished) return
        finished = true
        prompt?.dismiss()
        prompt = null
        if (continuation.isActive) continuation.resume(result)
        if (dialog.isShowing) dialog.dismiss()
      }
      val density = activity.resources.displayMetrics.density
      val list = android.widget.ListView(activity)
      val adapter = object : android.widget.BaseAdapter() {
        override fun getCount() = remaining.size
        override fun getItem(position: Int) = remaining[position]
        override fun getItemId(position: Int) = position.toLong()
        override fun getView(position: Int, convert: android.view.View?, parent: android.view.ViewGroup): android.view.View {
          val row = (convert as? android.widget.LinearLayout) ?: android.widget.LinearLayout(activity).apply {
            orientation = android.widget.LinearLayout.VERTICAL
            val pad = (16 * density).toInt()
            setPadding(pad, (10 * density).toInt(), pad, (10 * density).toInt())
            addView(android.widget.TextView(activity).apply { textSize = 16f; maxLines = 1; ellipsize = android.text.TextUtils.TruncateAt.MIDDLE })
            addView(android.widget.TextView(activity).apply { textSize = 13f; alpha = 0.7f })
          }
          val name = remaining[position]
          (row.getChildAt(0) as android.widget.TextView).text = displayName(name)
          (row.getChildAt(1) as android.widget.TextView).text = runCatching { android.text.format.Formatter.formatShortFileSize(activity, file(name).length()) }.getOrDefault("")
          return row
        }
      }
      list.adapter = adapter
      val title = if (destination.isEmpty()) L10n.text(activity, R.string.suzaku_pair_to_import)
        else L10n.text(activity, R.string.suzaku_import_to, destination)
      val builder = AlertDialog.Builder(activity)
        .setTitle(L10n.text(activity, R.string.suzaku_shared_title))
        .setMessage(title + "\n" + L10n.text(activity, R.string.suzaku_shared_hint))
        .setView(list)
        .setNegativeButton(L10n.text(activity, R.string.suzaku_cancel)) { _, _ -> finish(emptyList()) }
      if (destination.isNotEmpty()) builder.setPositiveButton(L10n.text(activity, R.string.suzaku_import_all)) { _, _ -> finish(remaining.toList()) }
      dialog = builder.create()
      list.setOnItemClickListener { _, _, position, _ ->
        if (finished || destination.isEmpty()) return@setOnItemClickListener
        val name = remaining[position]
        prompt = AlertDialog.Builder(activity).setTitle(displayName(name)).setMessage(L10n.text(activity, R.string.suzaku_import_to_question, destination))
          .setNegativeButton(L10n.text(activity, R.string.suzaku_cancel), null).setPositiveButton(L10n.text(activity, R.string.suzaku_import)) { _, _ -> finish(listOf(name)) }.show()
      }
      list.setOnItemLongClickListener { _, _, position, _ ->
        if (finished) return@setOnItemLongClickListener true
        val name = remaining[position]
        prompt = AlertDialog.Builder(activity).setTitle(L10n.text(activity, R.string.suzaku_remove_question, displayName(name))).setMessage(L10n.text(activity, R.string.suzaku_remove_detail))
          .setNegativeButton(L10n.text(activity, R.string.suzaku_cancel), null)
          .setPositiveButton(L10n.text(activity, R.string.suzaku_remove)) { _, _ ->
            if (!finished && runCatching { file(name).delete() }.getOrDefault(false)) {
              remaining.removeAt(position)
              adapter.notifyDataSetChanged()
              if (remaining.isEmpty()) finish(emptyList())
            }
          }.show()
        true
      }
      // A recreated screen cannot deliver the result of either old dialog. Settle the
      // JS promise as cancelled so review can be opened again with the same inbox.
      val observer = LifecycleEventObserver { _, event ->
        if (event == Lifecycle.Event.ON_DESTROY) finish(emptyList())
      }
      dialog.setOnDismissListener {
        activity.lifecycle.removeObserver(observer)
        finish(emptyList())
      }
      activity.lifecycle.addObserver(observer)
      continuation.invokeOnCancellation { activity.runOnUiThread { finish(emptyList()) } }
      if (finished) return@suspendCancellableCoroutine
      dialog.show()
    }
}

/**
 * Stages a picked file as `uploads/<uuid>.transfer` before the picker's temporary access ends.
 * A `.stage` marker records the launch and the shared copy it came from, so an abandoned stage
 * from an earlier launch can be rolled back: the shared copy returns to the inbox, a picked
 * copy is deleted.
 */
internal object ImportPayload {
  private val launch = UUID.randomUUID().toString()
  const val MAX_BYTES: Long = 8L * 1024 * 1024 * 1024

  /** Streams [input] through BLAKE3 without staging a copy on disk. */
  fun hashStream(input: InputStream, checkActive: () -> Unit = {}): String = digest(input, null, checkActive)

  /** BLAKE3 covers the entire original, including the prefix of a resumed request. */
  private fun digest(input: InputStream, output: OutputStream?, checkActive: () -> Unit = {}): String {
    val hash = Blake3Digest()
    val buffer = ByteArray(256 * 1024)
    var total = 0L
    while (true) {
      checkActive()
      val read = input.read(buffer)
      if (read < 0) break
      total += read
      require(total <= MAX_BYTES) { L10n.text(SuzakuNativeModule.context, R.string.suzaku_file_over_limit) }
      hash.update(buffer, 0, read)
      output?.write(buffer, 0, read)
    }
    val bytes = ByteArray(32)
    hash.doFinal(bytes, 0)
    return bytes.joinToString("") { "%02x".format(it) }
  }

  private fun saveDigest(marker: File, record: JSONArray, hash: String) {
    // Preserve the original rollback marker even if the process dies while adding the digest.
    val staging = File(marker.path + ".tmp")
    try {
      staging.writeText(record.put(2, hash).toString())
      OfflineCache.replace(marker, staging)
    } finally { staging.delete() }
  }

  fun checksum(file: File, checkActive: () -> Unit): String {
    val marker = File(file.path + ".stage")
    val record = if (marker.isFile) JSONArray(marker.readText()) else null
    val known = record?.optString(2)
    if (known != null && known.matches(Regex("[0-9a-f]{64}"))) return known
    // Files moved from the inbox and pre-upgrade transfers have not gone through the picker copy.
    val hash = file.inputStream().use { digest(it, null, checkActive) }
    checkActive()
    if (record != null && file.isFile && marker.isFile) saveDigest(marker, record, hash)
    return hash
  }

  fun recover(retaining: Set<String>) {
    val directory = OfflineCache.file("uploads/_.transfer").parentFile ?: return
    for (marker in directory.listFiles().orEmpty().filter { it.extension == "stage" }) {
      val file = File(marker.path.removeSuffix(".stage"))
      if (("uploads/" + file.name) in retaining) continue
      val record = runCatching { JSONArray(marker.readText()) }.getOrNull() ?: continue
      if (record.optString(0) == launch) continue
      runCatching { rollback(file) }
    }
  }

  fun rollback(file: File) {
    val marker = File(file.path + ".stage")
    val record = JSONArray(marker.readText())
    if (file.isFile) {
      val name = record.optString(1)
      if (name.isNotEmpty() && File(name).name == name) {
        var target = File(SharedInbox.imports, name)
        if (target.exists()) target = File(SharedInbox.imports, UUID.randomUUID().toString() + "-" + name)
        if (!file.renameTo(target)) file.copyTo(target).also { file.delete() }
      } else file.delete()
    }
    File(file.path + ".receipt").delete()
    File(marker.path + ".tmp").delete()
    marker.delete()
  }

  /** Copies `open()`'s stream (or moves [move]) into the queue and answers the picker JSON. */
  fun json(open: () -> java.io.InputStream, size: Long, move: File?, displayName: String?, mimeType: String?, fallback: String): String {
    if (size > MAX_BYTES) throw IllegalArgumentException(
      L10n.text(SuzakuNativeModule.context, R.string.suzaku_file_too_large, "%.1f".format(java.util.Locale.ROOT, size / 1_048_576.0)))
    val mime = mimeType ?: MimeTypeMap.getSingleton().getMimeTypeFromExtension(displayName?.substringAfterLast('.', "")?.lowercase()) ?: "application/octet-stream"
    var filename = Downloader.sanitizedFilename(displayName ?: "", fallback)
    if (!filename.contains('.')) MimeTypeMap.getSingleton().getExtensionFromMimeType(mime)?.let { filename += ".$it" }
    val path = "uploads/" + UUID.randomUUID() + ".transfer"
    val destination = OfflineCache.file(path)
    OfflineCache.ensureParent(destination)
    val marker = File(destination.path + ".stage")
    val record = JSONArray().put(launch).put(move?.name ?: "")
    marker.writeText(record.toString())
    var computedHash = ""
    try {
      if (move != null) {
        if (!move.renameTo(destination)) { move.copyTo(destination, overwrite = true); move.delete() }
      } else {
        computedHash = open().use { input -> destination.outputStream().use { output -> digest(input, output) } }
        saveDigest(marker, record, computedHash)
      }
      val bytes = destination.length()
      if (bytes <= 0 || bytes > MAX_BYTES) throw IllegalArgumentException(L10n.text(SuzakuNativeModule.context, R.string.suzaku_choose_nonempty_file))
    } catch (error: Throwable) {
      if (marker.exists()) runCatching { rollback(destination) } else destination.delete()
      throw error
    }
    return JSONObject().put("filename", filename).put("mimeType", mime).put("sizeBytes", destination.length())
      .put("transferPath", path).put("base64Data", "")
      .apply { if (computedHash.isNotEmpty()) put("blake3", computedHash) }
      .toString()
  }
}
