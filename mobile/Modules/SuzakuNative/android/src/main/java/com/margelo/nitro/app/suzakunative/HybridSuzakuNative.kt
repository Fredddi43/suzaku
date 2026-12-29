package com.margelo.nitro.app.suzakunative

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.media.AudioManager
import android.provider.Settings
import android.view.HapticFeedbackConstants
import android.view.WindowManager
import android.view.inputmethod.InputMethodManager
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import com.margelo.nitro.core.ArrayBuffer
import com.margelo.nitro.core.Promise
import com.margelo.nitro.core.Callback
import com.margelo.nitro.core.callAndForget
import com.margelo.nitro.core.callSync
import com.margelo.nitro.renderer.HybridViewSpec
import com.margelo.nitro.renderer.NativeView
import com.margelo.nitroui.runtime.R
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/**
 * Native services for Suzaku: secure storage, the offline cache, media presentation and the
 * phone import pickers. Blocking work runs on [Dispatchers.IO]; UI work on the main thread.
 */
class HybridSuzakuNative : HybridSuzakuNativeSpec() {
  private val main = android.os.Handler(android.os.Looper.getMainLooper())
  private fun onMain(block: () -> Unit) { if (android.os.Looper.myLooper() === android.os.Looper.getMainLooper()) block() else main.post(block) }
  private fun host(view: HybridViewSpec): android.view.View? = (view as? NativeView)?.nativeState?.view
  private var motionObserver: android.database.ContentObserver? = null

  override fun catalog(server: String, statements: String, rebuild: Boolean) = io {
    try { Catalog.run(server, statements, rebuild) }
    catch (error: Throwable) { android.util.Log.w("SuzakuCatalog", "catalog failed: " + error, error); throw error }
  }

  override fun configureInput(view: HybridViewSpec, placeholder: String, secure: Boolean, address: Boolean, onReturn: Callback<() -> Unit>?) = onMain {
    val field = host(view) as? android.widget.EditText ?: return@onMain
    Keyboard.configure(field, placeholder, secure, address, onReturn)
  }

  /** The system symbol set is Apple's; Android keeps the app's own vector icons. */
  override fun setSymbol(view: HybridViewSpec, name: String, points: Double, red: Double, green: Double, blue: Double, alpha: Double) = Unit
  override fun supportsSymbols(): Boolean = false
  override fun setModal(view: HybridViewSpec, modal: Boolean) = onMain { host(view)?.let { Effects.modal(it, modal) } ?: Unit }
  override fun configureButton(view: HybridViewSpec, label: String, selected: Boolean, disabled: Boolean) = onMain { host(view)?.let { Effects.button(it, label, selected, disabled) } ?: Unit }

  /** Calls back with the current Reduce Motion state (animations off in the system settings) and when it changes. */
  override fun observeMotion(callback: Callback<(Boolean) -> Unit>?) = onMain {
    val context = SuzakuNativeModule.context
    motionObserver?.let { context.contentResolver.unregisterContentObserver(it) }
    motionObserver = null
    if (callback == null) return@onMain
    val observer = object : android.database.ContentObserver(main) {
      override fun onChange(selfChange: Boolean) { callback.callAndForget(Motion.reduced(context)) }
    }
    context.contentResolver.registerContentObserver(Settings.Global.getUriFor(Settings.Global.ANIMATOR_DURATION_SCALE), false, observer)
    motionObserver = observer
    callback.callAndForget(Motion.reduced(context))
  }

  /** Calls back when the app leaves the foreground (Activity ON_STOP, like iOS's resign active). */
  override fun observeBackground(callback: Callback<() -> Unit>?) {
    SuzakuNativeModule.backgroundCallback = callback
  }

  override fun observePlayer(callback: Callback<(String) -> Unit>?) {
    onMain { PlayerPlugins.events = callback }
  }

