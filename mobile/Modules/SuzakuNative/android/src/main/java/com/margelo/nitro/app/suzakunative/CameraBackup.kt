package com.margelo.nitro.app.suzakunative

import android.Manifest
import android.content.ContentUris
import android.content.Context
import android.content.pm.PackageManager
import android.database.ContentObserver
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.MediaStore
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import com.margelo.nitro.core.Callback
import com.margelo.nitro.core.callAndForget
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.net.URLEncoder
import java.util.UUID
import java.util.concurrent.TimeUnit
import kotlin.coroutines.resume
import kotlinx.coroutines.CancellableContinuation
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject

/**
 * Opt-in camera-roll backup on Android:
 * - Runtime photo/video read permissions (`READ_MEDIA_IMAGES`, `READ_MEDIA_VIDEO`,
 *   `READ_MEDIA_VISUAL_USER_SELECTED`, and `READ_EXTERNAL_STORAGE` on API <= 32).
 * - `MediaStore` bucket (album) enumeration and asset listing.
 * - Streaming BLAKE3 hashing and direct-from-disk staging (never base64).
 * - `WorkManager` background scheduling via `ContentUriTrigger` + 15-minute periodic fallback,
 *   enforcing Wi-Fi and optional charging gates and batch `POST /api/item/check-hashes`.
 */
internal object CameraBackup {
  private const val PREFS_NAME = "suzaku_camera_backup"
  private const val KEY_CONFIG = "config_json"
  private const val KEY_VERIFIED = "verified_assets_json"
  internal const val TRIGGER_WORK_NAME = "suzaku-camera-backup-trigger"
  internal const val PERIODIC_WORK_NAME = "suzaku-camera-backup-periodic"
  private const val CHECK_HASHES_BATCH = 256

  private val mainHandler = Handler(Looper.getMainLooper())
  private var permissionContinuation: CancellableContinuation<Map<String, Boolean>>? = null
  private var mediaObserver: ContentObserver? = null
  @Volatile private var observerCallback: Callback<(String) -> Unit>? = null

  data class Album(val id: String, val title: String, var count: Int)

  data class Asset(
    val id: String,
    val albumId: String,
    val filename: String,
    val mimeType: String,
    val sizeBytes: Long,
    val modifiedAtMs: Long,
    val isVideo: Boolean,
  )

  data class Config(
    val enabled: Boolean,
    val albumIds: Set<String>,
    val wifiOnly: Boolean,
    val chargingOnly: Boolean,
    val serverUrl: String,
    val folderId: String?,
    val tags: List<String>,
  )

  fun onActivityReplaced() {
    val cont = permissionContinuation ?: return
    permissionContinuation = null
    if (cont.isActive) cont.resume(emptyMap())
  }

