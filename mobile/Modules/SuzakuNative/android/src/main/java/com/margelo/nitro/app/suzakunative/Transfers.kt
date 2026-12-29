package com.margelo.nitro.app.suzakunative

import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.Context
import android.content.pm.ServiceInfo
import android.graphics.BitmapFactory
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Build
import androidx.annotation.VisibleForTesting
import androidx.core.app.NotificationCompat
import androidx.exifinterface.media.ExifInterface
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.Data
import androidx.work.ExistingWorkPolicy
import androidx.work.ForegroundInfo
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkInfo
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import com.margelo.nitroui.runtime.R
import java.io.EOFException
import java.io.File
import java.io.IOException
import java.io.InterruptedIOException
import java.io.RandomAccessFile
import java.net.ConnectException
import java.net.HttpURLConnection
import java.net.SocketException
import java.net.SocketTimeoutException
import java.net.URL
import java.net.UnknownHostException
import java.security.MessageDigest
import javax.net.ssl.SSLException
import kotlin.coroutines.cancellation.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONObject

/** Wi-Fi-only policy and the "is the phone waiting for Wi-Fi" answer. */
internal object TransferPolicy {
  // At a cold start the user preference has not reached the bridge yet. Work carries the
  // policy it was scheduled with. Once the app is open the current preference takes priority.
  @VisibleForTesting
  @Volatile internal var selected: Boolean? = null
  var wifiOnly: Boolean
    get() = selected ?: false
    set(value) { selected = value }

  /** During a network handoff the transport may be unknown. Don't send over cellular by default. */
  fun waiting(scheduledWifiOnly: Boolean = false, requireConnection: Boolean = false): Boolean {
    val restricted = selected ?: scheduledWifiOnly
    if (!restricted && !requireConnection) return false
    val manager = SuzakuNativeModule.context.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
    val network = manager.activeNetwork ?: return true
    if (!restricted) return false
    val capabilities = manager.getNetworkCapabilities(network) ?: return true
    return !capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) &&
      !capabilities.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
  }

  /** Camera backup uses its own Wi-Fi preference, independent of global cache/transfer policy. */
  fun waitingForBackupWifi(wifiOnly: Boolean): Boolean {
    if (!wifiOnly) return false
    val manager = SuzakuNativeModule.context.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
    val network = manager.activeNetwork ?: return true
    val capabilities = manager.getNetworkCapabilities(network) ?: return true
    return !capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) &&
      !capabilities.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
  }
}

/**
 * Resumable uploads from the queued `uploads/<uuid>.transfer` files. WorkManager owns the
 * transfer, so it continues (and restarts after process death) without the JavaScript queue;
 * the desktop's answer lands in a `.receipt` file next to the payload, and a later
 * [upload] call for the same path returns it. Same protocol as the iOS background session:
 * `Content-Length`, a `Content-Range` offset probe for files over 16 MiB, 32 MiB pieces after
 * an interruption, `X-Suzaku-Transfer` as the resume key and `X-Suzaku-Blake3` for integrity.
 */
internal object Transfers {
  private const val FIELD_URL = "url"
  private const val PAIRING = "pairing"
  const val WIFI_ONLY = "wifiOnly"
  private const val FIELD_PATH = "path"
  const val PROGRESS = "percent"
  const val CONFIRMED = "confirmed"
  const val ERROR = "error"

  private fun workName(path: String) = "suzaku-upload-" + MessageDigest.getInstance("SHA-256").digest(path.toByteArray()).joinToString("") { "%02x".format(it) }.take(24)

  // WorkManager persists its inputs. Bind the job to the original pairing but keep the
  // bearer itself in the Keystore-backed store, including when a new desktop is paired.
  private fun binding(url: String, token: String, path: String) =
    MessageDigest.getInstance("SHA-256").digest("$url\u0000$path\u0000$token".toByteArray())

  fun input(url: String, token: String, path: String): Data =
    Data.Builder().putString(FIELD_URL, url).putString(FIELD_PATH, path)
      .putBoolean(WIFI_ONLY, TransferPolicy.wifiOnly)
      .apply { if (token.isNotEmpty()) putByteArray(PAIRING, binding(url, token, path)) }
      .build()

