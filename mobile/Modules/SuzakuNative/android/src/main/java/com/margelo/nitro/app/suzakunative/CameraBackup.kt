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
  private const val KEY_PERMISSION_REQUESTED = "permission_requested"
  private const val KEY_MEDIA_LOCATION_REQUESTED = "media_location_requested"
  internal const val TRIGGER_WORK_NAME = "suzaku-camera-backup-trigger"
  internal const val PERIODIC_WORK_NAME = "suzaku-camera-backup-periodic"
  internal const val PAGE_SIZE = 256
  internal const val MAX_PAGE_BYTES = 1024L * 1024L * 1024L
  private const val MAX_RECENT_FAILURES = 20

  internal object FailureReason {
    const val TOO_LARGE = "too_large"
    const val STORAGE_FULL = "storage_full"
    const val READ_ERROR = "read_error"
    const val AUTH = "auth"
    const val LIBRARY_CHANGED = "library_changed"
    const val NETWORK = "network"
    const val SERVER_REJECTED = "server_rejected"
    const val UNKNOWN = "unknown"
  }

  internal class BackupException(
    val reason: String,
    message: String,
    cause: Throwable? = null,
  ) : IOException(message, cause)

  internal data class LedgerRecord(
    val asset: Asset,
    val status: String,
    val errorCode: String? = null,
    val failedAtMs: Long? = null,
  )

  private data class PassError(val scope: String, val reason: String, val atMs: Long)

  private val pass = Mutex()
  private var permissionContinuation: CancellableContinuation<Map<String, Boolean>>? = null
  @Volatile private var generation = 0L
  @Volatile private var running: String? = null
  @Volatile private var pending = 0
  @Volatile private var lastError: PassError? = null
  private var connection: HttpURLConnection? = null
  private val prefs get() = SuzakuNativeModule.context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)

  // One row per asset, outside Android Auto Backup. No paths, bearer or original bytes.
  private val ledger by lazy {
    openLedger(java.io.File(SuzakuNativeModule.context.noBackupFilesDir, "camera-backup.sqlite"))
  }

  internal fun openLedger(file: java.io.File): SQLiteDatabase {
    file.parentFile?.mkdirs()
    return SQLiteDatabase.openOrCreateDatabase(file, null).apply {
      rawQuery("PRAGMA journal_mode=WAL", null).use { it.moveToFirst() }
      execSQL("PRAGMA synchronous=NORMAL")
      execSQL(
        "CREATE TABLE IF NOT EXISTS assets(" +
          "scope TEXT, id TEXT, modified INTEGER, size INTEGER, status TEXT, " +
          "error_code TEXT, label TEXT, failed_at INTEGER, PRIMARY KEY(scope,id))"
      )
      val columns = HashSet<String>()
      rawQuery("PRAGMA table_info(assets)", null).use { cursor ->
        val nameCol = cursor.getColumnIndex("name")
        while (cursor.moveToNext()) {
          if (nameCol >= 0) columns.add(cursor.getString(nameCol))
        }
      }
      if ("error_code" !in columns) execSQL("ALTER TABLE assets ADD COLUMN error_code TEXT")
      if ("label" !in columns) execSQL("ALTER TABLE assets ADD COLUMN label TEXT")
      if ("failed_at" !in columns) execSQL("ALTER TABLE assets ADD COLUMN failed_at INTEGER")
      execSQL("CREATE INDEX IF NOT EXISTS idx_assets_scope_status ON assets(scope, status)")
      execSQL("CREATE INDEX IF NOT EXISTS idx_assets_scope_failed ON assets(scope, status, failed_at DESC) WHERE status='failed'")
    }
  }

  internal fun sanitizeLabel(filename: String): String {
    val base = filename.substringAfterLast('/').substringAfterLast('\\').trim()
    val clean = base.ifEmpty { "media" }
    return if (clean.length <= 120) clean else clean.take(120)
  }

  private fun isStorageFull(error: Throwable?): Boolean {
    var cursor = error
    while (cursor != null) {
      if (cursor is android.system.ErrnoException && cursor.errno == android.system.OsConstants.ENOSPC) return true
      val msg = cursor.message
      if (msg != null && (msg.contains("ENOSPC", ignoreCase = true) || msg.contains("No space left on device", ignoreCase = true))) {
        return true
      }
      cursor = cursor.cause
    }
    return false
  }

  private fun classifyError(error: Throwable): String = when {
    error is BackupException -> error.reason
    isStorageFull(error) -> FailureReason.STORAGE_FULL
    error is SecurityException -> FailureReason.READ_ERROR
    error is java.net.SocketTimeoutException ||
      error is java.net.UnknownHostException ||
      error is java.net.ConnectException ||
      error is java.net.SocketException ||
      error is javax.net.ssl.SSLException ||
      error is IOException -> FailureReason.NETWORK
    else -> FailureReason.UNKNOWN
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

  internal fun markPermissionRequested(context: Context = SuzakuNativeModule.context, requested: Boolean = true) {
    context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
      .edit()
      .putBoolean(KEY_PERMISSION_REQUESTED, requested)
      .apply()
  }

  internal fun markMediaLocationRequested(context: Context = SuzakuNativeModule.context, requested: Boolean = true) {
    context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
      .edit()
      .putBoolean(KEY_MEDIA_LOCATION_REQUESTED, requested)
      .apply()
  }

  internal fun wasMediaLocationRequested(context: Context = SuzakuNativeModule.context): Boolean =
    context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
      .getBoolean(KEY_MEDIA_LOCATION_REQUESTED, false)

  fun currentPermissionStatus(context: Context = SuzakuNativeModule.context): String {
    val wasRequested = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
      .getBoolean(KEY_PERMISSION_REQUESTED, false)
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
      } else if (wasRequested) {
        "denied"
      } else {
        "not_determined"
      }
    } else {
      val granted = ContextCompat.checkSelfPermission(context, Manifest.permission.READ_EXTERNAL_STORAGE) == PackageManager.PERMISSION_GRANTED
      if (granted) "authorized" else if (wasRequested) "denied" else "not_determined"
    }
  }

  internal fun originalMediaUri(context: Context, uri: Uri): Uri {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q &&
      ContextCompat.checkSelfPermission(context, Manifest.permission.ACCESS_MEDIA_LOCATION) == PackageManager.PERMISSION_GRANTED
    ) {
      return try {
        MediaStore.setRequireOriginal(uri)
      } catch (_: UnsupportedOperationException) {
        uri
      } catch (_: SecurityException) {
        uri
      }
    }
    return uri
  }

  suspend fun permission(request: Boolean): String {
    val current = currentPermissionStatus()
    if (!request) return current
    val needsMediaLocation = Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q &&
      ContextCompat.checkSelfPermission(SuzakuNativeModule.context, Manifest.permission.ACCESS_MEDIA_LOCATION) != PackageManager.PERMISSION_GRANTED &&
      !wasMediaLocationRequested()
    if (current == "authorized" && !needsMediaLocation) return current
    val perms = buildList {
      if (current != "authorized") {
        if (Build.VERSION.SDK_INT >= 34) {
          add(Manifest.permission.READ_MEDIA_IMAGES)
          add(Manifest.permission.READ_MEDIA_VIDEO)
          add(Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED)
        } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
          add(Manifest.permission.READ_MEDIA_IMAGES)
          add(Manifest.permission.READ_MEDIA_VIDEO)
        } else {
          add(Manifest.permission.READ_EXTERNAL_STORAGE)
        }
      }
      if (needsMediaLocation) {
        add(Manifest.permission.ACCESS_MEDIA_LOCATION)
      }
    }.toTypedArray()
    if (perms.isEmpty()) return current
    if (current != "authorized") markPermissionRequested()
    if (needsMediaLocation) markMediaLocationRequested()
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
  // Flush at PAGE_SIZE (256) or MAX_PAGE_BYTES (1 GiB) so video-heavy rolls
  // commit incremental progress well inside WorkManager's execution window.
  internal fun scanPages(albumIds: Set<String>, context: Context, verified: (Asset) -> Boolean, consume: (List<Asset>) -> Unit) {
    if (albumIds.isEmpty()) return
    val page = ArrayList<Asset>(PAGE_SIZE)
    var pageBytes = 0L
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
          pageBytes += asset.sizeBytes
          if (page.size >= PAGE_SIZE || pageBytes >= MAX_PAGE_BYTES) {
            consume(page)
            page.clear()
            pageBytes = 0L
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
    if (!enabled || lastError?.scope != config?.scope) lastError = null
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
    TransferPolicy.waitingForBackupWifi(config.wifiOnly) -> "wifi"
    config.chargingOnly && !(SuzakuNativeModule.context.getSystemService(Context.BATTERY_SERVICE) as BatteryManager).isCharging -> "charging"
    else -> null
  }

  internal fun statusFromLedger(
    db: SQLiteDatabase,
    scope: String,
    isRunning: Boolean,
    pendingCount: Int,
    pausedReason: String?,
    inMemoryLastError: Pair<String, Long>? = null,
  ): JSONObject {
    val result = JSONObject()
      .put("running", isRunning)
      .put("pending", if (isRunning) pendingCount else 0)
      .put("pausedReason", pausedReason)
    db.rawQuery("SELECT status, count(*) FROM assets WHERE scope=? GROUP BY status", arrayOf(scope)).use {
      while (it.moveToNext()) result.put(it.getString(0), it.getInt(1))
    }
    val reasons = JSONObject()
    db.rawQuery(
      "SELECT COALESCE(error_code, ?), count(*) FROM assets WHERE scope=? AND status='failed' GROUP BY COALESCE(error_code, ?)",
      arrayOf(FailureReason.UNKNOWN, scope, FailureReason.UNKNOWN),
    ).use {
      while (it.moveToNext()) reasons.put(it.getString(0), it.getInt(1))
    }
    val recent = JSONArray()
    var persistedLastReason: String? = null
    var persistedLastAt = 0L
    db.rawQuery(
      "SELECT id, COALESCE(label, id), COALESCE(error_code, ?), COALESCE(failed_at, 0) " +
        "FROM assets WHERE scope=? AND status='failed' ORDER BY failed_at DESC, id ASC LIMIT ?",
      arrayOf(FailureReason.UNKNOWN, scope, MAX_RECENT_FAILURES.toString()),
    ).use {
      while (it.moveToNext()) {
        val id = it.getString(0)
        val label = it.getString(1)
        val reason = it.getString(2)
        val failedAt = it.getLong(3)
        if (persistedLastReason == null) {
          persistedLastReason = reason
          persistedLastAt = failedAt
        }
        recent.put(
          JSONObject()
            .put("id", id)
            .put("label", label)
            .put("reason", reason)
            .put("failedAt", failedAt),
        )
      }
    }
    if (reasons.length() > 0) result.put("failureReasons", reasons)
    if (recent.length() > 0) result.put("recentFailures", recent)
    val effectiveError = inMemoryLastError ?: persistedLastReason?.let { it to persistedLastAt }
    if (effectiveError != null) {
      result.put("lastError", JSONObject().put("reason", effectiveError.first).put("at", effectiveError.second))
    }
    return result
  }

  fun status(scope: String): String {
    val config = parseConfig(prefs.getString(KEY_CONFIG, null).orEmpty())
    if (config?.scope != scope) return "{}"
    val memError = lastError?.takeIf { it.scope == scope }?.let { it.reason to it.atMs }
    return statusFromLedger(
      db = ledger,
      scope = scope,
      isRunning = running == scope,
      pendingCount = pending,
      pausedReason = pause(config),
      inMemoryLastError = memError,
    ).toString()
  }

  internal fun loadConfirmed(db: SQLiteDatabase, scope: String): HashMap<String, Pair<Long, Long>> {
    val map = HashMap<String, Pair<Long, Long>>()
    db.rawQuery(
      "SELECT id, modified, size FROM assets WHERE scope=? AND status IN ('backedUp','skipped')",
      arrayOf(scope),
    ).use { cursor ->
      while (cursor.moveToNext()) {
        map[cursor.getString(0)] = cursor.getLong(1) to cursor.getLong(2)
      }
    }
    return map
  }

  internal fun recordBatch(db: SQLiteDatabase, scope: String, records: List<LedgerRecord>) {
    if (records.isEmpty()) return
    db.beginTransactionNonExclusive()
    try {
      val stmt = db.compileStatement(
        "INSERT OR REPLACE INTO assets(scope, id, modified, size, status, error_code, label, failed_at) VALUES(?,?,?,?,?,?,?,?)",
      )
      try {
        for (entry in records) {
          stmt.clearBindings()
          stmt.bindString(1, scope)
          stmt.bindString(2, entry.asset.id)
          stmt.bindLong(3, entry.asset.modifiedAtMs)
          stmt.bindLong(4, entry.asset.sizeBytes)
          stmt.bindString(5, entry.status)
          if (entry.status == "failed") {
            stmt.bindString(6, entry.errorCode ?: FailureReason.UNKNOWN)
            stmt.bindString(7, sanitizeLabel(entry.asset.filename))
            stmt.bindLong(8, entry.failedAtMs ?: System.currentTimeMillis())
          } else {
            stmt.bindNull(6)
            stmt.bindNull(7)
            stmt.bindNull(8)
          }
          stmt.executeInsert()
        }
      } finally {
        stmt.close()
      }
      db.setTransactionSuccessful()
    } finally {
      db.endTransaction()
    }
  }

  internal fun pruneStaleFailures(db: SQLiteDatabase, scope: String, seenIds: Set<String>) {
    val stale = ArrayList<String>()
    db.rawQuery("SELECT id FROM assets WHERE scope=? AND status='failed'", arrayOf(scope)).use { cursor ->
      while (cursor.moveToNext()) {
        val id = cursor.getString(0)
        if (id !in seenIds) stale.add(id)
      }
    }
    if (stale.isEmpty()) return
    db.beginTransactionNonExclusive()
    try {
      val stmt = db.compileStatement("DELETE FROM assets WHERE scope=? AND id=? AND status='failed'")
      try {
        for (id in stale) {
          stmt.clearBindings()
          stmt.bindString(1, scope)
          stmt.bindString(2, id)
          stmt.executeUpdateDelete()
        }
      } finally {
        stmt.close()
      }
      db.setTransactionSuccessful()
    } finally {
      db.endTransaction()
    }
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
      val code = request.responseCode
      if (code == 401 || code == 403) throw BackupException(FailureReason.AUTH, "Backup unauthorized ($code)")
      if (code == 409) throw BackupException(FailureReason.LIBRARY_CHANGED, "Backup library changed")
      if (code == 413) throw BackupException(FailureReason.TOO_LARGE, "Backup item too large")
      if (code != 200) throw BackupException(FailureReason.SERVER_REJECTED, "Backup rejected ($code)")
      val reply = runCatching { JSONObject(request.inputStream.bufferedReader().use { it.readText() }) }
        .getOrElse { throw BackupException(FailureReason.SERVER_REJECTED, "Invalid backup reply", it) }
      if (reply.optString("status") != "success") throw BackupException(FailureReason.SERVER_REJECTED, "Backup failed")
      return reply.optJSONObject("data") ?: throw BackupException(FailureReason.SERVER_REJECTED, "Missing backup data")
    } finally {
      synchronized(this) { if (connection === request) connection = null }
      request.disconnect()
    }
  }

  internal fun checkHashesRemote(config: Config, token: String, hashes: List<String>, check: () -> Unit): Set<String> {
    val payload = JSONObject().put("hashes", JSONArray(hashes)).put("backupLibraryId", config.backupLibraryId).toString().toByteArray()
    val data = post(config, token, "${config.serverUrl}/api/item/check-hashes", null, payload.size.toLong(), check) { it.write(payload) }
    if (data.optString("backupLibraryId") != config.backupLibraryId) {
      throw BackupException(FailureReason.LIBRARY_CHANGED, "Library changed")
    }
    val existing = data.optJSONArray("existing")
      ?: throw BackupException(FailureReason.SERVER_REJECTED, "Invalid check-hashes reply")
    return (0 until existing.length()).map { existing.getString(it) }.toSet()
  }

  private fun upload(config: Config, token: String, asset: Asset, digest: String, check: () -> Unit) {
    val context = SuzakuNativeModule.context
    val resolver = context.contentResolver
    val uri = assetUri(asset.id) ?: throw BackupException(FailureReason.READ_ERROR, "Invalid asset URI")
    resolver.query(uri, arrayOf(MediaStore.MediaColumns.BUCKET_ID), null, null, null).use {
      if (it == null || !it.moveToFirst() || it.getString(0) != asset.albumId) {
        throw BackupException(FailureReason.READ_ERROR, "Album changed")
      }
    }
    val streamUri = originalMediaUri(context, uri)
    val data = post(config, token, buildStreamUrl(config, asset.filename, asset.mimeType), digest, asset.sizeBytes, check) { out ->
      val stream = try {
        resolver.openInputStream(streamUri)
      } catch (error: Exception) {
        throw BackupException(FailureReason.READ_ERROR, "Asset unreadable", error)
      } ?: throw BackupException(FailureReason.READ_ERROR, "Asset unavailable")
      stream.use { input ->
        val buffer = ByteArray(256 * 1024)
        while (true) {
          val n = try {
            input.read(buffer)
          } catch (error: Exception) {
            throw BackupException(FailureReason.READ_ERROR, "Asset read failed", error)
          }
          if (n < 0) break
          check()
          out.write(buffer, 0, n)
        }
      }
    }
    if ((data.opt("id") as? String).isNullOrBlank()) {
      throw BackupException(FailureReason.SERVER_REJECTED, "Missing upload receipt")
    }
  }

  fun runPass(scope: String? = null, readToken: (String) -> String? = SecretStore::get, workerStopped: () -> Boolean = { false }): Boolean {
    if (!pass.tryLock()) return false
    try {
      val context = SuzakuNativeModule.context
      val (epoch, raw, expected) = synchronized(this) {
        val savedRaw = prefs.getString(KEY_CONFIG, null)
          // Background worker (scope == null) returns true when disabled so WorkManager does not retry.
          ?: return scope == null
        Triple(generation, savedRaw, prefs.getString(KEY_BINDING, null))
      }
      val config = parseConfig(raw) ?: return false
      if (!config.enabled || (scope != null && config.scope != scope)) return false
      if (currentPermissionStatus(context) !in setOf("authorized", "limited")) return scope == null
      val token = readToken("profile_token_${config.profileId}")
      if (token.isNullOrBlank() || expected != binding(raw, token)) {
        lastError = PassError(config.scope, FailureReason.AUTH, System.currentTimeMillis())
        return false
      }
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
      val confirmed = loadConfirmed(ledger, config.scope)
      val seenInPass = HashSet<String>()
      scanPages(config.albumIds, context, { asset ->
        current()
        !seenInPass.add(asset.id) || confirmed[asset.id] == (asset.modifiedAtMs to asset.sizeBytes)
      }) { page ->
        pending = page.size
        val batchWrites = ArrayList<LedgerRecord>(page.size)
        try {
          val hashed = page.mapNotNull { asset ->
            gate()
            if (asset.sizeBytes > ImportPayload.MAX_BYTES) {
              val now = System.currentTimeMillis()
              batchWrites.add(LedgerRecord(asset, "failed", FailureReason.TOO_LARGE, now))
              lastError = PassError(config.scope, FailureReason.TOO_LARGE, now)
              failed = true
              pending--
              return@mapNotNull null
            }
            val digest = try {
              val uri = assetUri(asset.id) ?: throw BackupException(FailureReason.READ_ERROR, "Invalid asset URI")
              val streamUri = originalMediaUri(context, uri)
              context.contentResolver.openInputStream(streamUri)?.use {
                ImportPayload.hashStream(it, ::current)
              } ?: throw BackupException(FailureReason.READ_ERROR, "Asset unavailable")
            } catch (error: Exception) {
              gate()
              val reason = if (error is BackupException) error.reason else FailureReason.READ_ERROR
              val now = System.currentTimeMillis()
              batchWrites.add(LedgerRecord(asset, "failed", reason, now))
              lastError = PassError(config.scope, reason, now)
              failed = true
              pending--
              return@mapNotNull null
            }
            asset to digest
          }
          if (hashed.isEmpty()) return@scanPages
          val existing = try {
            checkHashesRemote(config, token, hashed.map { it.second }, ::gate).toMutableSet()
          } catch (error: Exception) {
            gate()
            val reason = classifyError(error)
            val now = System.currentTimeMillis()
            lastError = PassError(config.scope, reason, now)
            hashed.forEach { batchWrites.add(LedgerRecord(it.first, "failed", reason, now)) }
            throw error
          }
          for ((asset, digest) in hashed) {
            gate()
            if (digest in existing) {
              batchWrites.add(LedgerRecord(asset, "skipped"))
              confirmed[asset.id] = asset.modifiedAtMs to asset.sizeBytes
            } else {
              try {
                upload(config, token, asset, digest, ::gate)
                existing.add(digest)
                batchWrites.add(LedgerRecord(asset, "backedUp"))
                confirmed[asset.id] = asset.modifiedAtMs to asset.sizeBytes
              } catch (error: Exception) {
                gate()
                val reason = classifyError(error)
                val now = System.currentTimeMillis()
                lastError = PassError(config.scope, reason, now)
                failed = true
                batchWrites.add(LedgerRecord(asset, "failed", reason, now))
              }
            }
            pending--
          }
        } finally {
          recordBatch(ledger, config.scope, batchWrites)
        }
      }
      current()
      pruneStaleFailures(ledger, config.scope, seenInPass)
      if (!failed && lastError?.scope == config.scope) lastError = null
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
