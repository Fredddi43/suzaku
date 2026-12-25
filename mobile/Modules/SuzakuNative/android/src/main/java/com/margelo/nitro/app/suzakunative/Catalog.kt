package com.margelo.nitro.app.suzakunative

import android.os.StatFs
import androidx.sqlite.SQLiteConnection
import androidx.sqlite.SQLiteException
import androidx.sqlite.execSQL
import androidx.sqlite.driver.bundled.BundledSQLiteDriver
import java.io.File
import java.security.MessageDigest
import org.json.JSONArray
import org.json.JSONObject

/**
 * The offline library, one SQLite database per library: item bodies, sync checkpoint and the
 * derived search index. The same plan the iOS
 * `Catalog` runs: JavaScript sends `[[sql, [[bind…], …]?], …]`, every statement runs once per
 * parameter row inside one transaction, and the first column of every result row comes back as
 * text. Rebuilds delete the database first and need 128 MiB free. The bundled SQLite brings
 * FTS5 (trigram) and JSON1 on every Android version Suzaku supports.
 */
internal object Catalog {
  private const val VERSION = 5
  private const val REBUILD_RESERVE = 128L * 1024 * 1024
  private const val VACUUM_MAX_BYTES = 64L * 1024 * 1024
  private const val VACUUM_EXTRA_MARGIN = 32L * 1024 * 1024
  private const val INCREMENTAL_VACUUM_THRESHOLD = 64L
  private const val INCREMENTAL_VACUUM_PAGES = 256

  private val lock = Any()
  private var connection: SQLiteConnection? = null
  private var opened = ""
  private var incrementalVacuum = false

  private val support: File get() = SuzakuNativeModule.context.filesDir
  private val root: File get() = File(support, "Search-v4")

  private fun close(optimize: Boolean = false) {
    if (optimize && opened.isNotEmpty()) {
      runCatching { connection?.execSQL("PRAGMA optimize") }
    }
    runCatching { connection?.close() }
    connection = null
    opened = ""
    incrementalVacuum = false
  }

  fun clear() = synchronized(lock) {
    close(optimize = false)
    root.deleteRecursively()
    removeObsolete()
  }

  fun size(): Long = synchronized(lock) {
    root.listFiles()?.filter { it.isFile }?.sumOf { it.length() } ?: 0L
  }

  private fun removeObsolete() {
    for (name in listOf("Search-v1", "Search-v2", "Search-v3")) File(support, name).deleteRecursively()
  }

  private fun remove(file: File) {
    close(optimize = false)
    for (suffix in listOf("", "-wal", "-shm")) File(file.path + suffix).delete()
  }

  private fun checkMarker(name: String) = File(root, "$name.check")

  private fun flagCheck(name: String) {
    runCatching { checkMarker(name).createNewFile() }
  }

  private fun first(db: SQLiteConnection, sql: String): String? =
    runCatching { db.prepare(sql).use { if (it.step()) it.getText(0) else null } }.getOrNull()

  private fun open(name: String, file: File) {
    close(optimize = true)
    removeObsolete()
    if (!root.isDirectory && !root.mkdirs()) throw IllegalStateException("Cannot open the offline index.")
    val marker = checkMarker(name)
    for (attempt in 0..1) {
      val db = try {
        BundledSQLiteDriver().open(file.path)
      } catch (error: SQLiteException) {
        throw IllegalStateException("Cannot open the offline index.")
      }
      connection = db
      runCatching { db.execSQL("PRAGMA busy_timeout=3000") }
      val stored = first(db, "PRAGMA user_version")
      // Set auto_vacuum=INCREMENTAL before journal_mode=WAL on a fresh file so page 1 records it
      // directly without requiring a full VACUUM.
      val configure = (if (stored == "0") "PRAGMA auto_vacuum=INCREMENTAL; " else "") +
        "PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-32768; PRAGMA analysis_limit=400" +
        if (stored == "0") "; PRAGMA user_version=$VERSION" else ""
      val usable = (stored == VERSION.toString() || stored == "0") &&
        (!marker.exists() || first(db, "PRAGMA quick_check(1)") == "ok") &&
        runCatching { configure.split("; ").forEach { statement -> db.prepare(statement).use { it.step() } } }.isSuccess
      if (usable) {
        var mode = first(db, "PRAGMA auto_vacuum")
        if (mode == "0") {
          val size = file.length()
          val needed = maxOf(size * 2 + VACUUM_EXTRA_MARGIN, REBUILD_RESERVE)
          if (size in 1..VACUUM_MAX_BYTES &&
              runCatching { StatFs(root.path).availableBytes }.getOrDefault(0L) >= needed) {
            runCatching {
              db.execSQL("PRAGMA auto_vacuum=INCREMENTAL")
              db.execSQL("VACUUM")
              db.execSQL("PRAGMA wal_checkpoint(PASSIVE)")
            }.onFailure {
              runCatching { db.execSQL("PRAGMA auto_vacuum=NONE") }
            }
            mode = first(db, "PRAGMA auto_vacuum")
          }
        }
        incrementalVacuum = (mode == "2")
        marker.delete()
        opened = name
        return
      }
      if (attempt == 0) remove(file) else {
        close(optimize = false)
        throw IllegalStateException("Offline index check failed.")
      }
    }
  }

