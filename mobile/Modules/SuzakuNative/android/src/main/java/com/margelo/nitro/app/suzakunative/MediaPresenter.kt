package com.margelo.nitro.app.suzakunative

import android.Manifest
import android.app.Dialog
import android.content.ClipData
import android.content.ContentValues
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import android.view.Gravity
import android.view.ViewGroup
import android.webkit.MimeTypeMap
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import com.margelo.nitroui.runtime.R
import java.io.File
import java.io.IOException
import java.util.UUID
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException
import kotlinx.coroutines.CancellableContinuation
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext

/** Builds ExoPlayers that send the bearer header with every request, including HTTP Range requests. */
internal object PlayerFactory {
  @androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
  fun create(context: android.content.Context, token: String): androidx.media3.exoplayer.ExoPlayer {
    val http = androidx.media3.datasource.DefaultHttpDataSource.Factory()
      .setAllowCrossProtocolRedirects(true)
      .setConnectTimeoutMs(15_000)
      .setReadTimeoutMs(60_000)
    val headers = Downloader.headers(token)
    if (headers.isNotEmpty()) http.setDefaultRequestProperties(headers)
    val sources = androidx.media3.exoplayer.source.DefaultMediaSourceFactory(androidx.media3.datasource.DefaultDataSource.Factory(context, http))
    return androidx.media3.exoplayer.ExoPlayer.Builder(context).setMediaSourceFactory(sources)
      // Plugins sync devices to the position, so seeks land on the requested frame.
      .setSeekParameters(androidx.media3.exoplayer.SeekParameters.EXACT)
      .setHandleAudioBecomingNoisy(true)
      .build()
  }
}

/** Full-screen video player (Media3), share chooser and save-to-gallery. Main-thread state only. */
internal object MediaPresenter {
  internal data class PreparedVideoSource(val uri: Uri, val token: String)

  /**
   * Validates the scheme (`http`, `https`, or `file`), verifies that any local `file://` URI
   * points inside [OfflineCache], and strips bearer tokens for local files so credentials are
   * never sent off-origin or attached to file requests.
   */
  fun prepareVideoSource(url: String, bearerToken: String, requireExistingFile: Boolean = false): PreparedVideoSource {
    val uri = Uri.parse(url)
    val scheme = uri.scheme?.lowercase()
    require(scheme == "http" || scheme == "https" || scheme == "file") { "Invalid URL \"$url\"." }
    if (scheme == "file") {
      val file = OfflineCache.requireInside(File(checkNotNull(uri.path) { "Invalid URL \"$url\"." }))
      if (requireExistingFile) {
        require(file.isFile) { "File not found: ${file.name}." }
      }
    }
    return PreparedVideoSource(uri, bearerToken.takeIf { scheme != "file" }.orEmpty())
  }

  private class VideoRequest(val uri: Uri, val token: String, val title: String)

  private class VideoSession(val request: VideoRequest, val dialog: Dialog, val player: androidx.media3.exoplayer.ExoPlayer)

  private var session: VideoSession? = null

  /** Set when the Activity is recreated mid-playback; the new instance reopens the player there. */
  private class Resume(val request: VideoRequest, val positionMs: Long, val playing: Boolean, val rate: Float)

  private var pendingResume: Resume? = null

  /** The open permission request's continuation, settled when the Activity is recreated. */
  private var pendingPermission: CancellableContinuation<Boolean>? = null

  /**
   * Shows a full-screen player with transport controls and a playback speed menu. The bearer
   * header goes with every request, including HTTP Range requests while seeking. Survives
   * rotation: the player reopens on the recreated Activity at the same position and speed.
   */
  suspend fun presentVideo(url: String, bearerToken: String, title: String): Boolean = withContext(Dispatchers.Main) {
    val activity = SuzakuNativeModule.activity()
    val prepared = prepareVideoSource(url, bearerToken)
    pendingResume = null
    session?.dialog?.dismiss()
    session = null
    show(activity, VideoRequest(prepared.uri, prepared.token, title), 0, true, 1f)
    true
  }

