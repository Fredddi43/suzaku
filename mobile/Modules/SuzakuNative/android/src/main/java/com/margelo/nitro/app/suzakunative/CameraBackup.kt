package com.margelo.nitro.app.suzakunative

import android.Manifest
import android.content.ContentUris
import android.content.Context
import android.database.sqlite.SQLiteDatabase
import android.os.BatteryManager
import java.security.MessageDigest
import kotlinx.coroutines.sync.Mutex
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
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
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.net.URLEncoder
import java.util.UUID
import java.util.concurrent.TimeUnit
import kotlin.coroutines.resume
import kotlinx.coroutines.CancellableContinuation
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject

/**
 * Opt-in camera-roll backup on Android:
 * - Runtime photo/video read permissions (`READ_MEDIA_IMAGES`, `READ_MEDIA_VIDEO`,
 *   `READ_MEDIA_VISUAL_USER_SELECTED`, and `READ_EXTERNAL_STORAGE` on API <= 32).
 * - `MediaStore` bucket (album) enumeration and asset listing.
 * - Streaming BLAKE3 hashing and direct MediaStore upload without a local copy.
 * - `WorkManager` background scheduling via `ContentUriTrigger` + 15-minute periodic fallback,
 *   enforcing Wi-Fi and optional charging gates and batch `POST /api/item/check-hashes`.
 */
internal object CameraBackup {
  private const val PREFS_NAME = "suzaku_camera_backup"
  private const val KEY_CONFIG = "config_json"
  private const val KEY_BINDING = "binding"
  internal const val TRIGGER_WORK_NAME = "suzaku-camera-backup-trigger"
  internal const val PERIODIC_WORK_NAME = "suzaku-camera-backup-periodic"
  private const val PAGE_SIZE = 32

