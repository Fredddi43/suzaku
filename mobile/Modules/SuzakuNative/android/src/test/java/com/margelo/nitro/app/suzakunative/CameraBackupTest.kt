package com.margelo.nitro.app.suzakunative

import android.content.Context
import android.content.ContentProvider
import android.content.ContentValues
import android.database.MatrixCursor
import android.database.sqlite.SQLiteDatabase
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.Uri
import android.provider.MediaStore
import java.io.File
import org.robolectric.Robolectric
import org.robolectric.Shadows.shadowOf
import org.robolectric.shadows.ShadowNetworkCapabilities
import org.json.JSONObject
import org.junit.Assert.assertFalse
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.asExecutor
import androidx.work.Configuration
import androidx.work.WorkManager
import androidx.work.testing.SynchronousExecutor
import androidx.work.testing.WorkManagerTestInitHelper
import java.io.ByteArrayInputStream
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class CameraBackupTest {
  private lateinit var context: Context

  @Before
  fun setUp() {
    context = RuntimeEnvironment.getApplication()
    SuzakuNativeModule.initialize(context)
    val config = Configuration.Builder()
      .setExecutor(SynchronousExecutor())
      .setTaskExecutor(Dispatchers.IO.asExecutor())
      .build()
    WorkManagerTestInitHelper.initializeTestWorkManager(context, config)
  }

  @Test
  fun hashStreamMatchesKnownBlake3Vector() {
    // Official BLAKE3 hash of empty input ""
    val emptyHash = ImportPayload.hashStream(ByteArrayInputStream(ByteArray(0)))
    assertEquals("af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262", emptyHash)
  }

  @Test
  fun parseConfigAndBuildStreamUrlIncludeFolderAndTags() {
    val raw = """
      {
        "enabled": true,
        "albumIds": ["123", "456"],
        "wifiOnly": true,
        "chargingOnly": true,
        "serverUrl": "http://192.168.1.5:47120/",
        "folderId": "folder-1",
        "tags": ["camera-backup", "phone"]
      }
    """.trimIndent()
    val config = CameraBackup.parseConfig(raw)
    assertNotNull(config)
    assertEquals(true, config!!.enabled)
    assertEquals(setOf("123", "456"), config.albumIds)
    assertEquals("http://192.168.1.5:47120", config.serverUrl)
    val url = CameraBackup.buildStreamUrl(config, "IMG_0001.jpg", "image/jpeg")
    assertTrue(url.contains("filename=IMG_0001.jpg"))
    assertTrue(url.contains("folderId=folder-1"))
    assertTrue(url.contains("tags=camera-backup%2Cphone"))
  }

  private val library = "a".repeat(64)
  private fun config(url: String) = """
    {"enabled":true,"albumIds":["123"],"profileId":"profile-12345678","scope":"original",
     "backupLibraryId":"$library","serverUrl":"$url","folderId":null,"tags":[]}
  """.trimIndent()

  @Test fun configureSchedulesAndRevokesJobsWithoutPersistingTheBearer() {
    val manager = WorkManager.getInstance(context)
    val raw = config("https://example.test")
    assertTrue(CameraBackup.configure(raw, "fixture-only"))
    val names = listOf(CameraBackup.TRIGGER_WORK_NAME, CameraBackup.PERIODIC_WORK_NAME)
    for (name in names) assertTrue(manager.getWorkInfosForUniqueWork(name).get().any { !it.state.isFinished })
    assertFalse(context.getSharedPreferences("suzaku_camera_backup", 0).all.toString().contains("fixture-only"))
    assertFalse(CameraBackup.runPass("different") { false })
    assertTrue(CameraBackup.configure("", ""))
    for (name in names) assertTrue(manager.getWorkInfosForUniqueWork(name).get().all { it.state.isFinished })
    assertFalse(CameraBackup.configure(raw, ""))
  }

  class Media : ContentProvider() {
    var images = 1
    var videos = 0
    var itemSize = 3L
    var itemName = "sample.jpg"
    override fun onCreate() = true
    override fun query(uri: Uri, projection: Array<out String>?, selection: String?, args: Array<out String>?, order: String?): MatrixCursor {
      val columns = requireNotNull(projection)
      return MatrixCursor(columns).also { cursor ->
        if (columns.size == 1) cursor.addRow(arrayOf("123"))
        else repeat(if ("video" in uri.path.orEmpty()) videos else images) {
          cursor.addRow(arrayOf<Any>(it.toLong(), "123", itemName, "image/jpeg", itemSize, 55L, 55L))
        }
      }
    }
    override fun delete(uri: Uri, selection: String?, args: Array<out String>?) = 0
    override fun insert(uri: Uri, values: ContentValues?) = null
    override fun update(uri: Uri, values: ContentValues?, selection: String?, args: Array<out String>?) = 0
    override fun getType(uri: Uri) = "image/jpeg"
  }

  @Test fun verifiedPhotosDoNotStarveOlderPhotosOrVideosAndBatchUpTo256Within1GiBCap() {
    val provider = Robolectric.setupContentProvider(Media::class.java, MediaStore.AUTHORITY)
    provider.images = 600
    provider.videos = 130
    // 3 MiB per photo (~660 MiB for 220 items) exceeds the old 64 MiB cap while staying under 1 GiB.
    provider.itemSize = 3L * 1024 * 1024
    val ids = mutableListOf<String>()
    val pageSizes = mutableListOf<Int>()
    CameraBackup.scanPages(setOf("123"), context, { !it.isVideo && it.id.substringAfter(':').toInt() < 510 }) {
      assertTrue(it.size <= CameraBackup.PAGE_SIZE)
      pageSizes.add(it.size)
      ids.addAll(it.map { a -> a.id })
    }
    assertEquals(220, ids.size)
    assertEquals(listOf(220), pageSizes)
    assertTrue("image:599" in ids)
    assertTrue("video:129" in ids)

    // 300 normal photos (3 MiB each) still flush as [256, 44] matching MAX_CHECK_HASHES_BATCH = 256.
    provider.images = 300
    provider.videos = 0
    pageSizes.clear()
    CameraBackup.scanPages(setOf("123"), context, { false }) { pageSizes.add(it.size) }
    assertEquals(listOf(256, 44), pageSizes)

    // Large videos (600 MiB each) flush at ~1 GiB (every 2 items) so WorkManager makes durable progress.
    provider.images = 0
    provider.videos = 5
    provider.itemSize = 600L * 1024 * 1024
    pageSizes.clear()
    CameraBackup.scanPages(setOf("123"), context, { false }) { pageSizes.add(it.size) }
    assertEquals(listOf(2, 2, 1), pageSizes)
  }

  @Test fun ledgerUsesWalModeCoveringIndexMigratesLegacySchemaAndPersistsDiagnostics() {
    val dbFile = File(context.noBackupFilesDir, "test-camera-backup-upgrade-${System.nanoTime()}.sqlite")
    // Create a legacy v1 table without error_code/label/failed_at columns.
    SQLiteDatabase.openOrCreateDatabase(dbFile, null).use { legacy ->
      legacy.execSQL("CREATE TABLE assets(scope TEXT, id TEXT, modified INTEGER, size INTEGER, status TEXT, PRIMARY KEY(scope,id))")
      legacy.execSQL("INSERT INTO assets VALUES('s1','image:1',1000,42,'backedUp')")
      legacy.execSQL("INSERT INTO assets VALUES('s1','image:2',2000,84,'skipped')")
    }

    val upgraded = CameraBackup.openLedger(dbFile)
    try {
      val mode = upgraded.rawQuery("PRAGMA journal_mode", null).use {
        assertTrue(it.moveToFirst())
        it.getString(0).lowercase()
      }
      assertEquals("wal", mode)

      val plan = buildString {
        upgraded.rawQuery("EXPLAIN QUERY PLAN SELECT status, count(*) FROM assets WHERE scope=? GROUP BY status", arrayOf("s1")).use {
          while (it.moveToNext()) appendLine(it.getString(it.columnCount - 1))
        }
      }
      assertTrue("Expected idx_assets_scope_status in plan: $plan", plan.contains("idx_assets_scope_status"))
      assertFalse("Unexpected temp B-tree in plan: $plan", plan.contains("USE TEMP B-TREE FOR GROUP BY", ignoreCase = true))

      val confirmed = CameraBackup.loadConfirmed(upgraded, "s1")
      assertEquals(2, confirmed.size)
      assertEquals(1000L to 42L, confirmed["image:1"])
      assertEquals(2000L to 84L, confirmed["image:2"])

      // Commit a batch of failures and confirmed updates in one WAL transaction.
      val big = CameraBackup.Asset("video:9", "123", "/DCIM/Camera/huge.mp4", "video/mp4", ImportPayload.MAX_BYTES + 1, 3000L, true)
      val badNet = CameraBackup.Asset("image:10", "123", "IMG_0010.JPG", "image/jpeg", 1024L, 4000L, false)
      CameraBackup.recordBatch(upgraded, "s1", listOf(
        CameraBackup.LedgerRecord(big, "failed", CameraBackup.FailureReason.TOO_LARGE, 1700000000001L),
        CameraBackup.LedgerRecord(badNet, "failed", CameraBackup.FailureReason.NETWORK, 1700000000002L),
      ))
    } finally {
      upgraded.close()
    }

    // Reopen fresh to verify failure causes survive process restart without storing paths.
    CameraBackup.openLedger(dbFile).use { reopened ->
      val status = CameraBackup.statusFromLedger(reopened, "s1", isRunning = false, pendingCount = 0, pausedReason = null)
      assertEquals(1, status.getInt("backedUp"))
      assertEquals(1, status.getInt("skipped"))
      assertEquals(2, status.getInt("failed"))
      val reasons = status.getJSONObject("failureReasons")
      assertEquals(1, reasons.getInt(CameraBackup.FailureReason.TOO_LARGE))
      assertEquals(1, reasons.getInt(CameraBackup.FailureReason.NETWORK))
      val recent = status.getJSONArray("recentFailures")
      assertEquals(2, recent.length())
      assertEquals("IMG_0010.JPG", recent.getJSONObject(0).getString("label"))
      assertEquals("huge.mp4", recent.getJSONObject(1).getString("label"))
      assertFalse(recent.toString().contains("/DCIM/"))
      val lastError = status.getJSONObject("lastError")
      assertEquals(CameraBackup.FailureReason.NETWORK, lastError.getString("reason"))
      assertEquals(1700000000002L, lastError.getLong("at"))
    }
    dbFile.delete()
    File(dbFile.path + "-wal").delete()
    File(dbFile.path + "-shm").delete()
  }

  @Test fun failedAndPartialUploadsRecordCategorizedReasonsAndRetryUntilReceipt() {
    val provider = Robolectric.setupContentProvider(Media::class.java, MediaStore.AUTHORITY)
    provider.itemName = "vacation/IMG_0001.jpg"
    shadowOf(RuntimeEnvironment.getApplication()).grantPermissions(android.Manifest.permission.READ_MEDIA_IMAGES)
    val uri = CameraBackup.assetUri("image:0")!!
    shadowOf(context.contentResolver).registerInputStreamSupplier(uri) { "abc".byteInputStream() }
    MockWebServer().use { server ->
      val base = server.url("").toString().trimEnd('/')
      assertTrue(CameraBackup.configure(config(base), "fixture"))
      fun run() = CameraBackup.runPass("original", { key ->
        assertEquals("profile_token_profile-12345678", key)
        "fixture"
      })
      assertFalse(CameraBackup.runPass("original", { "changed" }))
      assertEquals(0, server.requestCount)
      assertEquals(CameraBackup.FailureReason.AUTH, JSONObject(CameraBackup.status("original")).getJSONObject("lastError").getString("reason"))

      val check = """{"status":"success","data":{"backupLibraryId":"$library","existing":[]}}"""
      server.enqueue(MockResponse().setBody(check.replace(library, "different")))
      assertFalse(run())
      assertEquals(1, server.requestCount)
      assertEquals(
        CameraBackup.FailureReason.LIBRARY_CHANGED,
        JSONObject(CameraBackup.status("original")).getJSONObject("failureReasons").keys().next(),
      )

      // 401 -> auth, 307/202/missing-id -> server_rejected.
      val expectations = listOf(
        MockResponse().setResponseCode(401) to CameraBackup.FailureReason.AUTH,
        MockResponse().setResponseCode(307).setHeader("Location", "$base/elsewhere") to CameraBackup.FailureReason.SERVER_REJECTED,
        MockResponse().setResponseCode(202).setBody("""{"status":"success","data":{"offset":3}}""") to CameraBackup.FailureReason.SERVER_REJECTED,
        MockResponse().setBody("""{"status":"success","data":{}}""") to CameraBackup.FailureReason.SERVER_REJECTED,
      )
      for ((reply, expectedReason) in expectations) {
        server.enqueue(MockResponse().setBody(check))
        server.enqueue(reply)
        assertFalse(run())
        val status = JSONObject(CameraBackup.status("original"))
        assertEquals(1, status.getInt("failed"))
        assertEquals(1, status.getJSONObject("failureReasons").getInt(expectedReason))
        assertEquals("IMG_0001.jpg", status.getJSONArray("recentFailures").getJSONObject(0).getString("label"))
        assertEquals(expectedReason, status.getJSONObject("lastError").getString("reason"))
      }

      server.enqueue(MockResponse().setBody(check))
      server.enqueue(MockResponse().setBody("""{"status":"success","data":{"id":"123"}}"""))
      assertTrue(run())
      val finalStatus = JSONObject(CameraBackup.status("original"))
      assertEquals(1, finalStatus.getInt("backedUp"))
      assertFalse(finalStatus.has("failureReasons"))
      assertFalse(finalStatus.has("recentFailures"))
      assertFalse(finalStatus.has("lastError"))
      assertTrue(run())
      assertEquals(11, server.requestCount)
      repeat(11) {
        val request = server.takeRequest()
        assertEquals("Bearer fixture", request.getHeader("Authorization"))
        assertEquals(library, request.getHeader("X-Suzaku-Backup-Library"))
        if ("upload" in request.path.orEmpty()) {
          assertFalse("folderId" in request.path.orEmpty())
          assertEquals("abc", request.body.readUtf8())
        }
      }
    }
  }

  @Test fun permissionStatusPersistsDeniedStateAcrossChecksUntilGranted() {
    CameraBackup.markPermissionRequested(context, false)
    assertEquals("not_determined", CameraBackup.currentPermissionStatus(context))
    CameraBackup.markPermissionRequested(context, true)
    assertEquals("denied", CameraBackup.currentPermissionStatus(context))
    shadowOf(RuntimeEnvironment.getApplication()).grantPermissions(
      android.Manifest.permission.READ_MEDIA_IMAGES,
      android.Manifest.permission.READ_MEDIA_VIDEO,
    )
    assertEquals("authorized", CameraBackup.currentPermissionStatus(context))
  }

  @Test fun missingPermissionOrConfigReturnsTrueForWorkerAndFalseForManualPass() {
    assertTrue(CameraBackup.configure("", ""))
    // Unconfigured: background worker (scope=null) returns true (no retry); manual pass returns false.
    assertTrue(CameraBackup.runPass(scope = null))
    assertFalse(CameraBackup.runPass(scope = "manual-scope"))

    // Configured without granted Photos permission: same split.
    val raw = config("https://example.test").replace("original", "no-perm-scope")
    assertTrue(CameraBackup.configure(raw, "fixture"))
    CameraBackup.markPermissionRequested(context, true)
    assertEquals("denied", CameraBackup.currentPermissionStatus(context))
    assertTrue(CameraBackup.runPass(scope = null, readToken = { "fixture" }))
    assertFalse(CameraBackup.runPass(scope = "no-perm-scope", readToken = { "fixture" }))
  }

  @Test fun staleFailedRowsPruneAfterFullUncancelledScanButNotAfterAbortedScan() {
    val provider = Robolectric.setupContentProvider(Media::class.java, MediaStore.AUTHORITY)
    provider.images = 2
    provider.videos = 0
    shadowOf(RuntimeEnvironment.getApplication()).grantPermissions(android.Manifest.permission.READ_MEDIA_IMAGES)
    shadowOf(context.contentResolver).registerInputStreamSupplier(CameraBackup.assetUri("image:0")!!) { "aaa".byteInputStream() }
    shadowOf(context.contentResolver).registerInputStreamSupplier(CameraBackup.assetUri("image:1")!!) { "bbb".byteInputStream() }

    MockWebServer().use { server ->
      val base = server.url("").toString().trimEnd('/')
      val raw = config(base).replace("original", "prune-scope")
      assertTrue(CameraBackup.configure(raw, "fixture"))
      val check = """{"status":"success","data":{"backupLibraryId":"$library","existing":[]}}"""

      // Fail both image:0 and image:1 so both are recorded as failed.
      server.enqueue(MockResponse().setBody(check))
      server.enqueue(MockResponse().setResponseCode(500))
      server.enqueue(MockResponse().setResponseCode(500))
      assertFalse(CameraBackup.runPass("prune-scope", { "fixture" }))
      assertEquals(2, JSONObject(CameraBackup.status("prune-scope")).getInt("failed"))

      // Simulate image:1 being deleted from the device (only image:0 remains).
      provider.images = 1

      // First run aborts early (workerStopped=true) -> stale image:1 must NOT be pruned.
      assertFalse(CameraBackup.runPass("prune-scope", { "fixture" }, workerStopped = { true }))
      assertEquals(2, JSONObject(CameraBackup.status("prune-scope")).getInt("failed"))

      // Full uncancelled scan succeeds for image:0 -> stale image:1 is pruned and failed drops to 0.
      server.enqueue(MockResponse().setBody(check))
      server.enqueue(MockResponse().setBody("""{"status":"success","data":{"id":"rec-0"}}"""))
      assertTrue(CameraBackup.runPass("prune-scope", { "fixture" }))
      val status = JSONObject(CameraBackup.status("prune-scope"))
      assertEquals(1, status.getInt("backedUp"))
      assertEquals(0, status.optInt("failed", 0))
      assertFalse(status.has("recentFailures"))
    }
  }

  @Test fun mediaReadFailureDuringUploadClassifiesAsReadErrorNotNetwork() {
    val provider = Robolectric.setupContentProvider(Media::class.java, MediaStore.AUTHORITY)
    provider.images = 1
    provider.videos = 0
    shadowOf(RuntimeEnvironment.getApplication()).grantPermissions(android.Manifest.permission.READ_MEDIA_IMAGES)
    val uri = CameraBackup.assetUri("image:0")!!
    var opens = 0
    shadowOf(context.contentResolver).registerInputStreamSupplier(uri) {
      opens += 1
      if (opens == 1) {
        // First open succeeds for hashing.
        "abc".byteInputStream()
      } else {
        // Second open fails mid-read during upload.
        object : java.io.InputStream() {
          override fun read(): Int = throw java.io.IOException("MediaStore read failure")
          override fun read(b: ByteArray, off: Int, len: Int): Int = throw java.io.IOException("MediaStore read failure")
        }
      }
    }
    MockWebServer().use { server ->
      val base = server.url("").toString().trimEnd('/')
      val raw = config(base).replace("original", "read-err-scope")
      assertTrue(CameraBackup.configure(raw, "fixture"))
      val check = """{"status":"success","data":{"backupLibraryId":"$library","existing":[]}}"""
      server.enqueue(MockResponse().setBody(check))
      assertFalse(CameraBackup.runPass("read-err-scope", { "fixture" }))
      val status = JSONObject(CameraBackup.status("read-err-scope"))
      assertEquals(1, status.getInt("failed"))
      assertEquals(1, status.getJSONObject("failureReasons").getInt(CameraBackup.FailureReason.READ_ERROR))
      assertEquals(CameraBackup.FailureReason.READ_ERROR, status.getJSONObject("lastError").getString("reason"))
    }
  }

  @Test fun backupWifiPolicyIsIndependentOfGlobalTransferPolicy() {
    val manager = context.getSystemService(ConnectivityManager::class.java)!!
    val capabilities = ShadowNetworkCapabilities.newInstance()
    shadowOf(capabilities).addTransportType(NetworkCapabilities.TRANSPORT_CELLULAR)
    shadowOf(manager).setNetworkCapabilities(manager.activeNetwork!!, capabilities)
    val previous = TransferPolicy.selected
    try {
      TransferPolicy.wifiOnly = true
      assertFalse(TransferPolicy.waitingForBackupWifi(false))
      TransferPolicy.wifiOnly = false
      assertTrue(TransferPolicy.waitingForBackupWifi(true))
    } finally {
      TransferPolicy.selected = previous
    }
  }

  @Test fun disableDuringCheckPreventsPhotoUploadAndVerifiedHashNeedsNoUpload() {
    Robolectric.setupContentProvider(Media::class.java, MediaStore.AUTHORITY)
    shadowOf(RuntimeEnvironment.getApplication()).grantPermissions(android.Manifest.permission.READ_MEDIA_IMAGES)
    shadowOf(context.contentResolver).registerInputStreamSupplier(CameraBackup.assetUri("image:0")!!) { "abc".byteInputStream() }
    MockWebServer().use { server ->
      val raw = config(server.url("").toString().trimEnd('/')).replace("original", "cancelled")
      assertTrue(CameraBackup.configure(raw, "fixture"))
      val digest = ImportPayload.hashStream("abc".byteInputStream())
      val checked = """{"status":"success","data":{"backupLibraryId":"$library","existing":["$digest"]}}"""
      server.enqueue(MockResponse().setBody(checked.replace(digest, "")).setBodyDelay(1, java.util.concurrent.TimeUnit.SECONDS))
      val pass = java.util.concurrent.CompletableFuture.supplyAsync { CameraBackup.runPass("cancelled", { "fixture" }) }
      assertNotNull(server.takeRequest(5, java.util.concurrent.TimeUnit.SECONDS))
      assertTrue(CameraBackup.configure("", ""))
      assertFalse(pass.get(5, java.util.concurrent.TimeUnit.SECONDS))
      assertTrue(CameraBackup.configure(raw, "fixture"))
      server.enqueue(MockResponse().setBody(checked))
      assertTrue(CameraBackup.runPass("cancelled", { "fixture" }))
      assertEquals(1, JSONObject(CameraBackup.status("cancelled")).getInt("skipped"))
      assertEquals(2, server.requestCount)
    }
  }
}
