package com.margelo.nitro.app.suzakunative

import android.app.Activity
import android.content.BroadcastReceiver
import android.content.Context
import android.content.ContextWrapper
import android.content.Intent
import android.content.IntentFilter
import android.graphics.Color
import android.graphics.Rect
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.view.LayoutInflater
import android.view.View
import android.view.ViewGroup
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.LifecycleOwner
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.PlaybackException
import androidx.media3.common.PlaybackParameters
import androidx.media3.common.Player
import androidx.media3.common.VideoSize
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.SeekParameters
import androidx.media3.ui.AspectRatioFrameLayout
import androidx.media3.ui.PlayerView
import com.margelo.nitro.core.Callback
import com.margelo.nitro.core.callAndForget
import com.margelo.nitroui.runtime.R
import java.lang.ref.WeakReference
import kotlin.math.roundToInt
import org.json.JSONObject

/**
 * Coordinates the single active inline Media3 video session on Android.
 * Uses a texture-backed [PlayerView] (`surface_type="texture_view"`) so pager swipe translations
 * and pinch-zoom transforms clip cleanly inside parent bounds without SurfaceView HWC hole-punching,
 * pauses 10 Hz JS progress ticks whenever chrome is hidden and no plugin needs them (while keeping
 * native A-B repeat enforcement active in Kotlin), keeps fullscreen unified on the same player with
 * zero modal handoff, handles audio focus and noisy-route pauses, and guarantees exact single-release
 * teardown. Picture in Picture keeps the host Activity: while the window is small, the player draws
 * into a full-window [PlayerView] over the Activity's content. Main-thread only.
 */
internal object InlineVideoPlayer {
  private val mainHandler = Handler(Looper.getMainLooper())
  /** Progress cadence while playing with progress enabled: 10 Hz, matching iOS. */
  internal const val PROGRESS_TICK_MS = 100L
  private var mountGeneration: Long = 0L
  private var active: ActiveSession? = null

  /** Snapshot kept briefly across an Activity configuration change (e.g. theme / font scale / locale). */
  private data class RecreationSnapshot(
    val sessionId: String,
    val positionMs: Long,
    val playing: Boolean,
    val rate: Double,
    val muted: Boolean,
    val loop: Boolean,
  )

  private var pendingRecreation: RecreationSnapshot? = null

  /** Test seams so Robolectric unit tests can exercise lifecycle and control paths deterministically. */
  internal var playerFactory: (Context, String) -> Player = { ctx, token -> PlayerFactory.create(ctx, token) }
  internal var viewFactory: (ViewGroup) -> PlayerView = { group ->
    LayoutInflater.from(group.context).inflate(R.layout.suzaku_inline_video, group, false) as PlayerView
  }
  internal var pipPlatform: PipPlatform = SystemPipPlatform
  internal var mediaSessionBinder: InlineMediaSessionBinder = Media3InlineSessionBinder

  /** Duration in milliseconds of the currently active inline session (0 when unknown). */
  val activeDurationMs: Long
    get() = active?.let { durationMs(it.player) } ?: 0L

  /** Current playback progress fraction (`0.0..1.0`) of the active inline session, or null when idle/unknown. */
  val activeProgressFraction: Double?
    get() {
      val s = active ?: return null
      val dur = durationMs(s.player)
      if (dur <= 0L) return null
      val pos = s.player.currentPosition.coerceAtLeast(0L)
      return (pos.toDouble() / dur.toDouble()).coerceIn(0.0, 1.0)
    }

  private class ParsedOptions(
    val startMs: Long,
    val autoplay: Boolean,
    val muted: Boolean,
    val loop: Boolean,
    val rate: Double,
  )

  private class ActiveSession(
    val generation: Long,
    val sessionId: String,
    val title: String,
    val appContext: Context,
    val hostRef: WeakReference<ViewGroup>,
    val playerView: PlayerView,
    val player: Player,
    val eventCallback: Callback<(String) -> Unit>,
    var desiredRate: Double,
    var isMuted: Boolean,
    var isLooping: Boolean,
    var userWantsPlay: Boolean,
  ) {
    var seq: Int = 0
    var hasEmittedReady = false
    var hasEmittedFirstFrame = false
    var hasFailed = false
    var hasEnded = false
    var closed = false
    var presentation: String = "inline"
    var pendingSeekRequestId: Int? = null
    var progressEnabled = true
    var abStartMs: Long? = null
    var abEndMs: Long? = null
    var isAbLoopSeek = false
    var tickRunning = false
    var noisyReceiver: BroadcastReceiver? = null
    var focusRequest: AudioFocusRequest? = null
    var hasAudioFocus = false
    var listener: Player.Listener? = null
    var attachListener: View.OnAttachStateChangeListener? = null
    var layoutListener: View.OnLayoutChangeListener? = null
    var tickRunnable: Runnable? = null
    /** System media session (lock screen, notification, Bluetooth); only while unmuted. */
    var mediaSession: InlineMediaSessionHandle? = null

    // ---- Picture in Picture ----
    /** The device supports PiP and the user allows it for the app (refreshed on state events). */
    var pipAvailable = false
    /** `enterPictureInPictureMode` succeeded; the mode change has not arrived yet. */
    var pipRequested = false
    /** Full-window view that shows the video while the Activity is in PiP. */
    var pipOverlay: PlayerView? = null
    var pipLifecycle: Lifecycle? = null
    var pipStopObserver: LifecycleEventObserver? = null
    var pipActionReceiver: BroadcastReceiver? = null
    /** Entered PiP from unified fullscreen: restore fullscreen presentation when the window expands again. */
    var resumeFullscreenAfterPip = false
    var lastPipRequest: PipRequest? = null
    var pipParamsActivity: WeakReference<Activity>? = null
  }