  override fun setPlayerHud(model: String, action: Callback<(String) -> Unit>?) {
    onMain { PlayerPlugins.setHud(model, action) }
  }
  override fun reviewInbox(destination: String): Promise<String> = Promise.async {
    val names = org.json.JSONArray(withContext(Dispatchers.IO) { SharedInbox.names() }).let { array -> (0 until array.length()).map { array.getString(it) } }
    if (names.isEmpty()) "[]" else org.json.JSONArray(SharedInbox.review(names, destination)).toString()
  }
  /** An action list: `{"title","message","choices":[…],"destructive":"","cancel":"Cancel"}`; resolves the picked label or "". */
  override fun choose(options: String): Promise<String> = Promise.async {
    withContext(Dispatchers.Main) { Menus.choose(SuzakuNativeModule.activity(), org.json.JSONObject(options)) }
  }
  override fun configureMenu(view: HybridViewSpec, options: String, action: Callback<(String) -> Unit>?) = onMain { host(view)?.let { Menus.configure(it, options, action) } ?: Unit }
  override fun configureMedia(view: HybridViewSpec, favorite: Boolean, action: Callback<(String) -> Unit>?) = onMain { host(view)?.let { MediaMenus.configure(it, favorite, action) } ?: Unit }
  override fun transferThumbnail(view: HybridViewSpec, path: String, percent: Double) = onMain { host(view)?.let { Effects.transfer(it, path, percent) } ?: Unit }
  override fun previewThumbnail(view: HybridViewSpec, relPath: String) = onMain { host(view)?.let { MediaMenus.previewThumbnail(it, relPath) } ?: Unit }
  override fun setLoop(view: HybridViewSpec, url: String, bearerToken: String) = onMain { host(view)?.let { Effects.loop(it, url, bearerToken) } ?: Unit }
  override fun scanDesktops(): Promise<String> = Promise.async { Nearby.scan() }
  override fun uploadFile(url: String, bearerToken: String, path: String, progress: Callback<(Double) -> Unit>): Promise<String> = Promise.async {
    try {
      Transfers.upload(url, bearerToken, path) { progress.callAndForget(it) }
    } catch (error: kotlin.coroutines.cancellation.CancellationException) {
      throw error
    } catch (error: Throwable) {
      if (error is IllegalStateException && error.message == "Queued file unavailable.") throw error
      org.json.JSONObject().put("transferError", "Transfer interrupted (-1009).").put("confirmedBytes", 0).toString()
    }
  }
  override fun rollbackTransfer(path: String): Promise<Boolean> = io { ImportPayload.rollback(OfflineCache.file(path)); true }
  override fun recoverTransfers(paths: String): Promise<Boolean> = io {
    val array = org.json.JSONArray(paths)
    ImportPayload.recover((0 until array.length()).map { array.getString(it) }.toSet())
    true
  }
  override fun waitingForWifi(): Boolean = TransferPolicy.waiting()
  override fun setWifiOnly(enabled: Boolean) { TransferPolicy.wifiOnly = enabled }
  override fun cameraBackupPermission(request: Boolean): Promise<String> = Promise.async { CameraBackup.permission(request) }
  override fun cameraBackupAlbums(): Promise<String> = io { CameraBackup.listAlbums() }
  override fun configureCameraBackup(configJson: String, bearerToken: String): Boolean = CameraBackup.configure(configJson, bearerToken)
  override fun runCameraBackup(scope: String): Promise<Boolean> = io { CameraBackup.runPass(scope) }
  override fun cameraBackupStatus(scope: String): Promise<String> = io { CameraBackup.status(scope) }
  override fun openAppSettings(): Promise<Boolean> = Promise.async {
    withContext(Dispatchers.Main) {
      val ctx = runCatching { SuzakuNativeModule.activity() }.getOrNull()
        ?: runCatching { SuzakuNativeModule.context }.getOrNull()
        ?: return@withContext false
      val intent = android.content.Intent(
        Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
        android.net.Uri.fromParts("package", ctx.packageName, null),
      ).apply {
        if (ctx !is android.app.Activity) addFlags(android.content.Intent.FLAG_ACTIVITY_NEW_TASK)
      }
      runCatching {
        ctx.startActivity(intent)
        true
      }.getOrDefault(false)
    }
  }
  override fun configurePaste(view: HybridViewSpec, onLink: Callback<(String) -> Unit>?) = onMain { host(view)?.let { Paste.configure(it, onLink) } ?: Unit }
  override fun supportsMenus(): Boolean = true
  override fun deviceIdentity(): String = DeviceIdentity.json()
  override fun setPinchHandler(view: HybridViewSpec, onPinch: Callback<(Double, Boolean, Double, Double) -> Unit>?) = onMain {
    host(view)?.let { WorkspaceGestures.setPinchHandler(it, onPinch) } ?: Unit
  }

  // ---- Inline video player & platform gesture/accessibility bridge ----

  override fun mountInlineVideo(
    view: HybridViewSpec,
    session: String,
    url: String,
    bearerToken: String,
    title: String,
    options: String,
    event: Callback<(String) -> Unit>,
  ): Promise<Boolean> = Promise.async {
    withContext(Dispatchers.Main) {
      InlineVideoPlayer.mount(host(view), session, url, bearerToken, title, options, event)
    }
  }