  @androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
  private fun show(activity: ComponentActivity, request: VideoRequest, startMs: Long, autoplay: Boolean, rate: Float) {
    val dialog = Dialog(activity, android.R.style.Theme_Black_NoTitleBar_Fullscreen)
    val container = FrameLayout(activity).apply { setBackgroundColor(Color.BLACK) }
    val player = PlayerFactory.create(activity, request.token)
    val view = androidx.media3.ui.PlayerView(activity).apply {
      this.player = player
      setShowBuffering(androidx.media3.ui.PlayerView.SHOW_BUFFERING_WHEN_PLAYING)
      controllerShowTimeoutMs = 3500
      resizeMode = androidx.media3.ui.AspectRatioFrameLayout.RESIZE_MODE_FIT
      setBackgroundColor(Color.BLACK)
    }
    container.addView(view, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
    val density = activity.resources.displayMetrics.density
    val bar = LinearLayout(activity).apply {
      orientation = LinearLayout.HORIZONTAL
      gravity = Gravity.CENTER_VERTICAL
      val pad = (12 * density).toInt()
      setPadding(pad, pad, pad, pad)
      background = android.graphics.drawable.GradientDrawable(
        android.graphics.drawable.GradientDrawable.Orientation.TOP_BOTTOM, intArrayOf(Color.argb(170, 0, 0, 0), Color.TRANSPARENT))
    }
    val label = TextView(activity).apply {
      text = request.title
      setTextColor(Color.WHITE)
      textSize = 15f
      maxLines = 1
      ellipsize = android.text.TextUtils.TruncateAt.MIDDLE
    }
    bar.addView(label, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
    val close = TextView(activity).apply {
      text = L10n.text(activity, R.string.suzaku_close)
      setTextColor(Color.WHITE)
      textSize = 15f
      typeface = android.graphics.Typeface.DEFAULT_BOLD
      contentDescription = L10n.text(activity, R.string.suzaku_close_video)
      gravity = Gravity.CENTER
      val pad = (12 * density).toInt()
      setPadding(pad, pad / 2, pad, pad / 2)
      setOnClickListener { dialog.dismiss() }
    }
    bar.addView(close, LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, (44 * density).toInt()))
    container.addView(bar, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.TOP))
    dialog.setContentView(container)
    val monitor = PlayerPlugins.Monitor(player)
    PlayerPlugins.attachHud(container) { fraction ->
      val total = player.duration
      if (total > 0) player.seekTo((fraction * total).toLong())
    }
    player.setMediaItem(androidx.media3.common.MediaItem.fromUri(request.uri), startMs)
    player.setPlaybackSpeed(rate)
    player.playWhenReady = autoplay
    player.prepare()

    val current = VideoSession(request, dialog, player)
    // The dialog belongs to this Activity: close it cleanly before the Activity goes, and
    // remember the position when it goes because of a configuration change.
    val observer = LifecycleEventObserver { _, event ->
      if (event == Lifecycle.Event.ON_STOP && session === current && !activity.isChangingConfigurations) {
        player.playWhenReady = false
        player.pause()
      }
      if (event == Lifecycle.Event.ON_DESTROY && session === current) {
        if (activity.isChangingConfigurations) {
          pendingResume = Resume(request, player.currentPosition, player.playWhenReady, player.playbackParameters.speed)
        }
        dialog.dismiss()
      }
    }
    activity.lifecycle.addObserver(observer)
    dialog.setOnDismissListener {
      activity.lifecycle.removeObserver(observer)
      // A player that goes away for a rotation comes back at once: plugins must not see it close.
      monitor.stop(emitClosed = session === current && pendingResume == null)
      PlayerPlugins.detachHud(container)
      view.player = null
      player.release()
      if (session === current) session = null
    }
    session = current
    dialog.show()
    monitor.start()
  }

  /** The Activity was recreated: drop references to the old one and settle its pending request. */
  fun onActivityReplaced() {
    session = null
    val permission = pendingPermission ?: return
    pendingPermission = null
    if (permission.isActive) permission.resumeWithException(IllegalStateException("The screen changed during the permission request. Try again."))
  }

  /** Reopens a player interrupted by Activity recreation on the new instance. */
  fun resumeAfterRecreation(activity: ComponentActivity) {
    val resume = pendingResume ?: return
    if (activity.isFinishing) {
      pendingResume = null
      return
    }
    // Destroyed by a second quick recreation: leave it for the next instance.
    if (activity.isDestroyed) return
    pendingResume = null
    show(activity, resume.request, resume.positionMs, resume.playing, resume.rate)
  }

  /**
   * Opens the system share chooser for one file. Android cannot report whether a target was
   * chosen, so this resolves `true` once the chooser is shown. The receiving app reads the
   * file later, so share copies are removed by a later share once they are old.
   */
  suspend fun presentShareSheet(url: String, bearerToken: String, filename: String): Boolean {
    val local = withContext(Dispatchers.IO) {
      Downloader.pruneShareDirectory()
      Downloader.localFile(url, bearerToken, filename)
    }
    return withContext(Dispatchers.Main) {
      val activity = SuzakuNativeModule.activity()
      val authority = "${activity.packageName}.suzaku.files"
      val contentUri = FileProvider.getUriForFile(activity, authority, local.file)
      val send = Intent(Intent.ACTION_SEND).apply {
        type = mimeType(local.file)
        putExtra(Intent.EXTRA_STREAM, contentUri)
        clipData = ClipData.newRawUri(local.file.name, contentUri)
        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
      }
      activity.startActivity(Intent.createChooser(send, local.file.name))
      true
    }
  }

