package com.margelo.nitro.app.suzakunative

import android.content.Context
import androidx.test.core.app.ApplicationProvider
import androidx.work.Configuration
import androidx.work.WorkInfo
import androidx.work.WorkManager
import androidx.work.testing.SynchronousExecutor
import androidx.work.testing.WorkManagerTestInitHelper
import java.io.ByteArrayInputStream
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [33])
class CameraBackupTest {
  private lateinit var context: Context

  @Before
  fun setUp() {
    context = ApplicationProvider.getApplicationContext()
    SuzakuNativeModule.initialize(context)
    val config = Configuration.Builder()
      .setExecutor(SynchronousExecutor())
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
    assertTrue(url.endsWith("&resume=1"))
  }

  @Test
  fun checkHashesRemoteParsesMatchesAndFallsBackOn404() {
    val server = MockWebServer()
    val matchedHash = "a".repeat(64)
    val missingHash = "b".repeat(64)
    server.enqueue(
      MockResponse()
        .setResponseCode(200)
        .setBody("""{"status":"success","data":{"existing":["$matchedHash"]}}""")
    )
    server.enqueue(MockResponse().setResponseCode(404).setBody("""{"status":"error"}"""))
    server.start()
    try {
      val baseUrl = server.url("").toString().trimEnd('/')
      val result = CameraBackup.checkHashesRemote(baseUrl, "tok", listOf(matchedHash, missingHash))
      assertEquals(setOf(matchedHash), result)

      val fallback = CameraBackup.checkHashesRemote(baseUrl, "tok", listOf(matchedHash))
      assertNull(fallback)
    } finally {
      server.shutdown()
    }
  }

  @Test
  fun configureSchedulesAndCancelsWorkManagerJobs() {
    val enabledConfig = """
      {
        "enabled": true,
        "albumIds": ["camera-bucket"],
        "wifiOnly": true,
        "chargingOnly": true,
        "serverUrl": "http://192.168.1.5:47120",
        "folderId": null,
        "tags": []
      }
    """.trimIndent()
    assertTrue(CameraBackup.configure(enabledConfig, context))
    val manager = WorkManager.getInstance(context)
    val triggerJobs = manager.getWorkInfosForUniqueWork(CameraBackup.TRIGGER_WORK_NAME).get()
    val periodicJobs = manager.getWorkInfosForUniqueWork(CameraBackup.PERIODIC_WORK_NAME).get()
    assertTrue(triggerJobs.any { !it.state.isFinished })
    assertTrue(periodicJobs.any { !it.state.isFinished })

    val disabledConfig = """
      {
        "enabled": false,
        "albumIds": ["camera-bucket"],
        "wifiOnly": true,
        "chargingOnly": false,
        "serverUrl": "http://192.168.1.5:47120",
        "folderId": null,
        "tags": []
      }
    """.trimIndent()
    assertTrue(CameraBackup.configure(disabledConfig, context))
    val cancelledTrigger = manager.getWorkInfosForUniqueWork(CameraBackup.TRIGGER_WORK_NAME).get()
    val cancelledPeriodic = manager.getWorkInfosForUniqueWork(CameraBackup.PERIODIC_WORK_NAME).get()
    assertTrue(cancelledTrigger.all { it.state == WorkInfo.State.CANCELLED })
    assertTrue(cancelledPeriodic.all { it.state == WorkInfo.State.CANCELLED })
  }
}
