package com.margelo.nitro.app.suzakunative

import android.net.Uri
import android.provider.OpenableColumns
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContract
import androidx.activity.result.contract.ActivityResultContracts
import com.margelo.nitroui.runtime.R
import java.io.IOException
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.coroutines.resume
import kotlinx.coroutines.CancellableContinuation
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext

/**
 * Phone import pickers: the system photo picker and the document picker. Each resolves the
 * JSON string `{"filename","mimeType","sizeBytes","transferPath","base64Data":""}` (the file is staged in the upload queue, up to 8 GiB), or `""` when cancelled.
 */
internal object ImportPickers {
  private val busy = AtomicBoolean(false)

  suspend fun pickPhotoOrVideo(): String {
    val request = PickVisualMediaRequest.Builder()
      .setMediaType(ActivityResultContracts.PickVisualMedia.ImageAndVideo)
      .build()
    return pick(ActivityResultContracts.PickVisualMedia(), request)
  }

  suspend fun pickDocument(): String =
    pick(ActivityResultContracts.OpenDocument(), arrayOf("image/*", "video/*", "application/pdf", "*/*"))

  private suspend fun <I> pick(contract: ActivityResultContract<I, Uri?>, input: I): String {
    check(busy.compareAndSet(false, true)) { L10n.text(SuzakuNativeModule.context, R.string.suzaku_picker_open) }
    try {
      val uri = withContext(Dispatchers.Main) { launch(contract, input) } ?: return ""
      return withContext(Dispatchers.IO) { payload(uri) }
    } finally {
      busy.set(false)
    }
  }

  /** The open picker's continuation; main thread only. */
  private var pending: CancellableContinuation<Uri?>? = null

  /** The Activity was recreated, so the open picker's result can no longer arrive: settle as cancelled. */
  fun onActivityReplaced() {
    val continuation = pending ?: return
    pending = null
    if (continuation.isActive) continuation.resume(null)
  }

  private suspend fun <I> launch(contract: ActivityResultContract<I, Uri?>, input: I): Uri? {
    val activity = SuzakuNativeModule.activity()
    return suspendCancellableCoroutine { continuation ->
      lateinit var launcher: ActivityResultLauncher<I>
      launcher = activity.activityResultRegistry.register("suzaku-picker-${UUID.randomUUID()}", contract) { uri ->
        launcher.unregister()
        if (pending === continuation) pending = null
        if (continuation.isActive) continuation.resume(uri)
      }
      continuation.invokeOnCancellation {
        activity.runOnUiThread {
          launcher.unregister()
          if (pending === continuation) pending = null
        }
      }
      pending = continuation
      try {
        launcher.launch(input)
      } catch (error: Exception) {
        launcher.unregister()
        pending = null
        throw error
      }
    }
  }

  private fun payload(uri: Uri): String {
    val resolver = SuzakuNativeModule.context.contentResolver
    var displayName: String? = null
    var declaredSize: Long = -1
    resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE), null, null, null)?.use { cursor ->
      if (cursor.moveToFirst()) {
        val nameIndex = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
        val sizeIndex = cursor.getColumnIndex(OpenableColumns.SIZE)
        if (nameIndex >= 0 && !cursor.isNull(nameIndex)) displayName = cursor.getString(nameIndex)
        if (sizeIndex >= 0 && !cursor.isNull(sizeIndex)) declaredSize = cursor.getLong(sizeIndex)
      }
    }
    // The file is copied natively into the upload queue; it never travels through JavaScript.
    return ImportPayload.json(
      open = { resolver.openInputStream(uri) ?: throw IOException(L10n.text(SuzakuNativeModule.context, R.string.suzaku_cannot_open_file)) },
      size = declaredSize, move = null, displayName = displayName, mimeType = resolver.getType(uri),
      fallback = uri.lastPathSegment ?: "",
    )
  }

}
