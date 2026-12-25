package com.margelo.nitro.app.suzakunative

import android.content.Context
import android.net.Uri
import android.os.Build
import java.io.File
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.util.Locale
import java.util.UUID
import org.json.JSONObject

/**
 * Persistent per-install device identity shared by native Android HTTP loaders and JavaScript `fetch`.
 * Header names and limits match `crates/phoenixd/src/http.rs` and `crates/phoenixd/src/server.rs`
 * (`X-Suzaku-Device-Id` <= 128 chars, `X-Suzaku-Device-Name` <= 64 chars, printable ASCII).
 */
internal object DeviceIdentity {
  const val HEADER_DEVICE_ID = "X-Suzaku-Device-Id"
  const val HEADER_DEVICE_NAME = "X-Suzaku-Device-Name"
  private const val PREFS_NAME = "suzaku_device_identity"
  private const val KEY_DEVICE_ID = "device_id"
  private const val MAX_ID_LENGTH = 128
  private const val MAX_NAME_LENGTH = 64

  private val lock = Any()
  private var cachedId: String? = null
  private var cachedName: String? = null

  fun sanitizeHeaderValue(raw: String?, maxLength: Int): String {
    if (raw.isNullOrEmpty() || maxLength <= 0) return ""
    val normalized = raw
      .replace('\u2018', '\'')
      .replace('\u2019', '\'')
      .replace('\u2032', '\'')
      .replace('\u201C', '"')
      .replace('\u201D', '"')
      .replace('\u2033', '"')
      .replace('\u2013', '-')
      .replace('\u2014', '-')
      .replace('\u00A0', ' ')
    val out = StringBuilder(minOf(normalized.length, maxLength))
    var prevSpace = false
    for (ch in normalized) {
      val code = ch.code
      if (code in 0x20..0x7E) {
        if (code == 0x20) {
          if (out.isNotEmpty() && !prevSpace) {
            out.append(' ')
            prevSpace = true
          }
        } else {
          out.append(ch)
          prevSpace = false
        }
      } else if (code == 0x09 || code == 0x0A || code == 0x0D) {
        if (out.isNotEmpty() && !prevSpace) {
          out.append(' ')
          prevSpace = true
        }
      }
    }
    val trimmed = out.toString().trim()
    return if (trimmed.length <= maxLength) trimmed else trimmed.substring(0, maxLength).trim()
  }

  fun buildDeviceName(manufacturer: String?, model: String?): String {
    val cleanMfg = sanitizeHeaderValue(manufacturer, MAX_NAME_LENGTH)
    val cleanModel = sanitizeHeaderValue(model, MAX_NAME_LENGTH)
    val combined = when {
      cleanModel.isNotEmpty() && cleanMfg.isNotEmpty() &&
        cleanModel.startsWith(cleanMfg, ignoreCase = true) -> cleanModel
      cleanModel.isNotEmpty() && cleanMfg.isNotEmpty() -> {
        val titledMfg = if (cleanMfg == cleanMfg.lowercase(Locale.US)) {
          cleanMfg.replaceFirstChar { it.titlecase(Locale.US) }
        } else {
          cleanMfg
        }
        "$titledMfg $cleanModel"
      }
      cleanModel.isNotEmpty() -> cleanModel
      cleanMfg.isNotEmpty() -> cleanMfg
      else -> "Android Device"
    }
    return sanitizeHeaderValue(combined, MAX_NAME_LENGTH).ifEmpty { "Android Device" }
  }

  fun current(): Pair<String, String> = synchronized(lock) {
    val prefs = runCatching {
      SuzakuNativeModule.context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
    }.getOrNull()

    var id = cachedId
    if (id.isNullOrEmpty()) {
      val stored = sanitizeHeaderValue(prefs?.getString(KEY_DEVICE_ID, null), MAX_ID_LENGTH)
      id = stored.ifEmpty { UUID.randomUUID().toString().lowercase(Locale.US) }
      cachedId = id
    }
    if (prefs != null && prefs.getString(KEY_DEVICE_ID, null) != id) {
      prefs.edit().putString(KEY_DEVICE_ID, id).apply()
    }

    val name = cachedName?.takeIf { it.isNotEmpty() }
      ?: buildDeviceName(Build.MANUFACTURER, Build.MODEL).also { cachedName = it }
    id to name
  }

  fun json(): String {
    val (id, name) = current()
    return JSONObject().put("id", id).put("name", name).put("resolved", true).toString()
  }

  internal fun resetForTests() = synchronized(lock) {
    cachedId = null
    cachedName = null
  }
}