  fun currentPermissionStatus(context: Context = SuzakuNativeModule.context): String {
    return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
      val images = ContextCompat.checkSelfPermission(context, Manifest.permission.READ_MEDIA_IMAGES) == PackageManager.PERMISSION_GRANTED
      val video = ContextCompat.checkSelfPermission(context, Manifest.permission.READ_MEDIA_VIDEO) == PackageManager.PERMISSION_GRANTED
      if (images && video) {
        "authorized"
      } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE &&
        ContextCompat.checkSelfPermission(context, Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED) == PackageManager.PERMISSION_GRANTED
      ) {
        "limited"
      } else if (images || video) {
        "limited"
      } else {
        "not_determined"
      }
    } else {
      val granted = ContextCompat.checkSelfPermission(context, Manifest.permission.READ_EXTERNAL_STORAGE) == PackageManager.PERMISSION_GRANTED
      if (granted) "authorized" else "not_determined"
    }
  }

  suspend fun permission(request: Boolean): String {
    val current = currentPermissionStatus()
    if (!request || current == "authorized") return current
    val perms = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
      arrayOf(Manifest.permission.READ_MEDIA_IMAGES, Manifest.permission.READ_MEDIA_VIDEO)
    } else {
      arrayOf(Manifest.permission.READ_EXTERNAL_STORAGE)
    }
    withContext(Dispatchers.Main) {
      val activity = SuzakuNativeModule.activity()
      suspendCancellableCoroutine<Map<String, Boolean>> { continuation ->
        lateinit var launcher: ActivityResultLauncher<Array<String>>
        launcher = activity.activityResultRegistry.register(
          "suzaku-backup-perm-${UUID.randomUUID()}",
          ActivityResultContracts.RequestMultiplePermissions(),
        ) { result ->
          launcher.unregister()
          if (permissionContinuation === continuation) permissionContinuation = null
          if (continuation.isActive) continuation.resume(result)
        }
        continuation.invokeOnCancellation {
          activity.runOnUiThread {
            launcher.unregister()
            if (permissionContinuation === continuation) permissionContinuation = null
          }
        }
        permissionContinuation = continuation
        try {
          launcher.launch(perms)
        } catch (error: Exception) {
          launcher.unregister()
          permissionContinuation = null
          throw error
        }
      }
    }
    val after = currentPermissionStatus()
    return if (after == "not_determined") "denied" else after
  }

  fun listAlbums(context: Context = SuzakuNativeModule.context): String {
    val status = currentPermissionStatus(context)
    if (status != "authorized" && status != "limited") return "[]"
    val buckets = LinkedHashMap<String, Album>()
    fun scan(uri: Uri) {
      val projection = arrayOf(
        MediaStore.MediaColumns.BUCKET_ID,
        MediaStore.MediaColumns.BUCKET_DISPLAY_NAME,
      )
      context.contentResolver.query(uri, projection, null, null, null)?.use { cursor ->
        val idCol = cursor.getColumnIndex(MediaStore.MediaColumns.BUCKET_ID)
        val nameCol = cursor.getColumnIndex(MediaStore.MediaColumns.BUCKET_DISPLAY_NAME)
        if (idCol < 0) return@use
        while (cursor.moveToNext()) {
          if (cursor.isNull(idCol)) continue
          val id = cursor.getString(idCol)?.takeIf { it.isNotEmpty() } ?: continue
          val title = if (nameCol >= 0 && !cursor.isNull(nameCol)) {
            cursor.getString(nameCol)?.takeIf { it.isNotBlank() } ?: id
          } else {
            id
          }
          val entry = buckets.getOrPut(id) { Album(id, title, 0) }
          entry.count += 1
        }
      }
    }
    scan(MediaStore.Images.Media.EXTERNAL_CONTENT_URI)
    scan(MediaStore.Video.Media.EXTERNAL_CONTENT_URI)
    val sorted = buckets.values.sortedWith(
      compareByDescending<Album> { it.title.equals("Camera", ignoreCase = true) }
        .thenByDescending { it.count }
        .thenBy { it.title.lowercase() }
    )
    val array = JSONArray()
    for (album in sorted) {
      array.put(
        JSONObject()
          .put("id", album.id)
          .put("title", album.title)
          .put("count", album.count)
      )
    }
    return array.toString()
  }

  fun listAssets(albumIdsJson: String, sinceMs: Long, limit: Int, context: Context = SuzakuNativeModule.context): String {
    val ids = parseStringSet(albumIdsJson)
    val assets = queryAssets(ids, sinceMs, limit.coerceIn(1, 2000), context)
    val array = JSONArray()
    for (asset in assets) {
      array.put(
        JSONObject()
          .put("id", asset.id)
          .put("albumId", asset.albumId)
          .put("filename", asset.filename)
          .put("mimeType", asset.mimeType)
          .put("sizeBytes", asset.sizeBytes)
          .put("modifiedAtMs", asset.modifiedAtMs)
          .put("isVideo", asset.isVideo)
      )
    }
    return array.toString()
  }

  internal fun queryAssets(albumIds: Set<String>, sinceMs: Long, limit: Int, context: Context): List<Asset> {
    if (albumIds.isEmpty()) return emptyList()
    val status = currentPermissionStatus(context)
    if (status != "authorized" && status != "limited") return emptyList()
    val results = ArrayList<Asset>()
    val sinceSec = if (sinceMs > 0) sinceMs / 1000L else 0L
    fun scan(uri: Uri, prefix: String, isVideo: Boolean) {
      val projection = arrayOf(
        MediaStore.MediaColumns._ID,
        MediaStore.MediaColumns.BUCKET_ID,
        MediaStore.MediaColumns.DISPLAY_NAME,
        MediaStore.MediaColumns.MIME_TYPE,
        MediaStore.MediaColumns.SIZE,
        MediaStore.MediaColumns.DATE_MODIFIED,
        MediaStore.MediaColumns.DATE_ADDED,
      )
      val placeholders = albumIds.joinToString(",") { "?" }
      val selection = buildString {
        append("${MediaStore.MediaColumns.BUCKET_ID} IN ($placeholders)")
        if (sinceSec > 0) append(" AND ${MediaStore.MediaColumns.DATE_MODIFIED} >= ?")
      }
      val args = buildList {
        addAll(albumIds)
        if (sinceSec > 0) add(sinceSec.toString())
      }.toTypedArray()
      val sortOrder = "${MediaStore.MediaColumns.DATE_MODIFIED} DESC"
      context.contentResolver.query(uri, projection, selection, args, sortOrder)?.use { cursor ->
        val idCol = cursor.getColumnIndex(MediaStore.MediaColumns._ID)
        val bucketCol = cursor.getColumnIndex(MediaStore.MediaColumns.BUCKET_ID)
        val nameCol = cursor.getColumnIndex(MediaStore.MediaColumns.DISPLAY_NAME)
        val mimeCol = cursor.getColumnIndex(MediaStore.MediaColumns.MIME_TYPE)
        val sizeCol = cursor.getColumnIndex(MediaStore.MediaColumns.SIZE)
        val modCol = cursor.getColumnIndex(MediaStore.MediaColumns.DATE_MODIFIED)
        val addCol = cursor.getColumnIndex(MediaStore.MediaColumns.DATE_ADDED)
        if (idCol < 0 || bucketCol < 0) return@use
        while (cursor.moveToNext() && results.size < limit) {
          val mediaId = cursor.getLong(idCol)
          val bucketId = cursor.getString(bucketCol) ?: continue
          val size = if (sizeCol >= 0 && !cursor.isNull(sizeCol)) cursor.getLong(sizeCol) else 0L
          if (size <= 0L || size > ImportPayload.MAX_BYTES) continue
          val filename = (if (nameCol >= 0 && !cursor.isNull(nameCol)) cursor.getString(nameCol) else null)
            ?.takeIf { it.isNotBlank() } ?: "$prefix-$mediaId.${if (isVideo) "mp4" else "jpg"}"
          val mimeType = (if (mimeCol >= 0 && !cursor.isNull(mimeCol)) cursor.getString(mimeCol) else null)
            ?.takeIf { it.isNotBlank() } ?: if (isVideo) "video/mp4" else "image/jpeg"
          val modSec = if (modCol >= 0 && !cursor.isNull(modCol)) cursor.getLong(modCol) else 0L
          val addSec = if (addCol >= 0 && !cursor.isNull(addCol)) cursor.getLong(addCol) else 0L
          val modifiedMs = maxOf(modSec, addSec) * 1000L
          results.add(Asset("$prefix:$mediaId", bucketId, filename, mimeType, size, modifiedMs, isVideo))
        }
      }
    }
    scan(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, "image", false)
    scan(MediaStore.Video.Media.EXTERNAL_CONTENT_URI, "video", true)
    return results.sortedByDescending { it.modifiedAtMs }.take(limit)
  }

  internal fun assetUri(assetId: String): Uri? {
    val parts = assetId.split(':', limit = 2)
    if (parts.size != 2) return null
    val numericId = parts[1].toLongOrNull() ?: return null
    return when (parts[0]) {
      "image" -> ContentUris.withAppendedId(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, numericId)
      "video" -> ContentUris.withAppendedId(MediaStore.Video.Media.EXTERNAL_CONTENT_URI, numericId)
      else -> null
    }
  }

  fun hashAsset(assetId: String, context: Context = SuzakuNativeModule.context): String {
    val uri = assetUri(assetId) ?: return ""
    return runCatching {
      context.contentResolver.openInputStream(uri)?.use { input ->
        ImportPayload.hashStream(input)
      }.orEmpty()
    }.getOrDefault("")
  }

  fun stageAsset(assetId: String, context: Context = SuzakuNativeModule.context): String {
    val uri = assetUri(assetId) ?: return ""
    val resolver = context.contentResolver
    var displayName: String? = null
    var declaredSize = -1L
    var mimeType = resolver.getType(uri)
    resolver.query(
      uri,
      arrayOf(MediaStore.MediaColumns.DISPLAY_NAME, MediaStore.MediaColumns.SIZE, MediaStore.MediaColumns.MIME_TYPE),
      null,
      null,
      null,
    )?.use { cursor ->
      if (cursor.moveToFirst()) {
        val nameIdx = cursor.getColumnIndex(MediaStore.MediaColumns.DISPLAY_NAME)
        val sizeIdx = cursor.getColumnIndex(MediaStore.MediaColumns.SIZE)
        val mimeIdx = cursor.getColumnIndex(MediaStore.MediaColumns.MIME_TYPE)
        if (nameIdx >= 0 && !cursor.isNull(nameIdx)) displayName = cursor.getString(nameIdx)
        if (sizeIdx >= 0 && !cursor.isNull(sizeIdx)) declaredSize = cursor.getLong(sizeIdx)
        if (mimeIdx >= 0 && !cursor.isNull(mimeIdx)) mimeType = cursor.getString(mimeIdx) ?: mimeType
      }
    }
    return runCatching {
      ImportPayload.json(
        open = { resolver.openInputStream(uri) ?: throw IOException("Asset unavailable") },
        size = declaredSize,
        move = null,
        displayName = displayName,
        mimeType = mimeType,
        fallback = uri.lastPathSegment ?: "media",
      )
    }.getOrDefault("")
  }

  fun parseConfig(raw: String): Config? {
    val json = runCatching { JSONObject(raw) }.getOrNull() ?: return null
    val albumIds = mutableSetOf<String>()
    val albumsArr = json.optJSONArray("albumIds")
    if (albumsArr != null) {
      for (i in 0 until albumsArr.length()) {
        val id = albumsArr.optString(i).trim()
        if (id.isNotEmpty()) albumIds.add(id)
      }
    }
    val tags = mutableListOf<String>()
    val tagsArr = json.optJSONArray("tags")
    if (tagsArr != null) {
      for (i in 0 until tagsArr.length()) {
        val tag = tagsArr.optString(i).trim()
        if (tag.isNotEmpty()) tags.add(tag)
      }
    }
    return Config(
      enabled = json.optBoolean("enabled", false),
      albumIds = albumIds,
      wifiOnly = json.optBoolean("wifiOnly", false),
      chargingOnly = json.optBoolean("chargingOnly", false),
      serverUrl = json.optString("serverUrl", "").trim().trimEnd('/'),
      folderId = json.optString("folderId", "").trim().takeIf { it.isNotEmpty() },
      tags = tags,
    )
  }

  fun configure(configJson: String, context: Context = SuzakuNativeModule.context): Boolean {
    val config = parseConfig(configJson) ?: return false
    context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
      .edit()
      .putString(KEY_CONFIG, configJson)
      .apply()
    TransferPolicy.wifiOnly = config.wifiOnly
    TransferPolicy.chargingOnly = config.chargingOnly
    val manager = WorkManager.getInstance(context)
    if (!config.enabled || config.albumIds.isEmpty() || config.serverUrl.isEmpty()) {
      manager.cancelUniqueWork(TRIGGER_WORK_NAME)
      manager.cancelUniqueWork(PERIODIC_WORK_NAME)
      return true
    }
    scheduleTriggerWork(manager, config.chargingOnly)
    schedulePeriodicWork(manager, config.chargingOnly)
    return true
  }

  internal fun scheduleTriggerWork(manager: WorkManager, chargingOnly: Boolean) {
    val constraints = Constraints.Builder()
      .setRequiredNetworkType(NetworkType.CONNECTED)
      .setRequiresCharging(chargingOnly)
      .addContentUriTrigger(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, true)
      .addContentUriTrigger(MediaStore.Video.Media.EXTERNAL_CONTENT_URI, true)
      .setTriggerContentUpdateDelay(5, TimeUnit.SECONDS)
      .setTriggerContentMaxDelay(60, TimeUnit.SECONDS)
      .build()
    val request = OneTimeWorkRequestBuilder<CameraBackupWorker>()
      .setConstraints(constraints)
      .addTag("suzaku-camera-backup")
      .build()
    manager.enqueueUniqueWork(TRIGGER_WORK_NAME, ExistingWorkPolicy.REPLACE, request)
  }

  internal fun schedulePeriodicWork(manager: WorkManager, chargingOnly: Boolean) {
    val constraints = Constraints.Builder()
      .setRequiredNetworkType(NetworkType.CONNECTED)
      .setRequiresCharging(chargingOnly)
      .build()
    val request = PeriodicWorkRequestBuilder<CameraBackupWorker>(15, TimeUnit.MINUTES)
      .setConstraints(constraints)
      .addTag("suzaku-camera-backup")
      .build()
    manager.enqueueUniquePeriodicWork(PERIODIC_WORK_NAME, ExistingPeriodicWorkPolicy.UPDATE, request)
  }

  fun observe(callback: Callback<(String) -> Unit>?) {
    val context = SuzakuNativeModule.context
    mediaObserver?.let { runCatching { context.contentResolver.unregisterContentObserver(it) } }
    mediaObserver = null
    observerCallback = callback
    if (callback == null) return
    val observer = object : ContentObserver(mainHandler) {
      override fun onChange(selfChange: Boolean) {
        observerCallback?.callAndForget(JSONObject().put("type", "library_changed").toString())
      }
    }
    runCatching {
      context.contentResolver.registerContentObserver(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, true, observer)
      context.contentResolver.registerContentObserver(MediaStore.Video.Media.EXTERNAL_CONTENT_URI, true, observer)
      mediaObserver = observer
    }
  }

  internal fun checkHashesRemote(serverUrl: String, token: String, hashes: List<String>): Set<String>? {
    if (hashes.isEmpty()) return emptySet()
    val connection = (URL("$serverUrl/api/item/check-hashes").openConnection() as HttpURLConnection).apply {
      requestMethod = "POST"
      connectTimeout = 15_000
      readTimeout = 20_000
      doOutput = true
      setRequestProperty("Content-Type", "application/json")
      for ((k, v) in Downloader.headers(token)) setRequestProperty(k, v)
    }
    return try {
      val payload = JSONObject().put("hashes", JSONArray(hashes)).toString().toByteArray()
      connection.outputStream.use { it.write(payload) }
      val status = connection.responseCode
      if (status == 404 || status == 405) return null
      if (status !in 200..299) return null
      val body = connection.inputStream.bufferedReader().use { it.readText() }
      val data = JSONObject(body).optJSONObject("data") ?: JSONObject(body)
      val existing = data.optJSONArray("existing") ?: return emptySet()
      buildSet {
        for (i in 0 until existing.length()) {
          val h = existing.optString(i).lowercase()
          if (h.length == 64) add(h)
        }
      }
    } catch (_: Throwable) {
      null
    } finally {
      connection.disconnect()
    }
  }

  internal fun buildStreamUrl(config: Config, filename: String, mimeType: String): String {
    val enc = { s: String -> URLEncoder.encode(s, "UTF-8") }
    return buildString {
      append(config.serverUrl)
      append("/api/item/upload/stream?filename=")
      append(enc(filename))
      append("&mimeType=")
      append(enc(mimeType))
      if (!config.folderId.isNullOrEmpty()) {
        append("&folderId=")
        append(enc(config.folderId))
      }
      if (config.tags.isNotEmpty()) {
        append("&tags=")
        append(enc(config.tags.joinToString(",")))
      }
      append("&resume=1")
    }
  }

  internal suspend fun runBackgroundPass(context: Context): Boolean = withContext(Dispatchers.IO) {
    val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
    val config = parseConfig(prefs.getString(KEY_CONFIG, "").orEmpty()) ?: return@withContext true
    if (!config.enabled || config.albumIds.isEmpty() || config.serverUrl.isEmpty()) return@withContext true
    if (TransferPolicy.waiting(config.wifiOnly)) return@withContext false
    if (config.chargingOnly && TransferPolicy.waitingForCharging(true)) return@withContext false
    val status = currentPermissionStatus(context)
    if (status != "authorized" && status != "limited") return@withContext true

    val token = runCatching { SecretStore.get("bearer_token").orEmpty() }.getOrDefault("")
    val verifiedJson = runCatching { JSONObject(prefs.getString(KEY_VERIFIED, "{}").orEmpty()) }.getOrElse { JSONObject() }
    val serverVerified = verifiedJson.optJSONObject(config.serverUrl) ?: JSONObject()

    val candidates = queryAssets(config.albumIds, 0L, 256, context).filter { asset ->
      val prev = serverVerified.optJSONObject(asset.id)
      prev == null || prev.optLong("modifiedAtMs", -1L) != asset.modifiedAtMs
    }
    if (candidates.isEmpty()) return@withContext true

    val hashed = ArrayList<Pair<Asset, String>>()
    for (asset in candidates) {
      coroutineContext.ensureActive()
      if (TransferPolicy.waiting(config.wifiOnly) || (config.chargingOnly && TransferPolicy.waitingForCharging(true))) {
        return@withContext false
      }
      val digest = hashAsset(asset.id, context)
      if (digest.length == 64) hashed.add(asset to digest)
    }

    val existing = mutableSetOf<String>()
    var batchCheckSupported = true
    for (chunk in hashed.chunked(CHECK_HASHES_BATCH)) {
      if (!batchCheckSupported) break
      val reply = checkHashesRemote(config.serverUrl, token, chunk.map { it.second })
      if (reply == null) {
        batchCheckSupported = false
      } else {
        existing.addAll(reply)
      }
    }

    val manager = WorkManager.getInstance(context)
    var queued = 0
    var skipped = 0
    for ((asset, digest) in hashed) {
      coroutineContext.ensureActive()
      if (digest in existing) {
        serverVerified.put(asset.id, JSONObject().put("hash", digest).put("modifiedAtMs", asset.modifiedAtMs).put("status", "skipped"))
        skipped += 1
        continue
      }
      val stagedRaw = stageAsset(asset.id, context)
      val staged = runCatching { JSONObject(stagedRaw) }.getOrNull() ?: continue
      val transferPath = staged.optString("transferPath")
      if (transferPath.isEmpty()) continue
      val streamUrl = buildStreamUrl(config, staged.optString("filename", asset.filename), staged.optString("mimeType", asset.mimeType))
      Transfers.enqueue(manager, streamUrl, token, transferPath, config.chargingOnly)
      serverVerified.put(asset.id, JSONObject().put("hash", digest).put("modifiedAtMs", asset.modifiedAtMs).put("status", "queued"))
      queued += 1
    }

    verifiedJson.put(config.serverUrl, serverVerified)
    prefs.edit().putString(KEY_VERIFIED, verifiedJson.toString()).apply()
    if (queued > 0 || skipped > 0) {
      observerCallback?.callAndForget(
        JSONObject()
          .put("type", "background_pass")
          .put("queued", queued)
          .put("skipped", skipped)
          .toString()
      )
    }
    scheduleTriggerWork(manager, config.chargingOnly)
    true
  }

  private fun parseStringSet(json: String): Set<String> {
    val array = runCatching { JSONArray(json) }.getOrNull() ?: return emptySet()
    return buildSet {
      for (i in 0 until array.length()) {
        val value = array.optString(i).trim()
        if (value.isNotEmpty()) add(value)
      }
    }
  }
}

class CameraBackupWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
  override suspend fun doWork(): Result {
    SuzakuNativeModule.initialize(applicationContext)
    return if (CameraBackup.runBackgroundPass(applicationContext)) {
      Result.success()
    } else {
      Result.retry()
    }
  }
}