  internal fun credential(input: Data, read: () -> String?): String? {
    val pairing = input.getByteArray(PAIRING)
    // Work queued by older builds included the token itself. Only honor a still-current pairing.
    val legacy = input.getString("token").orEmpty()
    if (pairing == null && legacy.isEmpty()) return ""
    val saved = read()?.takeIf { it.isNotEmpty() } ?: return null
    if (pairing == null) return saved.takeIf { it == legacy }
    val actual = binding(input.getString(FIELD_URL).orEmpty(), saved, input.getString(FIELD_PATH).orEmpty())
    return saved.takeIf { MessageDigest.isEqual(pairing, actual) }
  }

  /** Returns the desktop's reply JSON, or `{"transferError", "confirmedBytes"}` when the transfer was interrupted. */
  suspend fun upload(url: String, token: String, path: String, progress: (Double) -> Unit): String {
    val source = OfflineCache.file(path)
    val uri = android.net.Uri.parse(url)
    val validPath = Regex("^uploads/[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}\\.transfer$", RegexOption.IGNORE_CASE).matches(path)
    require(uri.scheme == "http" || uri.scheme == "https")
    if (!validPath || !uri.path.orEmpty().endsWith("/api/item/upload/stream") || !source.isFile) {
      throw IllegalStateException("Queued file unavailable.")
    }
    val receipt = File(source.path + ".receipt")
    // A receipt is published by atomic rename after the HTTP request is complete.
    if (receipt.isFile) return finish(receipt)
    val manager = WorkManager.getInstance(SuzakuNativeModule.context)
    val work = enqueue(manager, url, token, path)
    if (work == null || work.state.isFinished) return resultOf(work, receipt, 0)
    val updates = manager.getWorkInfoByIdFlow(work.id)
    // Android can defer a job indefinitely for network, battery or backoff constraints.
    // Release the app's sync pass while that job stays scheduled. Only waiting to start
    // has a deadline. A running upload can take as long as the file needs.
    if (work.state != WorkInfo.State.RUNNING) {
      if (work.state != WorkInfo.State.ENQUEUED || work.runAttemptCount > 0 || TransferPolicy.waiting(requireConnection = true)) {
        return resultOf(work, receipt, 0)
      }
      val started = withTimeoutOrNull(10_000) {
        updates.first { it?.state != WorkInfo.State.ENQUEUED || it.runAttemptCount > 0 }
      }
      if (started?.state != WorkInfo.State.RUNNING) return resultOf(started, receipt, 0)
    }
    var last = -1
    var confirmed = 0L
    val finished = updates.first { value ->
      if (value == null) return@first true
      val percent = value.progress.getInt(PROGRESS, -1)
      confirmed = maxOf(confirmed, value.progress.getLong(CONFIRMED, 0L))
      if (percent >= 0 && percent != last) { last = percent; progress(percent.toDouble()) }
      value.state != WorkInfo.State.RUNNING
    }
    return resultOf(finished, receipt, confirmed)
  }

  // KEEP preserves a running or freshly-enqueued job so re-attaching never duplicates an upload.
  // REPLACE is used when the user retries a job stuck in WorkManager backoff (`runAttemptCount > 0`)
  // or when explicitly requested so manual Retry starts immediately instead of waiting on backoff.
  internal suspend fun enqueue(
    manager: WorkManager,
    url: String,
    token: String,
    path: String,
    replace: Boolean = false,
  ): WorkInfo? =
    withContext(Dispatchers.IO) {
      val name = workName(path)
      val existing = manager.getWorkInfosForUniqueWork(name).get()
      val active = existing.firstOrNull { !it.state.isFinished }
      val backedOff = active?.state == WorkInfo.State.ENQUEUED && active.runAttemptCount > 0
      val policy = if (replace || backedOff) ExistingWorkPolicy.REPLACE else ExistingWorkPolicy.KEEP
      // Metered Wi-Fi is still Wi-Fi. The worker checks the actual transport at execution time.
      val constraints = Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build()
      val request = OneTimeWorkRequestBuilder<UploadWorker>()
        .setInputData(input(url, token, path))
        .setConstraints(constraints)
        .addTag("suzaku-upload")
        .build()
      manager.enqueueUniqueWork(name, policy, request).result.get()
      val jobs = manager.getWorkInfosForUniqueWork(name).get()
      if (policy == ExistingWorkPolicy.REPLACE) {
        jobs.firstOrNull { it.id == request.id } ?: jobs.firstOrNull { !it.state.isFinished } ?: jobs.firstOrNull()
      } else {
        jobs.firstOrNull { !it.state.isFinished } ?: jobs.firstOrNull { it.id == request.id } ?: jobs.firstOrNull()
      }
    }