  override fun controlInlineVideo(session: String, command: String): Promise<Boolean> = Promise.async {
    withContext(Dispatchers.Main) {
      InlineVideoPlayer.control(session, command)
    }
  }

  override fun unmountInlineVideo(session: String): Promise<Boolean> = Promise.async {
    withContext(Dispatchers.Main) {
      InlineVideoPlayer.unmount(session)
    }
  }

  override fun setPointTap(view: HybridViewSpec, tap: Callback<(Double, Double) -> Unit>?) = onMain {
    host(view)?.let { WorkspaceGestures.setPointTap(it, tap) } ?: Unit
  }

  override fun setEdgeDrag(
    view: HybridViewSpec,
    edge: String,
    width: Double,
    change: Callback<(String, Double, Double) -> Unit>?,
  ) = onMain {
    host(view)?.let { WorkspaceGestures.setEdgeDrag(it, edge, width, change) } ?: Unit
  }

  override fun setTimelineInput(view: HybridViewSpec, change: Callback<(String, Double) -> Unit>?) = onMain {
    host(view)?.let { WorkspaceGestures.setTimelineInput(it, change) } ?: Unit
  }

  override fun setBackHandler(view: HybridViewSpec, onBack: Callback<() -> Unit>?) = onMain {
    host(view)?.let { WorkspaceGestures.setBackHandler(it, onBack) } ?: Unit
  }

  override fun lastTouchPoint(view: HybridViewSpec): String {
    return WorkspaceGestures.lastTouchPoint(host(view))
  }

  override fun setKeyCommandHandler(view: HybridViewSpec, onKey: Callback<(String) -> Unit>?) = onMain {
    host(view)?.let { WorkspaceGestures.setKeyCommandHandler(it, onKey) } ?: Unit
  }

  override fun getScreenBrightness(): Promise<Double> = Promise.async {
    withContext(Dispatchers.Main) {
      val activity = runCatching { SuzakuNativeModule.activity() }.getOrNull() ?: return@withContext -1.0
      val lp = activity.window?.attributes
      val current = lp?.screenBrightness ?: WindowManager.LayoutParams.BRIGHTNESS_OVERRIDE_NONE
      if (current >= 0f && current.isFinite()) {
        return@withContext current.toDouble().coerceIn(0.0, 1.0)
      }
      val sys = runCatching {
        Settings.System.getInt(activity.contentResolver, Settings.System.SCREEN_BRIGHTNESS, 128)
      }.getOrDefault(128)
      (sys.toDouble() / 255.0).coerceIn(0.0, 1.0)
    }
  }

  override fun setScreenBrightness(value: Double): Promise<Boolean> = Promise.async {
    withContext(Dispatchers.Main) {
      val activity = runCatching { SuzakuNativeModule.activity() }.getOrNull() ?: return@withContext false
      val window = activity.window ?: return@withContext false
      val lp = window.attributes
      lp.screenBrightness = if (value < 0.0) {
        WindowManager.LayoutParams.BRIGHTNESS_OVERRIDE_NONE
      } else if (value.isFinite()) {
        value.toFloat().coerceIn(0.01f, 1.0f)
      } else {
        return@withContext false
      }
      window.attributes = lp
      true
    }
  }

  override fun getMediaVolume(): Promise<Double> = Promise.async {
    withContext(Dispatchers.Main) {
      val ctx = runCatching { SuzakuNativeModule.context }.getOrNull() ?: return@withContext -1.0
      val audio = ctx.getSystemService(Context.AUDIO_SERVICE) as? AudioManager ?: return@withContext -1.0
      val max = audio.getStreamMaxVolume(AudioManager.STREAM_MUSIC)
      if (max <= 0) return@withContext -1.0
      (audio.getStreamVolume(AudioManager.STREAM_MUSIC).toDouble() / max.toDouble()).coerceIn(0.0, 1.0)
    }
  }

  override fun setMediaVolume(value: Double): Promise<Boolean> = Promise.async {
    withContext(Dispatchers.Main) {
      if (!value.isFinite()) return@withContext false
      val clamped = value.coerceIn(0.0, 1.0)
      val ctx = runCatching { SuzakuNativeModule.context }.getOrNull() ?: return@withContext false
      val audio = ctx.getSystemService(Context.AUDIO_SERVICE) as? AudioManager ?: return@withContext false
      val max = audio.getStreamMaxVolume(AudioManager.STREAM_MUSIC)
      if (max <= 0) return@withContext false
      val target = kotlin.math.round(clamped * max).toInt().coerceIn(0, max)
      audio.setStreamVolume(AudioManager.STREAM_MUSIC, target, 0)
      true
    }
  }

