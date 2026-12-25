package com.margelo.nitro.app.suzakunative

import android.Manifest
import android.content.pm.PackageManager
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContract
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
import com.journeyapps.barcodescanner.ScanContract
import com.journeyapps.barcodescanner.ScanOptions
import com.margelo.nitroui.runtime.R
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.coroutines.resume
import kotlinx.coroutines.CancellableContinuation
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext

/**
 * Native camera QR code scanner for pairing with Suzaku Desktop. Resolves the scanned QR payload
 * string, or `""` when cancelled. Rejects when camera permission is denied or no camera is
 * available.
 */
internal object QrScanner {
  private val busy = AtomicBoolean(false)

  /** Active launcher continuation; main thread only. */
  private var pendingCancel: (() -> Unit)? = null

  /** The Activity was recreated, so any open scan can no longer deliver its result. */
  fun onActivityReplaced() {
    val cancel = pendingCancel ?: return
    pendingCancel = null
    cancel()
  }

  suspend fun scan(): String {
    check(busy.compareAndSet(false, true)) { L10n.text(SuzakuNativeModule.context, R.string.suzaku_qr_already_open) }
    try {
      return withContext(Dispatchers.Main) {
        val activity = SuzakuNativeModule.activity()
        val hasCamera = activity.packageManager.hasSystemFeature(PackageManager.FEATURE_CAMERA_ANY)
        check(hasCamera) { L10n.text(activity, R.string.suzaku_no_camera) }

        val granted = ContextCompat.checkSelfPermission(activity, Manifest.permission.CAMERA) ==
          PackageManager.PERMISSION_GRANTED
        if (!granted) {
          val allowed = launch(ActivityResultContracts.RequestPermission(), Manifest.permission.CAMERA)
          if (allowed == null) {
            // Activity was recreated while the permission prompt was open: re-check current state
            // and treat as cancelled if still not granted rather than reporting a false denial.
            val nowGranted = runCatching {
              ContextCompat.checkSelfPermission(SuzakuNativeModule.activity(), Manifest.permission.CAMERA) ==
                PackageManager.PERMISSION_GRANTED
            }.getOrDefault(false)
            if (!nowGranted) return@withContext ""
          } else {
            check(allowed) {
              L10n.text(SuzakuNativeModule.context, R.string.suzaku_camera_permission)
            }
          }
        }

        val options = ScanOptions()
          .setDesiredBarcodeFormats(ScanOptions.QR_CODE)
          .setPrompt(L10n.text(activity, R.string.suzaku_qr_prompt))
          .setBeepEnabled(false)
          .setOrientationLocked(false)
        val result = launch(ScanContract(), options)
        result?.contents?.trim() ?: ""
      }
    } finally {
      busy.set(false)
    }
  }

  private suspend fun <I, O> launch(contract: ActivityResultContract<I, O>, input: I): O? {
    val activity = SuzakuNativeModule.activity()
    return suspendCancellableCoroutine { continuation: CancellableContinuation<O?> ->
      lateinit var launcher: ActivityResultLauncher<I>
      val cancelAction = {
        launcher.unregister()
        if (continuation.isActive) continuation.resume(null)
      }
      launcher = activity.activityResultRegistry.register("suzaku-qr-${UUID.randomUUID()}", contract) { output ->
        launcher.unregister()
        if (pendingCancel === cancelAction) pendingCancel = null
        if (continuation.isActive) continuation.resume(output)
      }
      continuation.invokeOnCancellation {
        activity.runOnUiThread {
          launcher.unregister()
          if (pendingCancel === cancelAction) pendingCancel = null
        }
      }
      pendingCancel = cancelAction
      try {
        launcher.launch(input)
      } catch (error: Exception) {
        launcher.unregister()
        if (pendingCancel === cancelAction) pendingCancel = null
        throw error
      }
    }
  }
}