  fun run(server: String, request: String, rebuild: Boolean): String = synchronized(lock) {
    val name = MessageDigest.getInstance("SHA-256").digest(server.toByteArray()).joinToString("") { "%02x".format(it) }
    if (!root.isDirectory) root.mkdirs()
    val file = File(root, "$name.db")
    // Only dropping an older catalog layout needs reserve space.
    // Normal sync, revision updates and deletes must continue on a nearly full phone.
    if (rebuild) remove(file)
    if (opened != name) open(name, file)
    if (rebuild && StatFs(root.path).availableBytes < REBUILD_RESERVE) {
      throw IllegalStateException("Free up space before rebuilding offline search.")
    }
    try {
      transact(request)
    } catch (error: Throwable) {
      val message = error.message.orEmpty().lowercase()
      when {
        "malformed" in message || "not a database" in message || "corrupt" in message -> remove(file)
        else -> {
          if ("disk i/o" in message) flagCheck(name)
          close(optimize = false)
        }
      }
      throw error
    }
  }

  private fun transact(request: String): String {
    val db = connection ?: throw IllegalStateException("Cannot open the offline index.")
    val plan = JSONArray(request)
    val changesBefore = if (incrementalVacuum) first(db, "SELECT total_changes()")?.toLongOrNull() ?: 0L else 0L
    db.execSQL("BEGIN")
    var committed = false
    try {
      val results = JSONArray()
      for (index in 0 until plan.length()) {
        val entry = plan.getJSONArray(index)
        val sql = entry.opt(0) as? String ?: throw IllegalStateException("Invalid index operation.")
        val rows = if (entry.length() > 1) entry.optJSONArray(1) ?: JSONArray() else JSONArray().put(JSONArray())
        db.prepare(sql).use { statement ->
          for (rowIndex in 0 until rows.length()) {
            val row = rows.getJSONArray(rowIndex)
            statement.reset()
            statement.clearBindings()
            for (position in 0 until row.length()) {
              when (val value = row.get(position)) {
                is Int -> statement.bindLong(position + 1, value.toLong())
                is Long -> statement.bindLong(position + 1, value)
                is Double -> if (value == Math.rint(value) && Math.abs(value) < 9.0e15) statement.bindLong(position + 1, value.toLong()) else statement.bindDouble(position + 1, value)
                is Float -> statement.bindDouble(position + 1, value.toDouble())
                is Boolean -> statement.bindLong(position + 1, if (value) 1 else 0)
                is String -> statement.bindText(position + 1, value)
                JSONObject.NULL -> statement.bindNull(position + 1)
                else -> throw IllegalStateException("Invalid index value.")
              }
            }
            while (statement.step()) {
              if (!statement.isNull(0)) results.put(statement.getText(0))
            }
          }
        }
      }
      db.execSQL("COMMIT")
      committed = true
      if (incrementalVacuum) {
        val changesAfter = first(db, "SELECT total_changes()")?.toLongOrNull() ?: changesBefore
        if (changesAfter != changesBefore) {
          val free = first(db, "PRAGMA freelist_count")?.toLongOrNull() ?: 0L
          if (free >= INCREMENTAL_VACUUM_THRESHOLD) {
            // `PRAGMA incremental_vacuum(N)` yields one row per reclaimed page; step until DONE.
            runCatching {
              db.prepare("PRAGMA incremental_vacuum($INCREMENTAL_VACUUM_PAGES)").use { stmt ->
                while (stmt.step()) {}
              }
            }
          }
        }
      }
      return results.toString()
    } finally {
      if (!committed) runCatching { db.execSQL("ROLLBACK") }
    }
  }
}