  override fun observeAccess(callback: Callback<(String) -> Unit>?) = onMain {
    WorkspaceGestures.observeAccess(SuzakuNativeModule.context, callback)
  }
  /** The system font scale now and whenever a new Activity instance starts (a font size change recreates it). */
  override fun observeTextScale(onChange: Callback<(Double) -> Unit>?) {
    SuzakuNativeModule.textScaleCallback = onChange
    onMain { onChange?.callAndForget(SuzakuNativeModule.context.resources.configuration.fontScale.toDouble()) }
  }
  private fun <T> io(block: () -> T): Promise<T> = Promise.async { withContext(Dispatchers.IO) { block() } }

  /** Launch timing and memory, in the same two lines the iOS build shows. */
  private object Diagnostics {
    private var mounted: Long? = null
    fun snapshot(): String {
      val launch = mounted ?: (android.os.SystemClock.elapsedRealtime() - android.os.Process.getStartElapsedRealtime()).also { mounted = it }
      val info = android.os.Debug.MemoryInfo()
      android.os.Debug.getMemoryInfo(info)
      return L10n.text(SuzakuNativeModule.context, R.string.suzaku_launch_time, "$launch") + "\n" +
        L10n.text(SuzakuNativeModule.context, R.string.suzaku_memory, "${info.totalPss / 1024} MiB")
    }
  }

  // ---- Secure storage ----

  override fun getSecret(key: String): Promise<String> = io { SecretStore.get(key) ?: "" }

  override fun setSecret(key: String, value: String): Promise<Boolean> {
    if (key == L10n.CHANNEL_KEY) {
      L10n.select(SuzakuNativeModule.context, value)
      return io { true }
    }
    return io { SecretStore.set(key, value) }
  }

  override fun deleteSecret(key: String): Promise<Boolean> = io { SecretStore.delete(key) }

  // ---- Offline cache ----

  override fun writeCacheFile(relPath: String, base64Data: String): Promise<Boolean> =
    io { OfflineCache.write(relPath, base64Data) }

  override fun readCacheFile(relPath: String): Promise<String> = io { OfflineCache.read(relPath) }

  override fun readCacheBytes(relPath: String): Promise<ArrayBuffer> = io {
    val bytes = OfflineCache.readBytes(relPath)
    if (bytes.isEmpty()) ArrayBuffer.allocate(0) else ArrayBuffer.copy(bytes)
  }

  override fun writeCacheBytes(relPath: String, source: Callback<() -> ArrayBuffer>): Promise<Boolean> {
    // Capture JS-owned bytes before dispatching to the IO worker.
    val data = source.callSync().toByteArray()
    return io { OfflineCache.write(relPath, data) }
  }

  override fun hasCacheFile(relPath: String): Promise<Boolean> = io { OfflineCache.has(relPath) }

  override fun deleteCacheFile(relPath: String): Promise<Boolean> = io { OfflineCache.delete(relPath) }

  override fun downloadToCache(url: String, bearerToken: String, relPath: String): Promise<Double> =
    io { Downloader.download(url, bearerToken, OfflineCache.file(relPath)).toDouble() }

  override fun demoVideo(index: Double): Promise<String> = io {
    if (index !in 0.0..5.0 || index.rem(1.0) != 0.0) return@io ""
    val name = "study-${index.toInt()}.mp4"
    val target = OfflineCache.file("sample/$name")
    if (!target.isFile) {
      OfflineCache.ensureParent(target)
      val staging = java.io.File(target.parentFile, ".$name.${System.nanoTime()}.part")
      try {
        SuzakuNativeModule.context.assets.open(name).use { input -> staging.outputStream().use { input.copyTo(it) } }
        OfflineCache.replace(target, staging)
      } finally { staging.delete() }
    }
    android.net.Uri.fromFile(target).toString()
  }
  override fun sharedFiles(): Promise<String> = io { SharedInbox.names() }
  override fun readSharedFile(name: String): Promise<String> = io {
    val file = SharedInbox.file(name)
    ImportPayload.json(open = { file.inputStream() }, size = file.length(), move = file, displayName = SharedInbox.displayName(name), mimeType = null, fallback = name)
  }
  override fun removeSharedFile(name: String): Promise<Boolean> = io { SharedInbox.remove(name) }
  override fun getCacheFileUri(relPath: String): Promise<String> = io { OfflineCache.fileUri(relPath) }

  override fun clockTime(milliseconds: Double): String =
    android.text.format.DateFormat.getTimeFormat(SuzakuNativeModule.context).format(java.util.Date(milliseconds.toLong()))

