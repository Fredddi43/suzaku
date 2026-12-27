package com.margelo.nitro.app.suzakunative

import android.content.Context
import android.content.ContentProvider
import android.content.ContentValues
import android.database.MatrixCursor
import android.net.Uri
import android.provider.MediaStore
import org.robolectric.Robolectric
import org.robolectric.Shadows.shadowOf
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
    override fun onCreate() = true
    override fun query(uri: Uri, projection: Array<out String>?, selection: String?, args: Array<out String>?, order: String?): MatrixCursor {
      val columns = requireNotNull(projection)
      return MatrixCursor(columns).also { cursor ->
        if (columns.size == 1) cursor.addRow(arrayOf("123"))
        else repeat(if ("video" in uri.path.orEmpty()) videos else images) {
          cursor.addRow(arrayOf<Any>(it.toLong(), "123", "sample.jpg", "image/jpeg", 3L, 55L, 55L))
        }
      }
    }
    override fun delete(uri: Uri, selection: String?, args: Array<out String>?) = 0
    override fun insert(uri: Uri, values: ContentValues?) = null
    override fun update(uri: Uri, values: ContentValues?, selection: String?, args: Array<out String>?) = 0
    override fun getType(uri: Uri) = "image/jpeg"
  }

  @Test fun verifiedPhotosDoNotStarveOlderPhotosOrVideos() {
    val provider = Robolectric.setupContentProvider(Media::class.java, MediaStore.AUTHORITY)
    provider.images = 600
    provider.videos = 130
    val ids = mutableListOf<String>()
    CameraBackup.scanPages(setOf("123"), context, { !it.isVideo && it.id.substringAfter(':').toInt() < 510 }) {
      assertTrue(it.size <= 32)
      ids.addAll(it.map { a -> a.id })
    }
    assertEquals(220, ids.size)
    assertTrue("image:599" in ids)
    assertTrue("video:129" in ids)
  }

  @Test fun failedAndPartialUploadsRetryUntilReceiptAndNeverFollowRedirects() {
    Robolectric.setupContentProvider(Media::class.java, MediaStore.AUTHORITY)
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
      val check = """{"status":"success","data":{"backupLibraryId":"$library","existing":[]}}"""
      server.enqueue(MockResponse().setBody(check.replace(library, "different")))
      assertFalse(run())
      assertEquals(1, server.requestCount)
      for (reply in listOf(
        MockResponse().setResponseCode(307).setHeader("Location", "$base/elsewhere"),
        MockResponse().setResponseCode(202).setBody("""{"status":"success","data":{"offset":3}}"""),
        MockResponse().setBody("""{"status":"success","data":{}}""")
      )) {
        server.enqueue(MockResponse().setBody(check))
        server.enqueue(reply)
        assertFalse(run())
        assertEquals(1, JSONObject(CameraBackup.status("original")).getInt("failed"))
      }
      server.enqueue(MockResponse().setBody(check))
      server.enqueue(MockResponse().setBody("""{"status":"success","data":{"id":"123"}}"""))
      assertTrue(run())
      assertEquals(1, JSONObject(CameraBackup.status("original")).getInt("backedUp"))
      assertTrue(run())
      assertEquals(9, server.requestCount)
      repeat(9) {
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
