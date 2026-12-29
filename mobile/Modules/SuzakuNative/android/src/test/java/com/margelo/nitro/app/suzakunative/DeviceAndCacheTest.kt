package com.margelo.nitro.app.suzakunative

import android.content.Intent
import android.net.Uri
import java.io.File
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class DeviceAndCacheTest {
  private val app = RuntimeEnvironment.getApplication()

  @Before fun setup() {
    SuzakuNativeModule.initialize(app)
    DeviceIdentity.resetForTests()
    OfflineCache.clear()
  }

  @Test fun deleteThumbnailSweepsPerPagePdfSiblingsWithoutTouchingUnrelatedItems() {
    val server = "http%3A%2F%2F127%2E0%2E0%2E1%3A41595"
    val primary = "libraries/$server/thumbnail/item-pdf1"
    val page0 = "libraries/$server/thumbnail/item-pdf1-pdf-p0"
    val page1 = "libraries/$server/thumbnail/item-pdf1-pdf-p1"
    val page2 = "libraries/$server/thumbnail/item-pdf1-pdf-p2"
    val otherThumb = "libraries/$server/thumbnail/item-pdf10"
    val otherPage = "libraries/$server/thumbnail/item-pdf10-pdf-p1"
    val original = "libraries/$server/original/item-pdf1"

    for (rel in listOf(primary, page0, page1, page2, otherThumb, otherPage, original)) {
      assertTrue(OfflineCache.write(rel, byteArrayOf(1, 2, 3)))
      assertTrue(OfflineCache.has(rel))
    }

    assertTrue(OfflineCache.delete(primary))

    assertFalse(OfflineCache.has(primary))
    assertFalse(OfflineCache.has(page0))
    assertFalse(OfflineCache.has(page1))
    assertFalse(OfflineCache.has(page2))
    assertTrue(OfflineCache.has(otherThumb))
    assertTrue(OfflineCache.has(otherPage))
    assertTrue(OfflineCache.has(original))
  }

  @Test fun deviceIdentitySanitizesAndPersistsAcrossResetsAndAttachesToDownloads() {
    assertEquals("Fred's Pixel 9", DeviceIdentity.sanitizeHeaderValue("  Fred\u2019s\tPixel\n9\u0000 ", 64))
    assertEquals(64, DeviceIdentity.sanitizeHeaderValue("X".repeat(100), 64).length)
    assertEquals("Google Pixel 9", DeviceIdentity.buildDeviceName("google", "Pixel 9"))
    assertEquals("Pixel 9 Pro", DeviceIdentity.buildDeviceName("Pixel", "Pixel 9 Pro"))
    assertEquals("Android Device", DeviceIdentity.buildDeviceName("", ""))

    val (firstId, firstName) = DeviceIdentity.current()
    assertTrue(firstId.isNotEmpty())
    assertTrue(firstName.isNotEmpty())
    DeviceIdentity.resetForTests()
    val (secondId, _) = DeviceIdentity.current()
    assertEquals(firstId, secondId)

    val json = JSONObject(DeviceIdentity.json())
    assertEquals(firstId, json.getString("id"))
    assertEquals(firstName, json.getString("name"))
    assertTrue(json.getBoolean("resolved"))

    assertTrue(Downloader.headers("").isEmpty())
    assertTrue(Downloader.headers("   ").isEmpty())
    val authHeaders = Downloader.headers("pair-tok")
    assertEquals("Bearer pair-tok", authHeaders["Authorization"])
    assertEquals(firstId, authHeaders[DeviceIdentity.HEADER_DEVICE_ID])
    assertEquals(firstName, authHeaders[DeviceIdentity.HEADER_DEVICE_NAME])

    MockWebServer().use { server ->
      server.enqueue(MockResponse().setBody("hello"))
      server.start()
      val dest = File(app.cacheDir, "SuzakuCache/test-download.bin")
      val bytes = Downloader.download(server.url("/api/item/thumbnail?id=1").toString(), "pair-tok", dest)
      assertEquals(5L, bytes)
      val recorded = server.takeRequest()
      assertEquals("Bearer pair-tok", recorded.getHeader("Authorization"))
      assertEquals(firstId, recorded.getHeader(DeviceIdentity.HEADER_DEVICE_ID))
      assertEquals(firstName, recorded.getHeader(DeviceIdentity.HEADER_DEVICE_NAME))
    }
  }

  @Test fun sharedInboxHandlesActionSendAndSendMultipleWithoutLegacyParcelableErrors() {
    val single = Intent(Intent.ACTION_SEND).apply {
      putExtra(Intent.EXTRA_STREAM, Uri.parse("file:///non-content-ignored.jpg"))
    }
    assertFalse(SharedInbox.receive(app, single))

    val multiple = Intent(Intent.ACTION_SEND_MULTIPLE).apply {
      putParcelableArrayListExtra(
        Intent.EXTRA_STREAM,
        arrayListOf(Uri.parse("file:///ignored-a.jpg"), Uri.parse("file:///ignored-b.jpg")),
      )
    }
    assertFalse(SharedInbox.receive(app, multiple))
  }

  @Test fun migratesLegacyCacheDirIncludingUploadsAndClearsBoth() {
    val server = "http%3A%2F%2F127%2E0%2E0%2E1%3A41595"
    val legacyBase = File(app.cacheDir, "SuzakuCache")
    val legacyPin = File(legacyBase, "libraries/$server/original/item-legacy-1")
    val legacyUpload = File(legacyBase, "uploads/legacy-item.b64")
    legacyPin.parentFile!!.mkdirs()
    legacyUpload.parentFile!!.mkdirs()
    legacyPin.writeBytes(byteArrayOf(10, 20, 30, 40))
    legacyUpload.writeBytes(byteArrayOf(99, 98, 97))

    // Reset migration guard to simulate first cold launch after upgrading from cacheDir -> filesDir.
    OfflineCache.resetMigrationForTests()

    assertTrue(OfflineCache.has("libraries/$server/original/item-legacy-1"))
    assertArrayEquals(byteArrayOf(10, 20, 30, 40), OfflineCache.readBytes("libraries/$server/original/item-legacy-1"))
    assertTrue(OfflineCache.has("uploads/legacy-item.b64"))
    assertArrayEquals(byteArrayOf(99, 98, 97), OfflineCache.readBytes("uploads/legacy-item.b64"))
    assertFalse("empty legacy cache dir should be removed after migration", legacyBase.exists())
    assertEquals(4L, OfflineCache.sizeBytes())

    // Simulate a leftover legacy file that was not migrated: clear() cleans both roots while preserving uploads/.
    val strayLegacy = File(legacyBase, "libraries/$server/thumbnail/stray-thumb")
    strayLegacy.parentFile!!.mkdirs()
    strayLegacy.writeBytes(byteArrayOf(7, 8, 9))
    assertEquals(7L, OfflineCache.sizeBytes())

    assertTrue(OfflineCache.clear())
    assertFalse(OfflineCache.has("libraries/$server/original/item-legacy-1"))
    assertFalse(strayLegacy.exists())
    assertFalse(legacyBase.exists())
    assertTrue("clear() must preserve uploads/", OfflineCache.has("uploads/legacy-item.b64"))
    assertEquals(0L, OfflineCache.sizeBytes())
  }
}