  override fun diagnostics(): Promise<String> = io { Diagnostics.snapshot() }
  override fun getCacheSizeBytes(): Promise<Double> = io { (Catalog.size() + OfflineCache.sizeBytes()).toDouble() }

  // The catalog holds the offline library, not cached media: clearing the cache keeps it.
  override fun clearCache(): Promise<Boolean> = io { OfflineCache.clear() }

  // ---- Media ----

  override fun presentVideoPlayer(url: String, bearerToken: String, title: String): Promise<Boolean> =
    Promise.async { MediaPresenter.presentVideo(url, bearerToken, title) }

  override fun presentShareSheet(url: String, bearerToken: String, filename: String): Promise<Boolean> =
    Promise.async { MediaPresenter.presentShareSheet(url, bearerToken, filename) }

  override fun saveMediaToPhotos(url: String, bearerToken: String, filename: String, isVideo: Boolean): Promise<Boolean> =
    Promise.async { MediaPresenter.saveToGallery(url, bearerToken, filename, isVideo) }

  // ---- Import pickers ----

  override fun pickPhotoOrVideo(): Promise<String> = Promise.async { ImportPickers.pickPhotoOrVideo() }

  override fun pickDocumentFile(): Promise<String> = Promise.async { ImportPickers.pickDocument() }

  // ---- QR code scanner ----

  override fun scanQrCode(): Promise<String> = Promise.async { QrScanner.scan() }

  // ---- System UI ----

  override fun setSystemBarsHidden(hidden: Boolean): Promise<Boolean> = Promise.async {
    withContext(Dispatchers.Main) {
      val activity = runCatching { SuzakuNativeModule.activity() }.getOrNull() ?: return@withContext false
      val window = activity.window ?: return@withContext false
      val controller = WindowCompat.getInsetsController(window, window.decorView)
      controller.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
      if (hidden) {
        controller.hide(WindowInsetsCompat.Type.systemBars())
      } else {
        controller.show(WindowInsetsCompat.Type.systemBars())
      }
      true
    }
  }

  override fun setStatusBarLight(light: Boolean): Promise<Boolean> = Promise.async {
    withContext(Dispatchers.Main) {
      val activity = runCatching { SuzakuNativeModule.activity() }.getOrNull() ?: return@withContext false
      val window = activity.window ?: return@withContext false
      val controller = WindowCompat.getInsetsController(window, window.decorView)
      controller.isAppearanceLightStatusBars = !light
      true
    }
  }

  override fun haptic(style: String): Promise<Boolean> = Promise.async {
    withContext(Dispatchers.Main) {
      val activity = runCatching { SuzakuNativeModule.activity() }.getOrNull() ?: return@withContext false
      val view = activity.window?.decorView ?: return@withContext false
      val constant = when (style) {
        "selection" -> HapticFeedbackConstants.CLOCK_TICK
        "medium" -> HapticFeedbackConstants.LONG_PRESS
        else -> HapticFeedbackConstants.KEYBOARD_TAP
      }
      view.performHapticFeedback(constant)
    }
  }

  override fun copyText(text: String): Promise<Boolean> = Promise.async {
    withContext(Dispatchers.Main) {
      val ctx = runCatching { SuzakuNativeModule.context }.getOrNull() ?: return@withContext false
      val clipboard = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return@withContext false
      clipboard.setPrimaryClip(ClipData.newPlainText("Suzaku", text))
      true
    }
  }

  override fun dismissKeyboard(): Promise<Boolean> = Promise.async {
    withContext(Dispatchers.Main) {
      val activity = runCatching { SuzakuNativeModule.activity() }.getOrNull() ?: return@withContext false
      val view = activity.currentFocus ?: activity.window?.decorView ?: return@withContext false
      val imm = activity.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager ?: return@withContext false
      imm.hideSoftInputFromWindow(view.windowToken, 0)
      view.clearFocus()
      true
    }
  }

  override fun isReduceMotionEnabled(): Promise<Boolean> = Promise.async {
    withContext(Dispatchers.Main) {
      val ctx = runCatching { SuzakuNativeModule.context }.getOrNull() ?: return@withContext false
      val scale = runCatching {
        Settings.Global.getFloat(ctx.contentResolver, Settings.Global.ANIMATOR_DURATION_SCALE, 1f)
      }.getOrDefault(1f)
      scale == 0f
    }
  }

  companion object : HybridSuzakuNativeSpec.Companion {
    override fun constructor() = HybridSuzakuNative()
  }
}