  /** Saves a photo or video to the shared gallery (`Pictures/Suzaku` or `Movies/Suzaku`). */
  suspend fun saveToGallery(url: String, bearerToken: String, filename: String, isVideo: Boolean): Boolean {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) ensureLegacyWritePermission()
    withContext(Dispatchers.IO) {
      val local = Downloader.localFile(url, bearerToken, filename)
      try {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
          insertIntoMediaStore(local.file, isVideo)
        } else {
          copyToLegacyGallery(local.file, isVideo)
        }
      } finally {
        local.cleanup()
      }
    }
    return true
  }

  private fun mimeType(file: File): String =
    MimeTypeMap.getSingleton().getMimeTypeFromExtension(file.extension.lowercase()) ?: "application/octet-stream"

  @androidx.annotation.RequiresApi(Build.VERSION_CODES.Q)
  private fun insertIntoMediaStore(file: File, isVideo: Boolean) {
    val resolver = SuzakuNativeModule.context.contentResolver
    val collection =
      if (isVideo) MediaStore.Video.Media.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)
      else MediaStore.Images.Media.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)
    val values = ContentValues().apply {
      put(MediaStore.MediaColumns.DISPLAY_NAME, file.name)
      put(MediaStore.MediaColumns.MIME_TYPE, mimeType(file))
      put(
        MediaStore.MediaColumns.RELATIVE_PATH,
        (if (isVideo) Environment.DIRECTORY_MOVIES else Environment.DIRECTORY_PICTURES) + "/Suzaku",
      )
      put(MediaStore.MediaColumns.IS_PENDING, 1)
    }
    val item = resolver.insert(collection, values) ?: throw IOException("Could not add the file to the gallery.")
    try {
      val output = resolver.openOutputStream(item) ?: throw IOException("Could not write to the gallery.")
      output.use { stream -> file.inputStream().use { it.copyTo(stream) } }
      values.clear()
      values.put(MediaStore.MediaColumns.IS_PENDING, 0)
      resolver.update(item, values, null, null)
    } catch (error: Throwable) {
      resolver.delete(item, null, null)
      throw error
    }
  }

  @Suppress("DEPRECATION")
  private fun copyToLegacyGallery(file: File, isVideo: Boolean) {
    val base = Environment.getExternalStoragePublicDirectory(
      if (isVideo) Environment.DIRECTORY_MOVIES else Environment.DIRECTORY_PICTURES,
    )
    val directory = File(base, "Suzaku")
    if (!directory.isDirectory && !directory.mkdirs()) throw IOException("Could not create ${directory.path}.")
    var target = File(directory, file.name)
    if (target.exists()) target = File(directory, "${file.nameWithoutExtension}-${UUID.randomUUID().toString().take(8)}.${file.extension}")
    file.copyTo(target)
    MediaScannerConnection.scanFile(SuzakuNativeModule.context, arrayOf(target.path), arrayOf(mimeType(target)), null)
  }

  /** Android 8-9 need WRITE_EXTERNAL_STORAGE to write to the shared gallery. */
  private suspend fun ensureLegacyWritePermission() = withContext(Dispatchers.Main) {
    val activity = SuzakuNativeModule.activity()
    val permission = Manifest.permission.WRITE_EXTERNAL_STORAGE
    if (ContextCompat.checkSelfPermission(activity, permission) == PackageManager.PERMISSION_GRANTED) return@withContext
    check(pendingPermission == null) { "A permission request is already open." }
    val granted = suspendCancellableCoroutine { continuation ->
      val key = "suzaku-write-storage-${UUID.randomUUID()}"
      lateinit var launcher: ActivityResultLauncher<String>
      launcher = activity.activityResultRegistry.register(key, ActivityResultContracts.RequestPermission()) { result ->
        launcher.unregister()
        if (pendingPermission === continuation) pendingPermission = null
        if (continuation.isActive) continuation.resume(result)
      }
      continuation.invokeOnCancellation {
        activity.runOnUiThread {
          launcher.unregister()
          if (pendingPermission === continuation) pendingPermission = null
        }
      }
      pendingPermission = continuation
      try {
        launcher.launch(permission)
      } catch (error: Exception) {
        launcher.unregister()
        pendingPermission = null
        throw error
      }
    }
    if (!granted) throw SecurityException("Suzaku may not save to the gallery. Allow storage access in Settings.")
  }
}