  // ---- Mount / Control / Unmount ----

  @androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
  fun mount(
    host: View?,
    session: String,
    url: String,
    bearerToken: String,
    title: String,
    optionsJson: String,
    event: Callback<(String) -> Unit>,
  ): Boolean {
    val group = host as? ViewGroup ?: throw IllegalArgumentException("Missing host view for inline video.")
    require(session.isNotEmpty()) { "Inline video session identifier must not be empty." }
    val opts = parseOptions(optionsJson)
    val prepared = MediaPresenter.prepareVideoSource(url, bearerToken, requireExistingFile = true)

    // Serialize mount/replace before installing the new session.
    mountGeneration += 1L
    val generation = mountGeneration

    // Tear down any existing session first so old audio and decoder stop immediately.
    active?.let { prev ->
      active = null
      teardown(prev, emitClosed = true)
    }

    // Apply any Activity-recreation snapshot for the same session ID.
    val snapshot = pendingRecreation?.takeIf { it.sessionId == session }
    pendingRecreation = null
    val effectiveStartMs = snapshot?.positionMs ?: opts.startMs
    val effectiveAutoplay = snapshot?.playing ?: opts.autoplay
    val effectiveRate = snapshot?.rate ?: opts.rate
    val effectiveMuted = snapshot?.muted ?: opts.muted
    val effectiveLoop = snapshot?.loop ?: opts.loop

    val appContext = group.context.applicationContext ?: group.context
    val playerView = viewFactory(group).apply {
      isClickable = false
      isFocusable = false
      importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
    }

    // Remove any leftover inline player views in this host container.
    for (i in group.childCount - 1 downTo 0) {
      val child = group.getChildAt(i)
      if (child is PlayerView) {
        child.player = null
        group.removeViewAt(i)
      }
    }
    group.clipChildren = true
    group.addView(
      playerView,
      0,
      ViewGroup.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT),
    )

    val player = playerFactory(appContext, prepared.token)
    playerView.player = player

    val s = ActiveSession(
      generation = generation,
      sessionId = session,
      title = title,
      appContext = appContext,
      hostRef = WeakReference(group),
      playerView = playerView,
      player = player,
      eventCallback = event,
      desiredRate = effectiveRate,
      isMuted = effectiveMuted,
      isLooping = effectiveLoop,
      userWantsPlay = effectiveAutoplay,
    )
    active = s

    installPlayerListener(s)
    installAttachListener(s, playerView)
    installNoisyReceiver(s)

    player.volume = if (effectiveMuted) 0f else 1f
    player.repeatMode = if (effectiveLoop) Player.REPEAT_MODE_ONE else Player.REPEAT_MODE_OFF
    player.setPlaybackSpeed(effectiveRate.toFloat())
    player.setMediaItem(mediaItem(appContext, prepared.uri, title), effectiveStartMs)
    if (effectiveAutoplay && !effectiveMuted) {
      requestAudioFocus(s)
    }
    player.playWhenReady = effectiveAutoplay
    player.prepare()
    syncMediaSession(s)