/** Native streaming downloads: bytes go from the connection straight to disk, never through JavaScript. */
internal object Downloader {
  /** A local file for the share sheet or the gallery; [cleanup] removes it when temporary. */
  class LocalFile(val file: File, private val temporaryDirectory: File?) {
    fun cleanup() {
      temporaryDirectory?.deleteRecursively()
    }
  }

  val shareRoot: File
    get() = File(SuzakuNativeModule.context.cacheDir, "SuzakuShare")

  private fun parse(url: String): Uri {
    val uri = Uri.parse(url)
    val scheme = uri.scheme?.lowercase()
    require(scheme == "http" || scheme == "https" || scheme == "file") { "Invalid URL \"$url\"." }
    return uri
  }

  fun headers(bearerToken: String): Map<String, String> {
    val trimmed = bearerToken.trim()
    if (trimmed.isEmpty()) return emptyMap()
    val (id, name) = DeviceIdentity.current()
    return buildMap {
      put("Authorization", "Bearer $trimmed")
      if (id.isNotEmpty()) put(DeviceIdentity.HEADER_DEVICE_ID, id)
      if (name.isNotEmpty()) put(DeviceIdentity.HEADER_DEVICE_NAME, name)
    }
  }

  /**
   * Downloads [url] to [destination] (replacing it) and returns the number of bytes written.
   * Throws on a non-2xx status; never leaves a partial file at [destination].
   */
  fun download(url: String, bearerToken: String, destination: File): Long {
    val uri = parse(url)
    OfflineCache.ensureParent(destination)
    val staging = File(destination.parentFile, ".${destination.name}.${System.nanoTime()}.part")
    try {
      if (uri.scheme.equals("file", ignoreCase = true)) {
        val source = OfflineCache.requireInside(File(checkNotNull(uri.path) { "Invalid URL \"$url\"." }))
        if (!source.isFile) throw IOException("File not found: ${source.path}.")
        source.copyTo(staging, overwrite = true)
      } else {
        val connection = URL(url).openConnection() as HttpURLConnection
        try {
          connection.connectTimeout = 15_000
          connection.readTimeout = 60_000
          connection.instanceFollowRedirects = true
          for ((name, value) in headers(bearerToken)) connection.setRequestProperty(name, value)
          val status = connection.responseCode
          if (status !in 200..299) throw IOException("Download failed: HTTP $status for ${uri.path}.")
          connection.inputStream.use { input -> staging.outputStream().use { output -> input.copyTo(output, 256 * 1024) } }
        } finally {
          connection.disconnect()
        }
      }
      OfflineCache.replace(destination, staging)
    } finally {
      staging.delete()
    }
    return destination.length()
  }

  /**
   * Returns a local file for [url]. A `file://` URL must point into the offline cache; with an
   * extension it is used as is, otherwise it is copied (and every remote URL downloaded) into
   * a fresh directory under `cacheDir/SuzakuShare/` as [filename] (so the FileProvider can
   * share it and the type can be inferred from the name).
   */
  fun localFile(url: String, bearerToken: String, filename: String): LocalFile {
    val uri = parse(url)
    if (uri.scheme.equals("file", ignoreCase = true)) {
      val source = OfflineCache.requireInside(File(checkNotNull(uri.path) { "Invalid URL \"$url\"." }))
      if (!source.isFile) throw IOException("File not found: ${source.path}.")
      if (source.extension.isNotEmpty()) return LocalFile(source, null)
    }
    val directory = File(shareRoot, UUID.randomUUID().toString())
    if (!directory.mkdirs()) throw IOException("Could not create ${directory.path}.")
    val name = sanitizedFilename(filename, uri.lastPathSegment ?: "")
    try {
      download(url, bearerToken, File(directory, name))
    } catch (error: Throwable) {
      directory.deleteRecursively()
      throw error
    }
    return LocalFile(File(directory, name), directory)
  }

  /**
   * Removes share copies older than ten minutes. The receiving app may read a shared file
   * after we return, and a save in flight still uses its own fresh copy.
   */
  fun pruneShareDirectory() {
    val cutoff = System.currentTimeMillis() - 10 * 60 * 1000
    shareRoot.listFiles()?.forEach { entry ->
      if (entry.lastModified() < cutoff) entry.deleteRecursively()
    }
  }

  /** A single safe file name: no separators, no leading dots, at most 200 characters. */
  fun sanitizedFilename(filename: String, fallback: String): String {
    fun clean(value: String): String =
      value.replace('/', '_').replace('\\', '_').replace("\u0000", "").trim().trimStart('.').takeLast(200)
    return clean(filename).ifEmpty { clean(fallback) }.ifEmpty { "file" }
  }
}
