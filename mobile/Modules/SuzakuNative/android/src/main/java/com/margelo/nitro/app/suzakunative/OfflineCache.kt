package com.margelo.nitro.app.suzakunative

import android.net.Uri
import android.util.Base64
import java.io.File
import java.io.IOException

/**
 * Files under `filesDir/SuzakuCache/` (excluded from Android cloud backup & device transfer via
 * `data_extraction_rules.xml`, and safe from OS cache eviction so offline pins persist reliably).
 * Relative paths from JavaScript are validated (no absolute paths, `.`/`..` or empty segments,
 * backslashes or NUL) and the canonical result must stay inside the cache root.
 */
internal object OfflineCache {
  internal val legacyRoot: File
    get() = File(SuzakuNativeModule.context.cacheDir, "SuzakuCache")

  @Volatile
  private var migratedRootPath: String? = null
  private val migrationLock = Any()

  internal fun resetMigrationForTests() {
    synchronized(migrationLock) {
      migratedRootPath = null
    }
  }

  private fun migrateDirectory(sourceDir: File, destDir: File) {
    if (!destDir.isDirectory) destDir.mkdirs()
    val children = sourceDir.listFiles() ?: return
    for (child in children) {
      val dest = File(destDir, child.name)
      if (child.isDirectory) {
        migrateDirectory(child, dest)
        if (child.listFiles()?.isEmpty() == true) child.delete()
      } else if (child.isFile) {
        if (dest.exists()) {
          // Newer file already exists under filesDir; drop the stale legacy copy.
          child.delete()
        } else if (!child.renameTo(dest)) {
          val staging = File(destDir, ".${child.name}.${System.nanoTime()}.mig")
          try {
            child.copyTo(staging, overwrite = true)
            if (staging.renameTo(dest)) {
              child.delete()
            } else {
              staging.delete()
            }
          } catch (_: Throwable) {
            staging.delete()
          }
        }
      }
    }
    if (sourceDir.listFiles()?.isEmpty() == true) {
      sourceDir.delete()
    }
  }

  internal fun ensureLegacyMigrated(target: File = File(SuzakuNativeModule.context.filesDir, "SuzakuCache")) {
    val targetPath = target.path
    if (migratedRootPath == targetPath) return
    val legacy = legacyRoot
    if (!legacy.exists()) {
      migratedRootPath = targetPath
      return
    }
    synchronized(migrationLock) {
      if (migratedRootPath == targetPath) return
      if (!legacy.exists()) {
        migratedRootPath = targetPath
        return
      }
      runCatching { migrateDirectory(legacy, target) }
      if (!legacy.exists()) {
        migratedRootPath = targetPath
      }
    }
  }

  val root: File
    get() {
      val target = File(SuzakuNativeModule.context.filesDir, "SuzakuCache")
      ensureLegacyMigrated(target)
      return target
    }

  fun file(relPath: String): File {
    fun invalid(): Nothing = throw IllegalArgumentException("Invalid cache path \"$relPath\".")
    if (relPath.isEmpty() || relPath.startsWith("/") || relPath.contains('\\') || relPath.contains('\u0000')) invalid()
    val segments = relPath.split('/')
    if (segments.any { it.isEmpty() || it == "." || it == ".." }) invalid()
    // Originals awaiting upload must survive cache pressure: they live in app storage, not the cache.
    val base = (if (relPath.startsWith("uploads/") && relPath.endsWith(".transfer")) queue else root).canonicalFile
    val target = File(base, segments.joinToString(File.separator)).canonicalFile
    if (!target.path.startsWith(base.path + File.separator)) invalid()
    return target
  }

  /** Queued upload payloads (`uploads/<uuid>.transfer`) and their `.receipt`/`.stage`/`.chunk` siblings. */
  val queue: File
    get() = File(SuzakuNativeModule.context.filesDir, "SuzakuQueue")

  fun ensureParent(file: File) {
    val parent = file.parentFile ?: return
    if (!parent.isDirectory && !parent.mkdirs() && !parent.isDirectory) {
      throw IOException("Could not create ${parent.path}.")
    }
  }

  /** Moves [source] over [destination] (same directory: an atomic rename that replaces it). */
  fun replace(destination: File, source: File) {
    if (!source.renameTo(destination)) throw IOException("Could not move the file to ${destination.path}.")
  }