  private fun resultOf(info: WorkInfo?, receipt: File, confirmed: Long): String {
    if (receipt.isFile) return finish(receipt)
    val failure = info?.outputData?.getString(ERROR) ?: "Transfer interrupted (-1005)."
    val bytes = maxOf(confirmed, info?.outputData?.getLong(CONFIRMED, 0L) ?: 0L)
    return JSONObject().put("transferError", failure).put("confirmedBytes", bytes).toString()
  }

  /**
   * The desktop's stored answer. A failed answer is consumed once so Retry starts a new request;
   * a successful one stays until the persistent JavaScript queue has acknowledged the item.
   */
  private fun finish(receipt: File): String {
    val saved = receipt.readText()
    val response = runCatching { JSONObject(saved) }.getOrNull()
    // A broken receipt must never turn the next call into an endless loop.
    val accepted = response?.optInt("status") == 200 && runCatching {
      val body = JSONObject(response.getString("body"))
      val item = body.optJSONObject("data") ?: body
      !item.isNull("id") && item.optString("id").isNotEmpty()
    }.getOrDefault(false)
    if (!accepted) receipt.delete()
    return saved
  }

  /** Cancels the transfer of a payload that is being deleted. */
  fun cancel(path: String) {
    runCatching { WorkManager.getInstance(SuzakuNativeModule.context).cancelUniqueWork(workName(path)) }
  }

  // ---- the worker's side ----

  private const val PIECE = 32L * 1024 * 1024
  const val RESUMABLE_FROM = 16L * 1024 * 1024
  internal const val MAX_RETRY_ATTEMPTS = 5

  private class Failure(val code: Int, message: String) : IOException(message)

  internal fun isTransientFailureMessage(error: String?): Boolean {
    if (error.isNullOrEmpty()) return false
    if (error == "Waiting for Wi-Fi." || error.startsWith("Upload offset still changing.")) return true
    val match = Regex("""Transfer interrupted \((-?\d+)\)\.""").find(error) ?: return false
    return match.groupValues[1].toIntOrNull() in setOf(-1001, -1003, -1004, -1005, -1009)
  }

  /**
   * Maps a network failure to the NSURLError codes the JavaScript queue already understands.
   * TLS (`SSLException` -> `-1200`) and unknown errors (`-1`) are classified as permanent so
   * WorkManager does not retry them indefinitely.
   */
  internal fun errorCode(error: Throwable): Int = code(error)

  private fun code(error: Throwable): Int = when (error) {
    is Failure -> error.code
    is SSLException -> -1200
    is UnknownHostException -> -1003
    is ConnectException -> -1004
    is SocketTimeoutException -> -1001
    is InterruptedIOException -> -1001
    is SocketException -> -1005
    is EOFException -> -1005
    else -> -1
  }

  // JSONObject.getLong also accepts strings and truncates fractions. Neither is a byte offset.
  private fun offset(body: String): Long {
    val number = runCatching { JSONObject(body).getJSONObject("data").get("offset") }.getOrNull()
    return when (number) {
      is Int -> number.toLong()
      is Long -> number
      else -> throw Failure(-1005, "Invalid upload offset.")
    }
  }