  private val pass = Mutex()
  private var permissionContinuation: CancellableContinuation<Map<String, Boolean>>? = null
  @Volatile private var generation = 0L
  @Volatile private var running: String? = null
  @Volatile private var pending = 0
  private var connection: HttpURLConnection? = null
  private val prefs get() = SuzakuNativeModule.context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)

  // One row per asset, outside Android Auto Backup. No paths, bearer or original bytes.
  private val ledger by lazy {
    val file = java.io.File(SuzakuNativeModule.context.noBackupFilesDir, "camera-backup.sqlite")
    SQLiteDatabase.openOrCreateDatabase(file, null).apply {
      execSQL("CREATE TABLE IF NOT EXISTS assets(scope TEXT, id TEXT, modified INTEGER, size INTEGER, status TEXT, PRIMARY KEY(scope,id))")
    }
  }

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
    val scope: String,
    val profileId: String,
    val backupLibraryId: String,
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
    val perms = if (Build.VERSION.SDK_INT >= 34) {
      arrayOf(Manifest.permission.READ_MEDIA_IMAGES, Manifest.permission.READ_MEDIA_VIDEO, Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED)
    } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
      arrayOf(Manifest.permission.READ_MEDIA_IMAGES, Manifest.permission.READ_MEDIA_VIDEO)
    } else {
      arrayOf(Manifest.permission.READ_EXTERNAL_STORAGE)
    }
    withContext(Dispatchers.Main) {
      if (permissionContinuation != null) return@withContext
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

  // Walk both cursors to exhaustion. Only unconfirmed entries occupy a batch.
  internal fun scanPages(albumIds: Set<String>, context: Context, verified: (Asset) -> Boolean, consume: (List<Asset>) -> Unit) {
    if (albumIds.isEmpty()) return
    val page = ArrayList<Asset>()
    var batchBytes = 0L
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
      val selection = "${MediaStore.MediaColumns.BUCKET_ID} IN ($placeholders)" +
        (if (Build.VERSION.SDK_INT >= 29) " AND is_pending=0" else "") +
        (if (Build.VERSION.SDK_INT >= 30) " AND is_trashed=0" else "")
      val args = albumIds.toTypedArray()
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
        while (cursor.moveToNext()) {
          val mediaId = cursor.getLong(idCol)
          val bucketId = cursor.getString(bucketCol) ?: continue
          val size = if (sizeCol >= 0 && !cursor.isNull(sizeCol)) cursor.getLong(sizeCol) else 0L
          if (size <= 0L) continue
          val filename = (if (nameCol >= 0 && !cursor.isNull(nameCol)) cursor.getString(nameCol) else null)
            ?.takeIf { it.isNotBlank() } ?: "$prefix-$mediaId.${if (isVideo) "mp4" else "jpg"}"
          val mimeType = (if (mimeCol >= 0 && !cursor.isNull(mimeCol)) cursor.getString(mimeCol) else null)
            ?.takeIf { it.isNotBlank() } ?: if (isVideo) "video/mp4" else "image/jpeg"
          val modSec = if (modCol >= 0 && !cursor.isNull(modCol)) cursor.getLong(modCol) else 0L
          val addSec = if (addCol >= 0 && !cursor.isNull(addCol)) cursor.getLong(addCol) else 0L
          val modifiedMs = maxOf(modSec, addSec) * 1000L
          val asset = Asset("$prefix:$mediaId", bucketId, filename, mimeType, size, modifiedMs, isVideo)
          if (verified(asset)) continue
          page.add(asset)
          batchBytes += asset.sizeBytes
          if (page.size == PAGE_SIZE || batchBytes >= 64L * 1024 * 1024) {
            consume(page)
            page.clear()
            batchBytes = 0L
          }
        }
      }
    }
    scan(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, "image", false)
    scan(MediaStore.Video.Media.EXTERNAL_CONTENT_URI, "video", true)
    if (page.isNotEmpty()) consume(page)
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
      enabled = json.opt("enabled") == true,
      scope = json.optString("scope"),
      profileId = json.optString("profileId"),
      backupLibraryId = json.optString("backupLibraryId"),
      albumIds = albumIds,
      wifiOnly = json.optBoolean("wifiOnly", false),
      chargingOnly = json.optBoolean("chargingOnly", false),
      serverUrl = json.optString("serverUrl", "").trim().trimEnd('/'),
      folderId = (json.opt("folderId") as? String)?.trim()?.takeIf { it.isNotEmpty() },
      tags = tags,
    )
  }

  internal fun binding(raw: String, token: String): String =
    MessageDigest.getInstance("SHA-256").digest("$raw\u0000$token".toByteArray()).joinToString("") { "%02x".format(it) }

  @Synchronized
  fun configure(configJson: String, bearerToken: String): Boolean {
    val config = parseConfig(configJson)
    val enabled = config != null && config.enabled && config.albumIds.isNotEmpty() && bearerToken.isNotBlank() &&
      config.scope.isNotBlank() && config.profileId.matches(Regex("profile-[0-9a-f]{8}")) &&
      config.backupLibraryId.matches(Regex("[0-9a-f]{64}")) && config.serverUrl.isNotBlank()
    val digest = if (enabled) binding(configJson, bearerToken) else null
    if (enabled && prefs.getString(KEY_BINDING, null) == digest && prefs.getString(KEY_CONFIG, null) == configJson) return true
    if (!enabled && !prefs.contains(KEY_CONFIG) && !prefs.contains(KEY_BINDING)) return configJson.isEmpty() || config?.enabled == false
    generation++
    connection?.disconnect()
    connection = null
    // Invalidate durably before returning to a caller switching accounts.
    val persisted = prefs.edit().putString(KEY_CONFIG, if (enabled) configJson else null).putString(KEY_BINDING, digest).commit()
    val manager = WorkManager.getInstance(SuzakuNativeModule.context)
    manager.cancelUniqueWork(TRIGGER_WORK_NAME)
    manager.cancelUniqueWork(PERIODIC_WORK_NAME)
    if (!persisted) return false
    if (!enabled) return configJson.isEmpty() || config?.enabled == false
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
      .addTag(TRIGGER_WORK_NAME)
      .setConstraints(constraints)
      .addTag("suzaku-camera-backup")
      .build()
    manager.enqueueUniqueWork(TRIGGER_WORK_NAME, ExistingWorkPolicy.APPEND_OR_REPLACE, request)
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

    }
  }

  private fun pause(config: Config): String? = when {
    TransferPolicy.waiting(config.wifiOnly) -> "wifi"
    config.chargingOnly && !(SuzakuNativeModule.context.getSystemService(Context.BATTERY_SERVICE) as BatteryManager).isCharging -> "charging"
    else -> null
  }

  fun status(scope: String): String {
    val config = parseConfig(prefs.getString(KEY_CONFIG, null).orEmpty())
    if (config?.scope != scope) return "{}"
    val result = JSONObject().put("running", running == scope)
      .put("pending", if (running == scope) pending else 0).put("pausedReason", pause(config))
    ledger.rawQuery("SELECT status, count(*) FROM assets WHERE scope=? GROUP BY status", arrayOf(scope)).use {
      while (it.moveToNext()) result.put(it.getString(0), it.getInt(1))
    }
    return result.toString()
  }

  private fun confirmed(scope: String, asset: Asset): Boolean =
    ledger.rawQuery("SELECT modified,size,status FROM assets WHERE scope=? AND id=?", arrayOf(scope, asset.id)).use {
      it.moveToFirst() && it.getLong(0) == asset.modifiedAtMs && it.getLong(1) == asset.sizeBytes &&
        it.getString(2) in setOf("backedUp", "skipped")
    }

  private fun record(scope: String, asset: Asset, status: String) {
    ledger.execSQL("INSERT OR REPLACE INTO assets VALUES(?,?,?,?,?)",
      arrayOf<Any>(scope, asset.id, asset.modifiedAtMs, asset.sizeBytes, status))
  }

  // Never follow a redirect with the user's bearer, hashes or photo bytes.
  internal fun post(config: Config, token: String, endpoint: String, digest: String?,
    size: Long, check: () -> Unit, write: (java.io.OutputStream) -> Unit): JSONObject {
    val request = URL(endpoint).openConnection() as HttpURLConnection
    synchronized(this) {
      check()
      connection = request
    }
    try {
      request.instanceFollowRedirects = false
      request.requestMethod = "POST"
      request.connectTimeout = 15_000
      request.readTimeout = 60_000
      request.doOutput = true
      request.setFixedLengthStreamingMode(size)
      request.setRequestProperty("Content-Type", if (digest == null) "application/json" else "application/octet-stream")
      request.setRequestProperty("X-Suzaku-Backup-Library", config.backupLibraryId)
      if (digest != null) request.setRequestProperty("X-Suzaku-Blake3", digest)
      for ((k, v) in Downloader.headers(token)) request.setRequestProperty(k, v)
      check()
      request.outputStream.use(write)
      check()
      if (request.responseCode != 200) throw IOException("Backup rejected")
      val reply = JSONObject(request.inputStream.bufferedReader().use { it.readText() })
      if (reply.optString("status") != "success") throw IOException("Backup failed")
      return reply.getJSONObject("data")
    } finally {
      synchronized(this) { if (connection === request) connection = null }
      request.disconnect()
    }
  }

  internal fun checkHashesRemote(config: Config, token: String, hashes: List<String>, check: () -> Unit): Set<String> {
    val payload = JSONObject().put("hashes", JSONArray(hashes)).put("backupLibraryId", config.backupLibraryId).toString().toByteArray()
    val data = post(config, token, "${config.serverUrl}/api/item/check-hashes", null, payload.size.toLong(), check) { it.write(payload) }
    if (data.getString("backupLibraryId") != config.backupLibraryId) throw IOException("Library changed")
    val existing = data.getJSONArray("existing")
    return (0 until existing.length()).map { existing.getString(it) }.toSet()
  }

  private fun upload(config: Config, token: String, asset: Asset, digest: String, check: () -> Unit) {
    val resolver = SuzakuNativeModule.context.contentResolver
    val uri = requireNotNull(assetUri(asset.id))
    resolver.query(uri, arrayOf(MediaStore.MediaColumns.BUCKET_ID), null, null, null).use {
      if (it == null || !it.moveToFirst() || it.getString(0) != asset.albumId) throw IOException("Album changed")
    }
    val data = post(config, token, buildStreamUrl(config, asset.filename, asset.mimeType), digest, asset.sizeBytes, check) { out ->
      requireNotNull(resolver.openInputStream(uri)).use { input ->
        val buffer = ByteArray(256 * 1024)
        while (true) {
          val n = input.read(buffer)
          if (n < 0) break
          check()
          out.write(buffer, 0, n)
        }
      }
    }
    if ((data.opt("id") as? String).isNullOrBlank()) throw IOException("Missing upload receipt")
  }

  fun runPass(scope: String? = null, readToken: (String) -> String? = SecretStore::get, workerStopped: () -> Boolean = { false }): Boolean {
    if (!pass.tryLock()) return false
    try {
      val context = SuzakuNativeModule.context
      val (epoch, raw, expected) = synchronized(this) {
        Triple(generation, prefs.getString(KEY_CONFIG, null) ?: return true, prefs.getString(KEY_BINDING, null))
      }
      val config = parseConfig(raw) ?: return false
      if (!config.enabled || (scope != null && config.scope != scope)) return false
      if (currentPermissionStatus(context) !in setOf("authorized", "limited")) return true
      val token = readToken("profile_token_${config.profileId}") ?: return false
      if (token.isBlank() || expected != binding(raw, token)) return false
      fun current() {
        if (generation != epoch || workerStopped()) throw IOException("Cancelled")
      }
      fun gate() {
        current()
        if (pause(config) != null) throw IOException("Paused")
      }
      gate()
      running = config.scope
      var failed = false
      scanPages(config.albumIds, context, { current(); confirmed(config.scope, it) }) { page ->
        pending = page.size
        val hashed = page.mapNotNull { asset ->
          gate()
          val digest = if (asset.sizeBytes > ImportPayload.MAX_BYTES) null else runCatching {
            context.contentResolver.openInputStream(requireNotNull(assetUri(asset.id)))?.use {
              ImportPayload.hashStream(it, ::current)
            }
          }.getOrNull()
          if (digest == null) {
            gate()
            record(config.scope, asset, "failed")
            failed = true
            pending--
            null
          } else asset to digest
        }
        if (hashed.isEmpty()) return@scanPages
        val existing = try {
          checkHashesRemote(config, token, hashed.map { it.second }, ::gate).toMutableSet()
        } catch (error: Exception) {
          gate()
          hashed.forEach { record(config.scope, it.first, "failed") }
          throw error
        }
        for ((asset, digest) in hashed) {
          gate()
          val result = if (digest in existing) "skipped" else try {
            upload(config, token, asset, digest, ::gate)
            existing.add(digest)
            "backedUp"
          } catch (_: Exception) {
            failed = true
            "failed"
          }
          gate()
          record(config.scope, asset, result)
          pending--
        }
      }
      return !failed
    } catch (_: Exception) {
      return false
    } finally {
      running = null
      pending = 0
      pass.unlock()
    }
  }

  @Synchronized
  fun rearmTrigger(epoch: Long) {
    if (generation != epoch) return
    val config = parseConfig(prefs.getString(KEY_CONFIG, null).orEmpty()) ?: return
    scheduleTriggerWork(WorkManager.getInstance(SuzakuNativeModule.context), config.chargingOnly)
  }
  fun epoch() = generation
}

class CameraBackupWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
  override suspend fun doWork(): Result = withContext(Dispatchers.IO) {
    SuzakuNativeModule.initialize(applicationContext)
    val epoch = CameraBackup.epoch()
    if (!CameraBackup.runPass { isStopped }) return@withContext Result.retry()
    if (CameraBackup.TRIGGER_WORK_NAME in tags && !isStopped) CameraBackup.rearmTrigger(epoch)
    Result.success()
  }
}
