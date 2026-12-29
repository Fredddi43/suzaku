package com.margelo.nitro.app.suzakunative

import android.app.Notification
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import androidx.work.Configuration
import androidx.work.Data
import androidx.work.ForegroundInfo
import androidx.work.ListenableWorker
import androidx.work.WorkInfo
import androidx.work.WorkManager
import androidx.work.testing.SynchronousExecutor
import androidx.work.testing.TestForegroundUpdater
import androidx.work.testing.TestListenableWorkerBuilder
import androidx.work.testing.TestProgressUpdater
import androidx.work.testing.WorkManagerTestInitHelper
import java.io.File
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.asExecutor
import kotlinx.coroutines.async
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowNetworkCapabilities

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class TransfersTest {
  private val app = RuntimeEnvironment.getApplication()
  private val path = "uploads/01234567-89ab-cdef-0123-456789abcdef.transfer"
  private val endpoint = "/api/item/upload/stream?filename=test.mp4&resume=1"
  private val url = "http://127.0.0.1:47120$endpoint"

  private fun payload(size: Int): File {
    // Stage directly so a real worker can be the very first native entry in the process.
    val file = File(app.filesDir, "SuzakuQueue/$path")
    file.parentFile!!.mkdirs()
    file.outputStream().use { output ->
      val buffer = ByteArray(65536) { 0x35 }
      var remaining = size
      while (remaining > 0) {
        val count = minOf(remaining, buffer.size)
        output.write(buffer, 0, count)
        remaining -= count
      }
    }
    File(file.path + ".stage").writeText("""["previous-launch",""]""")
    return file
  }

  private fun worker(data: Data) = TestListenableWorkerBuilder<UploadWorker>(app, inputData = data).build()

  private fun initializeWorkManager() {
    // Keep the test driver in control of constraints. Room invalidation must run
    // off the caller's stack, otherwise it can re-enter WorkManager's serial
    // executor while a concurrent Flow collector holds Room's transaction lock.
    val config = Configuration.Builder()
      .setExecutor(SynchronousExecutor())
      .setTaskExecutor(Dispatchers.IO.asExecutor())
      .build()
    WorkManagerTestInitHelper.initializeTestWorkManager(app, config)
  }

  @Test fun workInputNeverContainsTheBearerOrUsesAnotherPairing() {
    val token = "fixture-only"
    val data = Transfers.input(url, token, path)
    assertNull(data.getString("token"))
    assertFalse(data.keyValueMap.values.any { it == token })
    assertEquals(token, Transfers.credential(data) { token })
    assertNull(Transfers.credential(data) { "another-desktop" })
    assertNull(Transfers.credential(data) { null })
    val changedUrl = Data.Builder().putAll(data).putString("url", "http://localhost$endpoint").build()
    assertNull(Transfers.credential(changedUrl) { token })
    val legacy = Data.Builder().putString("token", token).build()
    assertEquals(token, Transfers.credential(legacy) { token })
    assertNull(Transfers.credential(legacy) { "different" })
    assertEquals("", Transfers.credential(Transfers.input(url, "", path)) { error("No secure read for an anonymous desktop") })
  }

  @Test fun coldStartRespectsWifiOnlyEvenOnUnmeteredCellular() = runBlocking {
    val manager = app.getSystemService(ConnectivityManager::class.java)!!
    val capabilities = ShadowNetworkCapabilities.newInstance()
    shadowOf(capabilities).addTransportType(NetworkCapabilities.TRANSPORT_CELLULAR)
    shadowOf(capabilities).addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
    shadowOf(manager).setNetworkCapabilities(manager.activeNetwork!!, capabilities)
    val job = Data.Builder().putAll(Transfers.input(url, "", path)).putBoolean(Transfers.WIFI_ONLY, true).build()
    assertEquals(ListenableWorker.Result.retry(), worker(job).doWork())
    shadowOf(capabilities).addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
    assertFalse(TransferPolicy.waiting(true))
    shadowOf(manager).clearAllNetworks()
    assertTrue(TransferPolicy.waiting(true))
    assertFalse(TransferPolicy.waiting(false))
  }

  @Test fun pickerRecordsHashDuringCopyAndRollbackRestoresSharedFiles() {
    SuzakuNativeModule.initialize(app)
    val picked = JSONObject(ImportPayload.json({ "abc".byteInputStream() }, 3, null, "clip.mp4", "video/mp4", "clip"))
    val file = OfflineCache.file(picked.getString("transferPath"))
    val known = "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
    assertEquals(known, JSONArray(File(file.path + ".stage").readText()).getString(2))
    assertEquals(known, ImportPayload.checksum(file) { error("Picker already hashed the stream") })
    assertTrue(OfflineCache.clear())
    assertTrue(file.exists())
    ImportPayload.rollback(file)
    assertFalse(file.exists())
    val incoming = File(SharedInbox.imports, "shared.mp4").apply { writeText("abc") }
    val shared = JSONObject(ImportPayload.json({ error("Must move") }, 3, incoming, incoming.name, null, incoming.name))
    val staged = OfflineCache.file(shared.getString("transferPath"))
    assertFalse(incoming.exists())
    assertEquals(known, ImportPayload.checksum(staged) {})
    assertEquals(known, ImportPayload.checksum(staged) { error("Re-hashed on retry") })
    ImportPayload.rollback(staged)
    assertEquals("abc", incoming.readText())
  }

  @Test fun workerResumesTwoPiecesWithoutAnActivityAndKeepsOneSuccessfulReceipt() = runBlocking {
    val total = 53_000_057
    val file = payload(total)
    val initial = 17_000_007
    val end = initial + 32 * 1024 * 1024
    MockWebServer().use { server ->
      server.bodyLimit = 0
      fun offset(bytes: Int) = MockResponse().setBody("""{"data":{"offset":$bytes}}""")
      server.enqueue(offset(initial))
      server.enqueue(offset(end).setResponseCode(202))
      server.enqueue(offset(end))
      server.enqueue(MockResponse().setBody("""{"data":{"id":"42"}}"""))
      server.start()
      val address = server.url(endpoint).toString()
      val data = Transfers.input(address, "", path)
      val notifications = mutableListOf<ForegroundInfo>()
      val progress = mutableListOf<Data>()
      val work = TestListenableWorkerBuilder<UploadWorker>(app, inputData = data)
        .setForegroundUpdater { context, id, info ->
          notifications.add(info)
          TestForegroundUpdater().setForegroundAsync(context, id, info)
        }
        .setProgressUpdater { context, id, values ->
          progress.add(values)
          TestProgressUpdater().updateProgress(context, id, values)
        }.build()
      assertEquals(ListenableWorker.Result.success(), work.doWork())
      assertEquals(ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC, notifications.first().foregroundServiceType)
      assertEquals(1, notifications.map { it.notificationId }.distinct().size)
      assertEquals(100, notifications.last().notification.extras.getInt(Notification.EXTRA_PROGRESS))
      assertEquals(listOf(initial.toLong(), end.toLong()), progress.map { it.getLong(Transfers.CONFIRMED, 0L) }.distinct())
      assertEquals(100, progress.last().getInt(Transfers.PROGRESS, 0))
      val key = "0123456789abcdef0123456789abcdef"
      // Rust blake3::Hasher over 53,000,057 copies of 0x35.
      val hash = "663f7fc16fe08fa6e4490ac19467c79e83245ea4e9fe28571bff2bb8da4c1501"
      val requests = List(4) {
        val req = checkNotNull(server.takeRequest(1, TimeUnit.SECONDS))
        listOf(req.getHeader("Content-Range"), req.getHeader("Content-Length"), req.bodySize.toString(),
          req.getHeader("X-Suzaku-Blake3"), req.getHeader("X-Suzaku-Transfer"))
      }
      val last = (total - end).toString()
      assertEquals(listOf(
        listOf("bytes */$total", "0", "0", hash, key),
        listOf("bytes $initial-${end - 1}/$total", "33554432", "33554432", hash, key),
        listOf("bytes */$total", "0", "0", hash, key),
        listOf("bytes $end-${total - 1}/$total", last, last, hash, key),
      ), requests)
      val receipt = File(file.path + ".receipt")
      val saved = receipt.readText()
      assertEquals(200, JSONObject(saved).getInt("status"))
      assertEquals(saved, Transfers.upload(address, "", path) {})
      assertEquals(ListenableWorker.Result.success(), worker(data).doWork())
      assertEquals(4, server.requestCount)
      assertTrue(receipt.exists())
    }
  }

  @Test fun malformedProbesNeverSendBytesAndWrongFinalAcknowledgmentPreservesThePrefix() = runBlocking {
    val total = 17_000_000
    val file = payload(total)
    MockWebServer().use { server ->
      server.start()
      val data = Transfers.input(server.url(endpoint).toString(), "", path)
      for (offset in listOf("-1", "123.5", "\"45\"", "$total", "null")) {
        server.enqueue(MockResponse().setBody("""{"data":{"offset":$offset}}"""))
        val result = worker(data).doWork() as ListenableWorker.Result.Failure
        assertEquals("Invalid upload offset.", result.outputData.getString(Transfers.ERROR))
        assertEquals(0L, result.outputData.getLong(Transfers.CONFIRMED, -1L))
        assertEquals(0L, server.takeRequest(1, TimeUnit.SECONDS)!!.bodySize)
      }
      val initial = total - 5
      server.enqueue(MockResponse().setBody("""{"data":{"offset":$initial}}"""))
      server.enqueue(MockResponse().setResponseCode(202).setBody("""{"data":{"offset":$total}}"""))
      val result = worker(data).doWork() as ListenableWorker.Result.Failure
      assertEquals("Invalid upload offset.", result.outputData.getString(Transfers.ERROR))
      assertEquals(initial.toLong(), result.outputData.getLong(Transfers.CONFIRMED, -1L))
      assertEquals(0L, server.takeRequest(1, TimeUnit.SECONDS)!!.bodySize)
      assertEquals(5L, server.takeRequest(1, TimeUnit.SECONDS)!!.bodySize)
      assertFalse(File(file.path + ".receipt").exists())
    }
  }

  @Test fun diskFullReplyReportsOnlyConfirmedBytesAndIsRemovedForRetry() = runBlocking {
    val file = payload(17_000_000)
    val receipt = File(file.path + ".receipt")
    MockWebServer().use { server ->
      server.enqueue(MockResponse().setBody("""{"data":{"offset":16999990}}"""))
      server.enqueue(MockResponse().setResponseCode(507).setBody("Disk full"))
      server.start()
      val address = server.url(endpoint).toString()
      assertEquals(ListenableWorker.Result.success(), worker(Transfers.input(address, "", path)).doWork())
      assertTrue(receipt.isFile)
      val reply = JSONObject(Transfers.upload(address, "", path) {})
      assertEquals(507, reply.getInt("status"))
      assertEquals(16_999_990L, reply.getLong("confirmedBytes"))
      assertEquals("Disk full", reply.getString("body"))
      assertEquals(2, server.requestCount)
      assertFalse(receipt.exists())
      assertTrue(file.isFile)
    }
  }

  @Test fun retryConsumesAnErrorOrMalformedSuccessOnlyOnce() = runBlocking {
    SuzakuNativeModule.initialize(app)
    val receipt = File(payload(3).path + ".receipt")
    for (body in listOf("""{"status":503,"body":"","confirmedBytes":2}""", """{"status":200,"body":"{}"}""", "broken")) {
      receipt.writeText(body)
      assertEquals(body, Transfers.upload(url, "", path) {})
      assertFalse(receipt.isFile)
    }
  }

  @Test fun reattachingToPendingWorkKeepsTheOriginalJobAndUploadsOnce() = runBlocking {
    SuzakuNativeModule.initialize(app)
    payload(4096)
    initializeWorkManager()
    try {
      val manager = WorkManager.getInstance(app)
      val driver = checkNotNull(WorkManagerTestInitHelper.getTestDriver(app))
      MockWebServer().use { server ->
        server.enqueue(MockResponse().setBody("""{"data":{"id":"one"}}"""))
        server.start()
        val address = server.url(endpoint).toString()
        val bridge = async { Transfers.upload(address, "", path) {} }
        val first = withTimeout(5000) {
          manager.getWorkInfosByTagFlow("suzaku-upload").first { it.isNotEmpty() }.single()
        }
        assertEquals(WorkInfo.State.ENQUEUED, first.state)
        val kept = checkNotNull(Transfers.enqueue(manager, address, "", path))
        assertEquals(first.id, kept.id)
        assertEquals(0, server.requestCount)
        withContext(Dispatchers.IO) { driver.setAllConstraintsMet(first.id) }
        val result = withTimeout(10_000) {
          manager.getWorkInfoByIdFlow(kept.id).first { it?.state?.isFinished == true }
        }
        assertEquals(WorkInfo.State.SUCCEEDED, result?.state)
        val completed = withTimeout(5000) { bridge.await() }
        assertEquals(completed, Transfers.upload(address, "", path) {})
        val reply = JSONObject(completed)
        assertEquals(200, reply.getInt("status"))
        assertEquals("one", JSONObject(reply.getString("body")).getJSONObject("data").getString("id"))
        assertEquals(1, server.requestCount)
        assertEquals(4096L, server.takeRequest(1, TimeUnit.SECONDS)!!.bodySize)
      }
    } finally { WorkManagerTestInitHelper.closeWorkDatabase() }
  }

  @Test fun losingConnectivityBeforeStartReleasesTheBridgeAndKeepsTheQueuedFile() = runBlocking {
    SuzakuNativeModule.initialize(app)
    val file = payload(1024)
    val connectivity = app.getSystemService(ConnectivityManager::class.java)!!
    shadowOf(connectivity).clearAllNetworks()
    initializeWorkManager()
    try {
      val manager = WorkManager.getInstance(app)
      // Open Room/bundled-SQLite WorkDatabase before timing Transfers.upload's <10s offline fast-return.
      manager.getWorkInfosByTag("suzaku-upload").get(60, TimeUnit.SECONDS)
      val reply = withTimeout(5000) { JSONObject(Transfers.upload(url, "", path) {}) }
      assertTrue(reply.has("transferError"))
      assertEquals(0L, reply.getLong("confirmedBytes"))
      val pending = manager.getWorkInfosByTag("suzaku-upload").get(3, TimeUnit.SECONDS).single()
      assertEquals(WorkInfo.State.ENQUEUED, pending.state)
      assertTrue(file.exists())
      assertFalse(File(file.path + ".receipt").exists())
      manager.cancelWorkById(pending.id).result.get(3, TimeUnit.SECONDS)
      Unit
    } finally { WorkManagerTestInitHelper.closeWorkDatabase() }
  }

  @Test fun tlsAndUnknownErrorsArePermanentAndRetryAttemptsAreCapped() = runBlocking {
    assertEquals(-1200, Transfers.errorCode(javax.net.ssl.SSLHandshakeException("cert mismatch")))
    assertFalse(Transfers.isTransientFailureMessage("Transfer interrupted (-1200)."))
    assertEquals(-1, Transfers.errorCode(IllegalStateException("unexpected")))
    assertFalse(Transfers.isTransientFailureMessage("Transfer interrupted (-1)."))
    assertEquals(-1001, Transfers.errorCode(java.net.SocketTimeoutException("timed out")))
    assertTrue(Transfers.isTransientFailureMessage("Transfer interrupted (-1001)."))

    SuzakuNativeModule.initialize(app)
    payload(1024)
    // Closed local port causes ConnectException (-1004, transient).
    val data = Transfers.input("http://127.0.0.1:1$endpoint", "", path)
    val firstAttempt = TestListenableWorkerBuilder<UploadWorker>(app, inputData = data)
      .setRunAttemptCount(0)
      .build()
    assertEquals(ListenableWorker.Result.retry(), firstAttempt.doWork())

    val exhaustedAttempt = TestListenableWorkerBuilder<UploadWorker>(app, inputData = data)
      .setRunAttemptCount(Transfers.MAX_RETRY_ATTEMPTS)
      .build()
    assertTrue(exhaustedAttempt.doWork() is ListenableWorker.Result.Failure)
  }

  @Test fun explicitReplaceReplacesExistingEnqueuedWork() = runBlocking {
    SuzakuNativeModule.initialize(app)
    payload(2048)
    initializeWorkManager()
    try {
      val manager = WorkManager.getInstance(app)
      val first = checkNotNull(Transfers.enqueue(manager, url, "", path, replace = false))
      val kept = checkNotNull(Transfers.enqueue(manager, url, "", path, replace = false))
      assertEquals(first.id, kept.id)
      val replaced = checkNotNull(Transfers.enqueue(manager, url, "", path, replace = true))
      assertNotEquals(first.id, replaced.id)
      manager.cancelWorkById(replaced.id).result.get(3, TimeUnit.SECONDS)
      Unit
    } finally { WorkManagerTestInitHelper.closeWorkDatabase() }
  }
}