  suspend fun run(input: Data, report: (Int, Long) -> Unit): Data {
    val url = input.getString(FIELD_URL).orEmpty()
    val path = input.getString(FIELD_PATH).orEmpty()
    val source = OfflineCache.file(path)
    val receipt = File(source.path + ".receipt")
    if (receipt.isFile) return Data.EMPTY
    if (!source.isFile) return Data.Builder().putString(ERROR, "Queued file unavailable.").build()
    val total = source.length()
    val resumable = total > RESUMABLE_FROM && url.endsWith("&resume=1")
    val key = source.nameWithoutExtension.replace("-", "")
    var confirmed = 0L
    try {
      withContext(Dispatchers.IO) {
        val token = credential(input) { SecretStore.get("bearer_token") }
          ?: throw Failure(-1005, "The desktop pairing changed. Retry with the original desktop.")
        val context = currentCoroutineContext()
        val checksum = ImportPayload.checksum(source) { context.ensureActive() }
        val wifiOnly = input.getBoolean(WIFI_ONLY, false)
        fun checkNetwork() {
          context.ensureActive()
          if (TransferPolicy.waiting(wifiOnly)) throw Failure(-1009, "Waiting for Wi-Fi.")
        }
        var conflicts = 0
        var previousOffset = 0L
        val dimensions = dimensions(source)
        while (true) {
          checkNetwork()
          var start = 0L
          var count = total
          if (resumable) {
            val (status, body) = request(url, token, key, dimensions, source, 0, 0, "bytes */$total", checksum, resumable, null)
            if (status == 409) {
              conflicts++
              if (conflicts > 4) throw Failure(-1005, "Upload offset still changing. Retrying automatically.")
              delay(250L shl (conflicts - 1))
              continue
            }
            if (status != 200) { writeReceipt(receipt, status, body, confirmed); return@withContext }
            val offset = offset(body)
            if (offset < confirmed || offset >= total) throw Failure(-1005, "Invalid upload offset.")
            // Count durable desktop bytes, never bytes queued in the network stack.
            if (offset > previousOffset) {
              conflicts = 0
              previousOffset = offset
              confirmed = offset
              report((100 * offset / total).toInt(), confirmed)
            }
            start = offset
            count = if (start == 0L) total else minOf(total - start, PIECE)
          }
          val range = if (resumable) "bytes $start-${start + count - 1}/$total" else null
          checkNetwork()
          val (status, body) = request(url, token, key, dimensions, source, start, count, range, checksum, resumable) { sent ->
            checkNetwork()
            val percent = (100 * (start + sent) / total).toInt()
            report(percent, confirmed)
          }
          if (status == 409 && resumable) {
            conflicts++
            if (conflicts > 4) throw Failure(-1005, "Upload offset still changing. Retrying automatically.")
            delay(250L shl (conflicts - 1))
            continue
          }
          if (status == 202) {
            val next = offset(body)
            if (!resumable || next != start + count || next >= total) throw Failure(-1005, "Invalid upload offset.")
            confirmed = next
            report((100 * next / total).toInt(), confirmed)
            continue
          }
          if (status in 200..299 && start + count < total) throw Failure(-1005, "Incomplete upload response.")
          context.ensureActive()
          if (status > 0 && source.isFile) writeReceipt(receipt, status, body, confirmed)
          return@withContext
        }
      }
    } catch (cancelled: CancellationException) {
      throw cancelled
    } catch (error: Throwable) {
      // Keep request URLs and headers out of the message.
      val message = if (error is Failure && error.code == -1005 && error.message != null) error.message.orEmpty() else "Transfer interrupted (${code(error)})."
      return Data.Builder().putString(ERROR, message).putLong(CONFIRMED, confirmed).build()
    }
    return Data.EMPTY
  }

  private fun writeReceipt(receipt: File, status: Int, body: String, confirmed: Long) {
    val staging = File(receipt.path + ".tmp")
    val result = JSONObject().put("status", status).put("body", body)
    if (status != 200 && confirmed > 0) result.put("confirmedBytes", confirmed)
    try {
      staging.writeText(result.toString())
      OfflineCache.replace(receipt, staging)
    } finally { staging.delete() }
  }

  private fun dimensions(source: File): Pair<Int, Int>? {
    val options = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeFile(source.path, options)
    if (options.outWidth <= 0 || options.outHeight <= 0) return null
    val rotated = runCatching {
      when (ExifInterface(source.path).getAttributeInt(ExifInterface.TAG_ORIENTATION, 1)) { in 5..8 -> true else -> false }
    }.getOrDefault(false)
    return if (rotated) options.outHeight to options.outWidth else options.outWidth to options.outHeight
  }