  fun write(relPath: String, base64Data: String): Boolean {
    val bytes = try {
      Base64.decode(base64Data, Base64.DEFAULT)
    } catch (error: IllegalArgumentException) {
      throw IllegalArgumentException("writeCacheFile: data is not valid base64.")
    }
    return write(relPath, bytes)
  }

  fun write(relPath: String, bytes: ByteArray): Boolean {
    val target = file(relPath)
    ensureParent(target)
    val staging = File(target.parentFile, ".${target.name}.${System.nanoTime()}.part")
    try {
      staging.writeBytes(bytes)
      replace(target, staging)
    } finally {
      staging.delete()
    }
    return true
  }

  fun read(relPath: String): String = Base64.encodeToString(readBytes(relPath), Base64.NO_WRAP)

  fun readBytes(relPath: String): ByteArray {
    val target = file(relPath)
    return if (target.isFile) target.readBytes() else ByteArray(0)
  }

  fun has(relPath: String): Boolean = file(relPath).isFile

  private fun isPdfPageSibling(name: String, primaryName: String): Boolean {
    val prefix = "$primaryName-pdf-p"
    if (!name.startsWith(prefix)) return false
    val suffix = name.substring(prefix.length)
    return suffix.isNotEmpty() && suffix.all { it in '0'..'9' }
  }

  private fun isPdfPageFileName(name: String): Boolean {
    val marker = name.lastIndexOf("-pdf-p")
    if (marker <= 0) return false
    val suffix = name.substring(marker + 6)
    return suffix.isNotEmpty() && suffix.all { it in '0'..'9' }
  }

  fun delete(relPath: String): Boolean {
    val target = file(relPath)
    if (relPath.endsWith(".transfer")) {
      Transfers.cancel(relPath)
      for (suffix in listOf("receipt", "stage", "chunk", "receipt.tmp", "stage.tmp")) File(target.path + "." + suffix).delete()
    }
    if (target.exists() && !target.delete() && target.exists()) throw IOException("Could not delete ${target.path}.")
    val parent = target.parentFile
    if (parent != null && parent.name == "thumbnail" && target.name.startsWith("item-") && !isPdfPageFileName(target.name)) {
      parent.listFiles()?.forEach { entry ->
        if (entry.isFile && isPdfPageSibling(entry.name, target.name)) {
          entry.delete()
        }
      }
    }
    return true
  }

  fun fileUri(relPath: String): String {
    val target = file(relPath)
    return if (target.isFile) Uri.fromFile(target).toString() else ""
  }

  /**
   * Queued upload payloads live in `uploads/`. They are user data, not cache: [clear] keeps them
   * and [sizeBytes] does not count them, so "Clear Disk Cache" always ends at 0 B.
   */
  const val UPLOADS_DIRECTORY = "uploads"

  fun sizeBytes(): Long {
    val current = root
    val activeBytes = current.walkTopDown()
      .onEnter { !(it.parentFile == current && it.name == UPLOADS_DIRECTORY) }
      .filter { it.isFile }.sumOf { it.length() }
    val legacy = legacyRoot
    val legacyBytes = if (legacy.exists()) {
      legacy.walkTopDown()
        .onEnter { !(it.parentFile == legacy && it.name == UPLOADS_DIRECTORY) }
        .filter { it.isFile }.sumOf { it.length() }
    } else 0L
    return activeBytes + legacyBytes
  }

  fun clear(): Boolean {
    root.listFiles()?.filter { it.name != UPLOADS_DIRECTORY }?.forEach { entry ->
      if (!entry.deleteRecursively()) throw IOException("Could not delete ${entry.path}.")
    }
    val legacy = legacyRoot
    if (legacy.exists()) {
      legacy.listFiles()?.filter { it.name != UPLOADS_DIRECTORY }?.forEach { entry ->
        if (!entry.deleteRecursively()) throw IOException("Could not delete ${entry.path}.")
      }
      if (legacy.listFiles()?.isEmpty() == true) legacy.delete()
    }
    return true
  }

  /** Returns [file] if it lies inside the cache root; local `file://` URLs may only point there. */
  fun requireInside(file: File): File {
    val base = root.canonicalFile.path + File.separator
    val canonical = file.canonicalFile
    require(canonical.path.startsWith(base)) { "Local files must be in the Suzaku cache." }
    return canonical
  }
}