    emit(s, type = "state")
    // Activity recreated by an unhandled config change (e.g. theme/font scale) while already in PiP:
    // Android does not re-dispatch onPictureInPictureModeChanged(true) to the new Activity.
    val currentActivity = hostActivity(s)
    if (currentActivity != null && currentActivity.isInPictureInPictureMode) {
      installPipOverlay(s, currentActivity)
      installPipObservers(s, currentActivity)
      s.presentation = "pip"
      emit(s, type = "presentation")
    }
    if (player.isPlaying) {
      s.playerView.keepScreenOn = true
      syncTickLoop(s)
    }
    return true
  }

  @androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
  fun control(session: String, commandJson: String): Boolean {
    val s = active ?: return false
    if (s.sessionId != session || s.closed) return false
    val json = runCatching { JSONObject(commandJson) }.getOrNull() ?: return false
    val op = json.optString("op", "")

    return when (op) {
      "play" -> {
        if (s.hasFailed) return false
        s.userWantsPlay = true
        val abStart = s.abStartMs
        val abEnd = s.abEndMs
        if (abStart != null && abEnd != null &&
          (s.hasEnded || s.player.playbackState == Player.STATE_ENDED || positionMs(s.player) >= effectiveAbEndMs(s, abEnd))
        ) {
          s.hasEnded = false
          seekForAbLoop(s, abStart)
        } else if (s.hasEnded || s.player.playbackState == Player.STATE_ENDED) {
          s.hasEnded = false
          s.player.seekTo(0L)
        }
        if (!s.isMuted) requestAudioFocus(s)
        // Stopped by something outside the app: load the video again before playing.
        if (s.player.playbackState == Player.STATE_IDLE) s.player.prepare()
        s.player.setPlaybackSpeed(s.desiredRate.toFloat())
        s.player.playWhenReady = true
        s.player.play()
        emit(s, type = "state")
        if (s.player.isPlaying) {
          s.playerView.keepScreenOn = true
          syncTickLoop(s)
        }
        true
      }

      "pause" -> {
        s.userWantsPlay = false
        s.player.playWhenReady = false
        s.player.pause()
        s.playerView.keepScreenOn = false
        stopProgressTicks(s)
        emit(s, type = "state")
        true
      }

      "seek" -> {
        if (s.hasFailed) return false
        if (!json.has("ms") || !json.has("requestId")) return false
        val rawMs = json.optDouble("ms", Double.NaN)
        if (!rawMs.isFinite() || rawMs < 0.0) return false
        val requestId = runCatching {
          val n = json.get("requestId") as? Number ?: return false
          if (n.toDouble().rem(1.0) != 0.0) return false
          n.toInt()
        }.getOrNull() ?: return false
        if (!isSeekable(s.player)) return false
        val exact = json.optBoolean("exact", true)
        val dur = durationMs(s.player)
        val clampedMs = if (dur > 0L) rawMs.toLong().coerceIn(0L, dur) else rawMs.toLong().coerceAtLeast(0L)

        s.hasEnded = false
        s.isAbLoopSeek = false
        s.pendingSeekRequestId = requestId
        val exo = s.player as? ExoPlayer
        exo?.setSeekParameters(if (exact) SeekParameters.EXACT else SeekParameters.CLOSEST_SYNC)
        s.player.seekTo(clampedMs)
        true
      }

      "rate" -> {
        val raw = json.opt("value") as? Number ?: return false
        val rate = raw.toDouble()
        if (!rate.isFinite() || rate < 0.25 || rate > 2.0) return false
        s.desiredRate = rate
        s.player.setPlaybackSpeed(rate.toFloat())
        emit(s, type = "state")
        true
      }

      "volume" -> {
        val raw = json.opt("value") as? Number ?: return false
        val vol = raw.toDouble()
        if (!vol.isFinite() || vol < 0.0 || vol > 1.0) return false
        s.player.volume = vol.toFloat()
        if (vol > 0.0 && s.isMuted) {
          s.isMuted = false
          if (s.userWantsPlay) requestAudioFocus(s)
          syncMediaSession(s)
        }
        emit(s, type = "state")
        true
      }

      "mute" -> {
        val muted = json.opt("value") as? Boolean ?: return false
        s.isMuted = muted
        s.player.volume = if (muted) 0f else 1f
        if (!muted && s.userWantsPlay) requestAudioFocus(s)
        syncMediaSession(s)
        emit(s, type = "state")
        true
      }

      "loop" -> {
        val loop = json.opt("value") as? Boolean ?: return false
        s.isLooping = loop
        syncRepeatMode(s)
        emit(s, type = "state")
        true
      }

      "pip" -> {
        val enable = json.opt("value") as? Boolean ?: return false
        if (enable) enterPictureInPicture(s) else exitPictureInPicture(s)
      }

      "fullscreen" -> {
        val enable = json.opt("value") as? Boolean ?: return false
        // Unified inline fullscreen: keeps the same PlayerView with zero modal dialog handoff.
        if (enable) {
          if (s.presentation == "pip" || s.pipRequested) return false
          if (s.presentation != "fullscreen") {
            s.presentation = "fullscreen"
            emit(s, type = "presentation")
          }
          true
        } else {
          s.resumeFullscreenAfterPip = false
          if (s.presentation == "fullscreen") {
            s.presentation = "inline"
            emit(s, type = "presentation")
          }
          true
        }
      }

      "progress" -> {
        val enabled = json.opt("value") as? Boolean ?: return false
        val wasEnabled = s.progressEnabled
        s.progressEnabled = enabled
        syncTickLoop(s)
        if (!wasEnabled && enabled && s.hasEmittedReady) {
          emit(s, type = "progress")
        }
        true
      }

      "abLoop" -> {
        val startRaw = if (json.has("startMs") && !json.isNull("startMs")) json.opt("startMs") else null
        val endRaw = if (json.has("endMs") && !json.isNull("endMs")) json.opt("endMs") else null
        if (startRaw == null && endRaw == null) {
          s.abStartMs = null
          s.abEndMs = null
          s.isAbLoopSeek = false
          syncRepeatMode(s)
          syncTickLoop(s)
          true
        } else {
          val startNum = (startRaw as? Number)?.toDouble() ?: return false
          val endNum = (endRaw as? Number)?.toDouble() ?: return false
          if (!startNum.isFinite() || !endNum.isFinite() || startNum < 0.0 || endNum <= startNum) return false
          val dur = durationMs(s.player)
          val clampedEnd = if (dur > 0L) endNum.toLong().coerceAtMost(dur) else endNum.toLong()
          val clampedStart = startNum.toLong().coerceAtMost(clampedEnd)
          if (clampedEnd <= clampedStart) return false
          s.abStartMs = clampedStart
          s.abEndMs = clampedEnd
          syncRepeatMode(s)
          if (s.player.isPlaying && s.userWantsPlay && positionMs(s.player) >= effectiveAbEndMs(s, clampedEnd)) {
            seekForAbLoop(s, clampedStart)
          }
          syncTickLoop(s)
          true
        }
      }

      else -> false
    }
  }

  fun unmount(session: String): Boolean {
    val current = active
    if (current != null && current.sessionId == session) {
      mountGeneration += 1L
      active = null
      teardown(current, emitClosed = true)
      return true
    }
    if (pendingRecreation?.sessionId == session) {
      pendingRecreation = null
      return true
    }
    return false
  }

  /**
   * Called by [SuzakuNativeModule] when the host Activity is replaced (e.g. theme / font scale / locale).
   * Detaches old Activity-bound views/dialogs without retaining the destroyed Activity, and
   * captures position/intent when the Activity is undergoing a configuration change.
   */
  fun onActivityReplaced(changingConfigurations: Boolean) {
    val current = active ?: return
    if (changingConfigurations) {
      pendingRecreation = RecreationSnapshot(
        sessionId = current.sessionId,
        positionMs = positionMs(current.player),
        playing = isEffectivelyPlaying(current),
        rate = current.desiredRate,
        muted = current.isMuted,
        loop = current.isLooping,
      )
    } else {
      pendingRecreation = null
    }
    active = null
    // When recreating, emitClosed = false if the JS session will remount; if finishing, emitClosed = true.
    teardown(current, emitClosed = !changingConfigurations)
  }

  /**
   * Android 8-11 have no automatic PiP entry: a playing, visible video enters PiP when the user
   * leaves the app (Home or Recents). Android 12+ enters through the auto-enter params instead.
   */
  fun onUserLeaveHint(activity: Activity) {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) return
    val s = active?.takeIf { !it.closed && hostActivity(it) === activity } ?: return
    if (wantsAutoPip(s)) enterPictureInPicture(s)
  }

  /** Forwarded from the host Activity's `onPictureInPictureModeChanged`. */
  fun onPictureInPictureModeChanged(activity: Activity, inPictureInPicture: Boolean) {
    val s = active?.takeIf { !it.closed } ?: return
    if (inPictureInPicture) {
      if (hostActivity(s) !== activity) return
      s.pipRequested = false
      if (s.presentation == "pip") return
      if (s.presentation == "fullscreen") {
        // Automatic entry from unified fullscreen: restore fullscreen presentation on expand.
        s.resumeFullscreenAfterPip = true
      }
      if (s.pipOverlay == null) installPipOverlay(s, activity)
      installPipObservers(s, activity)
      s.presentation = "pip"
      emit(s, type = "presentation")
      if (s.player.isPlaying) syncTickLoop(s)
    } else {
      if (activityOf(s) !== activity) return
      s.pipRequested = false
      val finishing = activity.isFinishing || activity.isDestroyed
      // Closing the PiP window stops the Activity; expanding it brings the Activity back.
      val dismissed = finishing ||
        (activity as? LifecycleOwner)?.lifecycle?.currentState?.isAtLeast(Lifecycle.State.STARTED) == false
      val resumeFullscreen = s.resumeFullscreenAfterPip
      s.resumeFullscreenAfterPip = false
      leavePictureInPicture(s, restoreInline = !finishing)
      if (s.presentation == "pip") {
        s.presentation = if (!dismissed && resumeFullscreen) "fullscreen" else "inline"
        emit(s, type = "presentation")
      }
      if (dismissed) {
        systemPause(s)
      }
    }
  }

  /** Resets all state and test seams (used by Robolectric unit tests). */
  internal fun resetForTests() {
    active?.let {
      active = null
      teardown(it, emitClosed = false)
    }
    pendingRecreation = null
    mountGeneration = 0L
    playerFactory = { ctx, token -> PlayerFactory.create(ctx, token) }
    viewFactory = { group ->
      LayoutInflater.from(group.context).inflate(R.layout.suzaku_inline_video, group, false) as PlayerView
    }
    pipPlatform = SystemPipPlatform
    mediaSessionBinder = Media3InlineSessionBinder
  }

  // ---- Presentation ----

  private fun enterPictureInPicture(s: ActiveSession): Boolean {
    if (active !== s || s.closed) return false
    if (s.presentation == "pip" || s.pipRequested) return true
    val activity = hostActivity(s) ?: return false
    s.pipAvailable = pipPlatform.isAvailable(activity)
    if (!canPip(s)) return false
    val fromFullscreen = s.presentation == "fullscreen"
    val request = pipRequest(s)
    s.pipRequested = true
    s.resumeFullscreenAfterPip = fromFullscreen
    if (!pipPlatform.enter(activity, request)) {
      s.pipRequested = false
      s.resumeFullscreenAfterPip = false
      removePipOverlay(s, restoreInline = true)
      return false
    }
    if (active === s && !s.closed && s.pipOverlay == null) {
      installPipOverlay(s, activity)
    }
    return true
  }

  private fun exitPictureInPicture(s: ActiveSession): Boolean {
    if (active !== s || s.closed) return false
    if (s.presentation != "pip" && !s.pipRequested) return true
    val activity = hostActivity(s) ?: return false
    s.resumeFullscreenAfterPip = false
    pipPlatform.expand(activity)
    return true
  }

  @androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
  private fun installPipOverlay(s: ActiveSession, activity: Activity) {
    if (s.pipOverlay != null) return
    val decor = activity.window?.decorView as? ViewGroup ?: return
    val overlay = PlayerView(activity).apply {
      useController = false
      resizeMode = AspectRatioFrameLayout.RESIZE_MODE_FIT
      setShutterBackgroundColor(Color.BLACK)
      setBackgroundColor(Color.BLACK)
      isClickable = false
      isFocusable = false
      importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
    }
    decor.addView(overlay, ViewGroup.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
    PlayerView.switchTargetView(s.player, s.playerView, overlay)
    s.pipOverlay = overlay
  }

  @androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
  private fun removePipOverlay(s: ActiveSession, restoreInline: Boolean) {
    val overlay = s.pipOverlay ?: return
    s.pipOverlay = null
    if (restoreInline && overlay.player === s.player) {
      PlayerView.switchTargetView(s.player, overlay, s.playerView)
    } else {
      overlay.player = null
    }
    (overlay.parent as? ViewGroup)?.removeView(overlay)
  }

  private fun installPipObservers(s: ActiveSession, activity: Activity) {
    if (s.pipStopObserver == null) {
      val lifecycle = (activity as? LifecycleOwner)?.lifecycle
      if (lifecycle != null) {
        // Closing the PiP window stops the Activity: stop the video with it.
        val observer = LifecycleEventObserver { _, event ->
          if (event == Lifecycle.Event.ON_STOP && active === s && !s.closed && s.presentation == "pip") systemPause(s)
        }
        lifecycle.addObserver(observer)
        s.pipLifecycle = lifecycle
        s.pipStopObserver = observer
      }
    }
    if (s.pipActionReceiver == null) {
      // The PiP window's play/pause action.
      val receiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
          if (intent?.action != SystemPipPlatform.ACTION_TOGGLE) return
          mainHandler.post {
            if (active !== s || s.closed) return@post
            val op = if (isEffectivelyPlaying(s)) "pause" else "play"
            control(s.sessionId, """{"op":"$op"}""")
          }
        }
      }
      runCatching {
        ContextCompat.registerReceiver(
          s.appContext,
          receiver,
          IntentFilter(SystemPipPlatform.ACTION_TOGGLE),
          ContextCompat.RECEIVER_NOT_EXPORTED,
        )
        s.pipActionReceiver = receiver
      }
    }
  }

  private fun leavePictureInPicture(s: ActiveSession, restoreInline: Boolean) {
    s.pipRequested = false
    s.pipStopObserver?.let { observer -> s.pipLifecycle?.removeObserver(observer) }
    s.pipStopObserver = null
    s.pipLifecycle = null
    s.pipActionReceiver?.let { receiver -> runCatching { s.appContext.unregisterReceiver(receiver) } }
    s.pipActionReceiver = null
    removePipOverlay(s, restoreInline)
  }

  private fun canPip(s: ActiveSession): Boolean = s.pipAvailable && s.hasEmittedReady && !s.hasFailed

  /** Reflects the player's actual playback intent (including PiP and system media session controls). */
  private fun isEffectivelyPlaying(s: ActiveSession): Boolean =
    !s.hasFailed && !s.hasEnded && s.player.playbackState != Player.STATE_ENDED &&
      (s.player.playWhenReady || s.player.isPlaying)

  /** A playing, visible video enters PiP when the user leaves the app. */
  private fun wantsAutoPip(s: ActiveSession): Boolean =
    canPip(s) && isEffectivelyPlaying(s) &&
      (s.presentation != "inline" || s.playerView.isAttachedToWindow)

  private fun pipRequest(s: ActiveSession): PipRequest {
    val size = s.player.videoSize
    val ratio = size.pixelWidthHeightRatio.takeIf { it.isFinite() && it > 0f } ?: 1f
    val width = if (size.width > 0) (size.width * ratio).roundToInt() else 0
    val source = if (s.presentation != "pip" && s.playerView.isAttachedToWindow) {
      Rect().takeIf { s.playerView.getGlobalVisibleRect(it) }
    } else {
      null
    }
    return PipRequest(
      aspectWidth = width,
      aspectHeight = size.height,
      sourceRect = source,
      autoEnter = wantsAutoPip(s),
      playing = isEffectivelyPlaying(s),
    )
  }

  /** Keeps the Activity's PiP params (aspect ratio, play/pause action, automatic entry) current. */
  private fun refreshPipParams(s: ActiveSession) {
    if (active !== s || s.closed) return
    val activity = hostActivity(s) ?: return
    if (!s.pipAvailable) {
      disableAutoPip(s)
      return
    }
    val request = pipRequest(s)
    if (request == s.lastPipRequest && s.pipParamsActivity?.get() === activity) return
    s.lastPipRequest = request
    s.pipParamsActivity = WeakReference(activity)
    pipPlatform.setParams(activity, request)
  }

  /** A closed session must not leave automatic PiP entry switched on. */
  private fun disableAutoPip(s: ActiveSession) {
    val last = s.lastPipRequest ?: return
    val activity = s.pipParamsActivity?.get()
    s.lastPipRequest = null
    s.pipParamsActivity = null
    if (last.autoEnter && activity != null && !activity.isDestroyed) {
      pipPlatform.setParams(activity, last.copy(sourceRect = null, autoEnter = false, playing = false))
    }
  }

  /** The view's context is NitroUI's wrapper around the current Activity. */
  private fun activityOf(s: ActiveSession): Activity? {
    var context: Context? = s.hostRef.get()?.context ?: s.playerView.context
    while (context != null) {
      if (context is Activity) return context
      context = (context as? ContextWrapper)?.baseContext
    }
    return null
  }

  private fun hostActivity(s: ActiveSession): Activity? =
    activityOf(s)?.takeIf { !it.isFinishing && !it.isDestroyed }

  /** Interruptions (noisy route, focus loss, closed PiP window) pause like the user did. */
  private fun systemPause(s: ActiveSession) {
    if (active !== s || s.closed) return
    val wasActive = s.userWantsPlay || s.player.playWhenReady || s.player.isPlaying
    s.userWantsPlay = false
    s.player.playWhenReady = false
    s.player.pause()
    s.playerView.keepScreenOn = false
    stopProgressTicks(s)
    if (wasActive) emit(s, type = "state")
  }

  private fun hasAbLoop(s: ActiveSession): Boolean = s.abStartMs != null && s.abEndMs != null

  private fun effectiveAbEndMs(s: ActiveSession, endMs: Long): Long {
    val dur = durationMs(s.player)
    return if (dur > 0L) endMs.coerceAtMost(dur) else endMs
  }

  private fun syncRepeatMode(s: ActiveSession) {
    // When A-B repeat is active, disable ExoPlayer's whole-clip REPEAT_MODE_ONE so reaching the end
    // of the clip loops back to A instead of jumping to 0.
    s.player.repeatMode = if (hasAbLoop(s)) Player.REPEAT_MODE_OFF else if (s.isLooping) Player.REPEAT_MODE_ONE else Player.REPEAT_MODE_OFF
  }

  @androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
  private fun seekForAbLoop(s: ActiveSession, startMs: Long) {
    s.isAbLoopSeek = true
    (s.player as? ExoPlayer)?.setSeekParameters(SeekParameters.EXACT)
    s.player.seekTo(startMs)
  }

  // ---- Helpers ----

  private fun parseOptions(json: String): ParsedOptions {
    if (json.isBlank()) {
      return ParsedOptions(startMs = 0L, autoplay = true, muted = false, loop = false, rate = 1.0)
    }
    val obj = runCatching { JSONObject(json) }.getOrNull()
      ?: throw IllegalArgumentException("Invalid inline video options JSON.")
    val startMs = if (obj.has("startMs")) obj.optDouble("startMs", Double.NaN) else 0.0
    require(startMs.isFinite() && startMs >= 0.0) { "Invalid inline video startMs." }
    val rate = if (obj.has("rate")) obj.optDouble("rate", Double.NaN) else 1.0
    require(rate.isFinite() && rate in 0.25..2.0) { "Invalid inline video playback rate." }
    return ParsedOptions(
      startMs = startMs.toLong(),
      autoplay = obj.optBoolean("autoplay", true),
      muted = obj.optBoolean("muted", false),
      loop = obj.optBoolean("loop", false),
      rate = rate,
    )
  }

  private fun installPlayerListener(s: ActiveSession) {
    val listener = object : Player.Listener {
      override fun onPlaybackStateChanged(playbackState: Int) {
        if (active !== s || s.closed) return
        when (playbackState) {
          Player.STATE_READY -> {
            s.hasEnded = false
            s.userWantsPlay = s.player.playWhenReady
            if (!s.hasEmittedReady) {
              s.hasEmittedReady = true
              emit(s, type = "ready")
            } else {
              emit(s, type = "state")
            }
          }
          Player.STATE_BUFFERING -> {
            s.hasEnded = false
            emit(s, type = "state")
          }
          Player.STATE_ENDED -> {
            val abStart = s.abStartMs
            val abEnd = s.abEndMs
            if (abStart != null && abEnd != null && s.userWantsPlay) {
              s.hasEnded = false
              seekForAbLoop(s, abStart)
              s.player.playWhenReady = true
              s.player.play()
              if (s.progressEnabled) emit(s, type = "state")
            } else if (!s.isLooping) {
              s.hasEnded = true
              s.userWantsPlay = false
              s.playerView.keepScreenOn = false
              stopProgressTicks(s)
              emit(s, type = "state")
            }
          }
          else -> Unit
        }
      }

      override fun onPlayWhenReadyChanged(playWhenReady: Boolean, reason: Int) {
        if (active !== s || s.closed) return
        val changed = s.userWantsPlay != playWhenReady
        s.userWantsPlay = playWhenReady
        if (playWhenReady && s.player.playbackState != Player.STATE_ENDED) {
          s.hasEnded = false
        }
        if (playWhenReady && !s.isMuted) {
          requestAudioFocus(s)
        }
        if (changed) emit(s, type = "state") else refreshPipParams(s)
      }

      override fun onRenderedFirstFrame() {
        if (active !== s || s.closed) return
        if (!s.hasEmittedFirstFrame) {
          s.hasEmittedFirstFrame = true
          emit(s, type = "firstFrame")
        }
      }

      override fun onIsPlayingChanged(isPlaying: Boolean) {
        if (active !== s || s.closed) return
        s.playerView.keepScreenOn = isPlaying
        if (isPlaying) {
          s.hasEnded = false
          s.userWantsPlay = true
          syncTickLoop(s)
        } else {
          stopProgressTicks(s)
        }
        emit(s, type = "state")
      }

      override fun onPlaybackParametersChanged(playbackParameters: PlaybackParameters) {
        if (active !== s || s.closed) return
        val speed = playbackParameters.speed.toDouble()
        if (speed.isFinite() && speed in 0.25..2.0) {
          s.desiredRate = speed
        }
        emit(s, type = "state")
      }

      override fun onPositionDiscontinuity(
        oldPosition: Player.PositionInfo,
        newPosition: Player.PositionInfo,
        reason: Int,
      ) {
        if (active !== s || s.closed) return
        if (reason == Player.DISCONTINUITY_REASON_SEEK) {
          if (s.player.playbackState != Player.STATE_ENDED) {
            s.hasEnded = false
          }
          val reqId = s.pendingSeekRequestId
          s.pendingSeekRequestId = null
          if (reqId != null) {
            s.isAbLoopSeek = false
            emit(s, type = "seeked", requestId = reqId)
          } else if (s.isAbLoopSeek) {
            s.isAbLoopSeek = false
            if (s.progressEnabled) emit(s, type = "state")
          } else {
            emit(s, type = "state")
          }
        } else if (reason == Player.DISCONTINUITY_REASON_AUTO_TRANSITION) {
          s.hasEnded = false
          emit(s, type = "state")
        }
      }

      override fun onVideoSizeChanged(videoSize: VideoSize) {
        if (active !== s || s.closed) return
        refreshPipParams(s)
      }

      override fun onPlayerError(error: PlaybackException) {
        if (active !== s || s.closed) return
        s.hasFailed = true
        s.hasEnded = false
        s.userWantsPlay = false
        s.player.playWhenReady = false
        s.playerView.keepScreenOn = false
        stopProgressTicks(s)
        syncMediaSession(s)
        emit(s, type = "error", code = sanitizeErrorCode(error))
      }
    }
    s.listener = listener
    s.player.addListener(listener)
  }

  private fun installAttachListener(s: ActiveSession, view: PlayerView) {
    val attachListener = object : View.OnAttachStateChangeListener {
      override fun onViewAttachedToWindow(v: View) {
        if (active !== s || s.closed) return
        if (s.player.isPlaying) syncTickLoop(s)
        refreshPipParams(s)
      }

      override fun onViewDetachedFromWindow(v: View) {
        if (active !== s || s.closed) return
        if (s.presentation != "pip") {
          stopProgressTicks(s)
          refreshPipParams(s)
        }
      }
    }
    s.attachListener = attachListener
    view.addOnAttachStateChangeListener(attachListener)

    val layoutListener = View.OnLayoutChangeListener { _, left, top, right, bottom, oldLeft, oldTop, oldRight, oldBottom ->
      if (active !== s || s.closed || s.presentation == "pip") return@OnLayoutChangeListener
      if (left != oldLeft || top != oldTop || right != oldRight || bottom != oldBottom) {
        refreshPipParams(s)
      }
    }
    s.layoutListener = layoutListener
    view.addOnLayoutChangeListener(layoutListener)
  }

  private fun installNoisyReceiver(s: ActiveSession) {
    val receiver = object : BroadcastReceiver() {
      override fun onReceive(context: Context?, intent: Intent?) {
        if (intent?.action != AudioManager.ACTION_AUDIO_BECOMING_NOISY) return
        mainHandler.post { systemPause(s) }
      }
    }
    val filter = IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY)
    runCatching {
      ContextCompat.registerReceiver(s.appContext, receiver, filter, ContextCompat.RECEIVER_NOT_EXPORTED)
      s.noisyReceiver = receiver
    }
  }

  private fun requestAudioFocus(s: ActiveSession) {
    if (s.hasAudioFocus) return
    val audioManager = s.appContext.getSystemService(Context.AUDIO_SERVICE) as? AudioManager ?: return
    if (s.focusRequest != null) {
      abandonAudioFocus(s)
    }
    lateinit var req: AudioFocusRequest
    val focusListener = AudioManager.OnAudioFocusChangeListener { change ->
      if (s.focusRequest !== req) return@OnAudioFocusChangeListener
      if (change == AudioManager.AUDIOFOCUS_LOSS || change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT) {
        mainHandler.post {
          if (s.focusRequest !== req) return@post
          if (change == AudioManager.AUDIOFOCUS_LOSS) abandonAudioFocus(s)
          else s.hasAudioFocus = false
          systemPause(s)
        }
      }
    }
    req = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
      .setAudioAttributes(
        AudioAttributes.Builder()
          .setUsage(AudioAttributes.USAGE_MEDIA)
          .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
          .build(),
      )
      .setOnAudioFocusChangeListener(focusListener, mainHandler)
      .build()
    s.focusRequest = req
    s.hasAudioFocus = audioManager.requestAudioFocus(req) == AudioManager.AUDIOFOCUS_REQUEST_GRANTED
  }

  private fun abandonAudioFocus(s: ActiveSession) {
    if (!s.hasAudioFocus && s.focusRequest == null) return
    val audioManager = s.appContext.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
    if (audioManager != null) {
      s.focusRequest?.let { runCatching { audioManager.abandonAudioFocusRequest(it) } }
    }
    s.focusRequest = null
    s.hasAudioFocus = false
  }

  private fun syncTickLoop(s: ActiveSession) {
    if (s.closed) {
      stopProgressTicks(s)
      return
    }
    val visible = s.playerView.isAttachedToWindow || s.presentation == "pip"
    val needsLoop = s.player.isPlaying && visible && (s.progressEnabled || hasAbLoop(s))
    if (!needsLoop) {
      stopProgressTicks(s)
      return
    }
    if (s.tickRunning) return
    s.tickRunning = true
    val tick = object : Runnable {
      override fun run() {
        if (active !== s || s.closed || !s.tickRunning) return
        val isVisible = s.playerView.isAttachedToWindow || s.presentation == "pip"
        if (!s.player.isPlaying || !isVisible || (!s.progressEnabled && !hasAbLoop(s))) {
          s.tickRunning = false
          return
        }
        val abStart = s.abStartMs
        val abEnd = s.abEndMs
        var nextDelayMs = PROGRESS_TICK_MS
        if (abStart != null && abEnd != null && s.userWantsPlay) {
          val effEnd = effectiveAbEndMs(s, abEnd)
          val pos = positionMs(s.player)
          if (pos >= effEnd) {
            seekForAbLoop(s, abStart)
            mainHandler.postDelayed(this, PROGRESS_TICK_MS)
            return
          }
          val remainingWallMs = ((effEnd - pos) / s.desiredRate.coerceAtLeast(0.25)).toLong()
          if (remainingWallMs < PROGRESS_TICK_MS) {
            nextDelayMs = remainingWallMs.coerceAtLeast(16L)
          }
        }
        if (s.progressEnabled) {
          emit(s, type = "progress")
        }
        mainHandler.postDelayed(this, nextDelayMs)
      }
    }
    s.tickRunnable = tick
    mainHandler.postDelayed(tick, PROGRESS_TICK_MS)
  }

  /**
   * Publishes the session to the system only while it can be heard, like iOS Now Playing: a
   * muted, failed or closed video has no media session or notification.
   */
  private fun syncMediaSession(s: ActiveSession) {
    if (s.closed || s.isMuted || s.hasFailed) {
      releaseMediaSession(s)
      return
    }
    if (s.mediaSession != null) return
    s.mediaSession = runCatching { mediaSessionBinder.bind(s.appContext, s.player, s.title) }.getOrNull()
  }

  private fun releaseMediaSession(s: ActiveSession) {
    val session = s.mediaSession ?: return
    s.mediaSession = null
    runCatching { session.release() }
  }

  private fun stopProgressTicks(s: ActiveSession) {
    s.tickRunning = false
    s.tickRunnable?.let { mainHandler.removeCallbacks(it) }
    s.tickRunnable = null
  }

  private fun teardown(s: ActiveSession, emitClosed: Boolean) {
    if (s.closed) return
    s.closed = true

    leavePictureInPicture(s, restoreInline = false)
    s.resumeFullscreenAfterPip = false
    if (s.presentation != "inline") s.presentation = "inline"
    disableAutoPip(s)

    stopProgressTicks(s)
    releaseMediaSession(s)
    s.playerView.keepScreenOn = false

    s.noisyReceiver?.let { receiver ->
      runCatching { s.appContext.unregisterReceiver(receiver) }
    }
    s.noisyReceiver = null
    abandonAudioFocus(s)

    s.listener?.let { s.player.removeListener(it) }
    s.listener = null

    s.attachListener?.let { s.playerView.removeOnAttachStateChangeListener(it) }
    s.attachListener = null
    s.layoutListener?.let { s.playerView.removeOnLayoutChangeListener(it) }
    s.layoutListener = null

    s.player.playWhenReady = false
    runCatching { s.player.pause() }

    if (emitClosed) {
      emit(s, type = "closed", forcedState = "paused")
    }

    s.playerView.player = null
    (s.playerView.parent as? ViewGroup)?.removeView(s.playerView)
    s.player.release()
  }

  /** The video with its title, which the media session shows on Bluetooth, car and watch screens. */
  internal fun mediaItem(context: Context, uri: android.net.Uri, title: String): MediaItem =
    MediaItem.Builder()
      .setUri(uri)
      .setMediaMetadata(MediaMetadata.Builder().setTitle(title.ifEmpty { L10n.text(context, R.string.suzaku_video_title) }).build())
      .build()

  private fun durationMs(player: Player): Long {
    val d = player.duration
    return if (d != C.TIME_UNSET && d > 0L) d else 0L
  }

  private fun positionMs(player: Player): Long {
    val p = player.currentPosition
    return if (p != C.TIME_UNSET && p >= 0L) p else 0L
  }

  private fun bufferedToMs(player: Player, durationMs: Long): Long {
    val b = player.bufferedPosition
    if (b == C.TIME_UNSET || b < 0L) return 0L
    return if (durationMs > 0L) b.coerceAtMost(durationMs) else b
  }

  private fun isSeekable(player: Player): Boolean {
    val d = durationMs(player)
    return d > 0L && player.isCurrentMediaItemSeekable
  }

  private fun playbackState(s: ActiveSession): String = when {
    s.hasFailed -> "failed"
    s.hasEnded || s.player.playbackState == Player.STATE_ENDED -> "ended"
    !s.hasEmittedReady && s.player.playbackState != Player.STATE_READY -> "loading"
    s.player.playbackState == Player.STATE_BUFFERING && s.player.playWhenReady -> "buffering"
    s.player.isPlaying -> "playing"
    else -> "paused"
  }

  private fun sanitizeErrorCode(error: PlaybackException): String = when (error.errorCode) {
    PlaybackException.ERROR_CODE_IO_NETWORK_CONNECTION_FAILED,
    PlaybackException.ERROR_CODE_IO_NETWORK_CONNECTION_TIMEOUT,
    PlaybackException.ERROR_CODE_IO_BAD_HTTP_STATUS,
    PlaybackException.ERROR_CODE_IO_CLEARTEXT_NOT_PERMITTED,
    PlaybackException.ERROR_CODE_IO_UNSPECIFIED -> "network_error"

    PlaybackException.ERROR_CODE_IO_FILE_NOT_FOUND,
    PlaybackException.ERROR_CODE_IO_NO_PERMISSION,
    PlaybackException.ERROR_CODE_IO_READ_POSITION_OUT_OF_RANGE -> "source_unavailable"

    PlaybackException.ERROR_CODE_DECODER_INIT_FAILED,
    PlaybackException.ERROR_CODE_DECODING_FAILED,
    PlaybackException.ERROR_CODE_DECODING_FORMAT_EXCEEDS_CAPABILITIES,
    PlaybackException.ERROR_CODE_DECODING_FORMAT_UNSUPPORTED,
    PlaybackException.ERROR_CODE_PARSING_CONTAINER_MALFORMED,
    PlaybackException.ERROR_CODE_PARSING_CONTAINER_UNSUPPORTED -> "decode_error"

    else -> "playback_error"
  }

  private fun emit(
    s: ActiveSession,
    type: String,
    forcedState: String? = null,
    requestId: Int? = null,
    code: String? = null,
  ) {
    s.seq += 1
    val dur = durationMs(s.player)
    val pos = positionMs(s.player)
    val buffered = bufferedToMs(s.player, dur)
    val state = forcedState ?: playbackState(s)
    // Progress ticks reuse the last answer; state changes re-check (the user may turn PiP off in Settings).
    if (type != "progress" && type != "closed") {
      s.pipAvailable = hostActivity(s)?.let { pipPlatform.isAvailable(it) } ?: false
    }

    val body = JSONObject()
      .put("v", 1)
      .put("session", s.sessionId)
      .put("seq", s.seq)
      .put("type", type)
      .put("state", state)
      .put("positionMs", pos)
      .put("durationMs", dur)
      .put("bufferedToMs", buffered)
      .put("seekable", isSeekable(s.player))
      .put("rate", s.desiredRate)
      .put("muted", s.isMuted)
      .put("loop", s.isLooping)
      .put("wall", System.currentTimeMillis())
      .put("canPip", canPip(s))
      .put("presentation", s.presentation)
    if (requestId != null) body.put("requestId", requestId)
    if (code != null) body.put("code", code)
    s.eventCallback.callAndForget(body.toString())
    if (type != "progress" && type != "closed") refreshPipParams(s)
  }
}