  private fun request(
    url: String, token: String, key: String, dimensions: Pair<Int, Int>?, source: File,
    start: Long, count: Long, range: String?, checksum: String, resumable: Boolean, onSent: ((Long) -> Unit)?,
  ): Pair<Int, String> {
    val connection = URL(url).openConnection() as HttpURLConnection
    try {
      connection.requestMethod = "POST"
      connection.connectTimeout = 15_000
      connection.readTimeout = if (onSent == null) 20_000 else 1_800_000
      connection.instanceFollowRedirects = false
      connection.doOutput = true
      connection.setRequestProperty("Content-Type", "application/octet-stream")
      connection.setRequestProperty("X-Suzaku-Blake3", checksum)
      for ((name, value) in Downloader.headers(token)) connection.setRequestProperty(name, value)
      if (resumable) connection.setRequestProperty("X-Suzaku-Transfer", key)
      if (dimensions != null) {
        connection.setRequestProperty("X-Suzaku-Width", dimensions.first.toString())
        connection.setRequestProperty("X-Suzaku-Height", dimensions.second.toString())
      }
      if (range != null) connection.setRequestProperty("Content-Range", range)
      connection.setFixedLengthStreamingMode(count)
      if (count > 0) {
        RandomAccessFile(source, "r").use { file ->
          file.seek(start)
          connection.outputStream.use { output ->
            val buffer = ByteArray(256 * 1024)
            var remaining = count
            var sent = 0L
            var lastReport = 0L
            while (remaining > 0) {
              val read = file.read(buffer, 0, minOf(buffer.size.toLong(), remaining).toInt())
              if (read < 0) throw Failure(-1100, "Queued file unavailable.")
              output.write(buffer, 0, read)
              remaining -= read
              sent += read
              val now = System.nanoTime()
              if (onSent != null && now - lastReport > 250_000_000L) { lastReport = now; onSent(sent) }
            }
            onSent?.invoke(sent)
          }
        }
      } else connection.outputStream.close()
      val status = connection.responseCode
      val stream = if (status >= 400) connection.errorStream else connection.inputStream
      val body = stream?.use { input ->
        val out = java.io.ByteArrayOutputStream()
        val buffer = ByteArray(16 * 1024)
        while (out.size() < 2_097_152) {
          val read = input.read(buffer)
          if (read < 0) break
          out.write(buffer, 0, read)
        }
        out.toString(Charsets.UTF_8.name())
      } ?: ""
      return status to body
    } finally {
      connection.disconnect()
    }
  }

  // ---- queue recovery (shared with the import pickers) ----

  fun channel(context: Context): String {
    val id = "suzaku-uploads"
    val manager = context.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
    val name = L10n.text(context, R.string.suzaku_uploads_channel)
    // Creating it again renames it after a language change and keeps the user's own settings.
    if (manager.getNotificationChannel(id)?.name?.toString() != name) {
      manager.createNotificationChannel(NotificationChannel(id, name, NotificationManager.IMPORTANCE_LOW))
    }
    return id
  }
}

/** Runs one upload; foreground for the long ones so the system keeps it going with the screen off. */
class UploadWorker(private val appContext: Context, params: WorkerParameters) : CoroutineWorker(appContext, params) {
  private var lastPercent = -1
  private var lastConfirmed = -1L
  private var inForeground = false
  private var lastNotification = 0L

  override suspend fun doWork(): Result {
    SuzakuNativeModule.initialize(appContext)
    if (TransferPolicy.waiting(inputData.getBoolean(Transfers.WIFI_ONLY, false))) return Result.retry()
    val path = inputData.getString("path").orEmpty()
    val big = runCatching { OfflineCache.file(path).length() > Transfers.RESUMABLE_FROM }.getOrDefault(false)
    if (big) {
      try {
        setForeground(foreground(0))
        inForeground = true
      } catch (cancelled: CancellationException) {
        throw cancelled
      } catch (_: IllegalStateException) {
        // Android can restrict foreground starts. The transfer can still run as ordinary work.
      }
    }
    val output = Transfers.run(inputData, ::report)
    val err = output.getString(Transfers.ERROR)
    return when {
      err == null -> Result.success(output)
      Transfers.isTransientFailureMessage(err) && runAttemptCount < Transfers.MAX_RETRY_ATTEMPTS -> Result.retry()
      else -> Result.failure(output)
    }
  }

  /** Called from the transfer's I/O loop, which is not a coroutine suspension point. */
  private fun report(percent: Int, confirmed: Long) {
    if (percent == lastPercent && confirmed == lastConfirmed) return
    val now = android.os.SystemClock.elapsedRealtime()
    if (inForeground && percent != lastPercent && (now - lastNotification >= 1000 || percent == 100)) {
      setForegroundAsync(foreground(percent))
      lastNotification = now
    }
    lastPercent = percent
    lastConfirmed = confirmed
    setProgressAsync(Data.Builder().putInt(Transfers.PROGRESS, percent).putLong(Transfers.CONFIRMED, confirmed).build())
  }

  private fun foreground(percent: Int): ForegroundInfo {
    val notification = NotificationCompat.Builder(appContext, Transfers.channel(appContext))
      .setSmallIcon(android.R.drawable.stat_sys_upload)
      .setContentTitle(L10n.text(appContext, R.string.suzaku_uploading))
      .setOngoing(true)
      .setOnlyAlertOnce(true)
      .setProgress(100, percent, percent == 0)
      .build()
    val notificationId = id.hashCode().takeUnless { it == 0 } ?: 7301
    return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
      ForegroundInfo(notificationId, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
    } else ForegroundInfo(notificationId, notification)
  }

  override suspend fun getForegroundInfo(): ForegroundInfo = foreground(0)
}
