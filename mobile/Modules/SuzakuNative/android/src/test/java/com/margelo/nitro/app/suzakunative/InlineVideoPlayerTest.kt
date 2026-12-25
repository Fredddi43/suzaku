package com.margelo.nitro.app.suzakunative

import android.app.Activity
import android.app.AppOpsManager
import android.content.Intent
import android.content.pm.PackageManager
import android.media.AudioManager
import android.os.Looper
import android.util.Rational
import android.view.TextureView
import android.view.ViewGroup
import android.widget.FrameLayout
import androidx.activity.ComponentActivity
import androidx.media3.common.C
import androidx.media3.common.PlaybackException
import androidx.media3.common.PlaybackParameters
import androidx.media3.common.Player
import androidx.media3.common.VideoSize
import androidx.media3.ui.PlayerView
import com.margelo.nitro.core.Callback
import java.io.File
import java.lang.reflect.Proxy
import java.time.Duration
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
@LooperMode(LooperMode.Mode.PAUSED)
class InlineVideoPlayerTest {
  private val controller = Robolectric.buildActivity(ComponentActivity::class.java)
  private val activity = controller.get()
  private val main = shadowOf(Looper.getMainLooper())

  @Before fun setup() {
    controller.setup()
    SuzakuNativeModule.initialize(activity)
    InlineVideoPlayer.resetForTests()
    // The fake player is a bare proxy; keep the real Media3 session away from it.
    InlineVideoPlayer.mediaSessionBinder = InlineMediaSessionBinder { _, _, _ -> null }
  }

  @After fun cleanup() {
    InlineVideoPlayer.resetForTests()
    if (!activity.isDestroyed) controller.pause().stop().destroy()
    main.idle()
  }

  private class FakePipPlatform(
    var available: Boolean = true,
    var enterResult: Boolean = true,
  ) : PipPlatform {
    val paramsHistory = mutableListOf<PipRequest>()
    val enterRequests = mutableListOf<PipRequest>()
    var expandCount = 0

    override fun isAvailable(activity: Activity): Boolean = available

    override fun setParams(activity: Activity, request: PipRequest) {
      paramsHistory += request
    }

    override fun enter(activity: Activity, request: PipRequest): Boolean {
      enterRequests += request
      return enterResult
    }

    override fun expand(activity: Activity) {
      expandCount += 1
    }
  }

  private class FakePlayerHarness {
    val listeners = mutableListOf<Player.Listener>()
    var playbackState: Int = Player.STATE_IDLE
    var playWhenReady: Boolean = false
    var playing: Boolean = false
    var durationMs: Long = 30_000L
    var positionMs: Long = 0L
    var bufferedMs: Long = 10_000L
    var seekable: Boolean = true
    var volume: Float = 1f
    var repeatMode: Int = Player.REPEAT_MODE_OFF
    var speed: Float = 1f
    var videoSize: VideoSize = VideoSize.UNKNOWN
    var releaseCount: Int = 0
    var lastMediaUri: String? = null
    var lastStartMs: Long = 0L
    var lastTitle: String? = null

    val player: Player = Proxy.newProxyInstance(
      Player::class.java.classLoader,
      arrayOf(Player::class.java),
    ) { _, method, args ->
      when (method.name) {
        "addListener" -> {
          listeners += args[0] as Player.Listener
          null
        }
        "removeListener" -> {
          listeners -= args[0] as Player.Listener
          null
        }
        "getPlaybackState" -> playbackState
        "getApplicationLooper" -> Looper.getMainLooper()
        "getPlayWhenReady" -> playWhenReady
        "setPlayWhenReady" -> {
          val next = args[0] as Boolean
          val changed = playWhenReady != next
          playWhenReady = next
          playing = playWhenReady && playbackState == Player.STATE_READY
          if (changed) {
            listeners.toList().forEach {
              it.onPlayWhenReadyChanged(playWhenReady, Player.PLAY_WHEN_READY_CHANGE_REASON_USER_REQUEST)
            }
          }
          null
        }
        "isPlaying" -> playing
        "getDuration" -> durationMs
        "getCurrentPosition" -> positionMs
        "getBufferedPosition" -> bufferedMs
        "isCurrentMediaItemSeekable" -> seekable
        "getVolume" -> volume
        "setVolume" -> {
          volume = args[0] as Float
          null
        }
        "getRepeatMode" -> repeatMode
        "setRepeatMode" -> {
          repeatMode = args[0] as Int
          null
        }
        "getPlaybackParameters" -> PlaybackParameters(speed)
        "setPlaybackSpeed" -> {
          speed = args[0] as Float
          listeners.toList().forEach { it.onPlaybackParametersChanged(PlaybackParameters(speed)) }
          null
        }
        "setMediaItem" -> {
          val item = args[0] as androidx.media3.common.MediaItem
          lastMediaUri = item.localConfiguration?.uri?.toString()
          lastTitle = item.mediaMetadata.title?.toString()
          if (args.size > 1) {
            lastStartMs = args[1] as Long
            positionMs = lastStartMs
          }
          null
        }
        "prepare" -> {
          playbackState = Player.STATE_BUFFERING
          null
        }
        "play" -> {
          val changed = !playWhenReady
          playWhenReady = true
          if (changed) {
            listeners.toList().forEach {
              it.onPlayWhenReadyChanged(true, Player.PLAY_WHEN_READY_CHANGE_REASON_USER_REQUEST)
            }
          }
          if (playbackState == Player.STATE_READY && !playing) {
            playing = true
            listeners.toList().forEach { it.onIsPlayingChanged(true) }
          }
          null
        }
        "pause" -> {
          val changed = playWhenReady
          playWhenReady = false
          val was = playing
          playing = false
          if (changed) {
            listeners.toList().forEach {
              it.onPlayWhenReadyChanged(false, Player.PLAY_WHEN_READY_CHANGE_REASON_USER_REQUEST)
            }
          }
          if (was) listeners.toList().forEach { it.onIsPlayingChanged(false) }
          null
        }
        "seekTo" -> {
          val target = (args.last() as Long).coerceAtLeast(0L)
          val oldPos = positionMs
          positionMs = target
          val empty = Player.PositionInfo(null, 0, null, null, 0, oldPos, oldPos, C.INDEX_UNSET, C.INDEX_UNSET)
          val next = Player.PositionInfo(null, 0, null, null, 0, target, target, C.INDEX_UNSET, C.INDEX_UNSET)
          listeners.toList().forEach { it.onPositionDiscontinuity(empty, next, Player.DISCONTINUITY_REASON_SEEK) }
          null
        }
        "release" -> {
          releaseCount += 1
          playing = false
          null
        }
        "isCommandAvailable" -> false
        "getAvailableCommands" -> Player.Commands.EMPTY
        "getCurrentTracks" -> androidx.media3.common.Tracks.EMPTY
        "getVideoSize" -> videoSize
        "getCurrentCues" -> androidx.media3.common.text.CueGroup.EMPTY_TIME_ZERO
        "getCurrentTimeline" -> androidx.media3.common.Timeline.EMPTY
        "clearVideoSurface", "clearVideoSurfaceView", "clearVideoTextureView",
        "setVideoSurfaceView", "setVideoTextureView", "setVideoSurface" -> null
        "equals" -> false
        "hashCode" -> System.identityHashCode(this)
        "toString" -> "FakePlayer"
        else -> null
      }
    } as Player

    fun fireReady() {
      playbackState = Player.STATE_READY
      playing = playWhenReady
      listeners.toList().forEach { it.onPlaybackStateChanged(Player.STATE_READY) }
      if (playing) listeners.toList().forEach { it.onIsPlayingChanged(true) }
    }

    fun fireFirstFrame() {
      listeners.toList().forEach { it.onRenderedFirstFrame() }
    }

    fun fireEnded() {
      playbackState = Player.STATE_ENDED
      playing = false
      listeners.toList().forEach { it.onPlaybackStateChanged(Player.STATE_ENDED) }
    }

    fun fireError(code: Int) {
      playing = false
      listeners.toList().forEach {
        it.onPlayerError(PlaybackException("boom", null, code))
      }
    }

    fun fireVideoSize(width: Int, height: Int, pixelWidthHeightRatio: Float = 1f) {
      videoSize = VideoSize(width, height, pixelWidthHeightRatio)
      listeners.toList().forEach { it.onVideoSizeChanged(videoSize) }
    }
  }

  private class FakeMediaSessions : InlineMediaSessionBinder {
    val bound = mutableListOf<Pair<Player, String>>()
    var released = 0
    val live: Int get() = bound.size - released

    override fun bind(context: android.content.Context, player: Player, title: String): InlineMediaSessionHandle {
      bound += player to title
      return InlineMediaSessionHandle { released += 1 }
    }
  }

  @Test fun mountCarriesTheTitleAndPlayReloadsAPlayerStoppedFromOutside() {
    val host = FrameLayout(activity)
    activity.setContentView(host)
    main.idle()
    val harness = FakePlayerHarness()
    InlineVideoPlayer.playerFactory = { _, _ -> harness.player }
    val noop = Callback.native { _: String -> }
    assertTrue(
      InlineVideoPlayer.mount(
        host, "t1", "https://desktop.local:47120/api/item/original?id=v", "t", "clip.mp4",
        """{"autoplay":false,"muted":false}""", noop,
      ),
    )
    // The session reads the title from the media item (Bluetooth, car and watch screens).
    assertEquals("clip.mp4", harness.lastTitle)

    harness.fireReady()
    // A remote stop leaves the player idle; play prepares it again instead of doing nothing.
    harness.playbackState = Player.STATE_IDLE
    assertTrue(InlineVideoPlayer.control("t1", """{"op":"play"}"""))
    assertEquals(Player.STATE_BUFFERING, harness.playbackState)
    assertTrue(harness.playWhenReady)

    InlineVideoPlayer.unmount("t1")
    assertTrue(
      InlineVideoPlayer.mount(
        host, "t2", "https://desktop.local:47120/api/item/original?id=w", "t", "",
        """{"autoplay":false,"muted":true}""", noop,
      ),
    )
    assertEquals("Suzaku Video", harness.lastTitle)
  }

  @Test fun progressTicksRunAtTenHertzWhilePlaying() {
    val host = FrameLayout(activity)
    activity.setContentView(host)
    main.idle()
    val harness = FakePlayerHarness()
    InlineVideoPlayer.playerFactory = { _, _ -> harness.player }
    InlineVideoPlayer.mediaSessionBinder = FakeMediaSessions()
    val events = mutableListOf<JSONObject>()
    assertTrue(
      InlineVideoPlayer.mount(
        host, "tick", "https://desktop.local:47120/api/item/original?id=v", "t", "clip",
        """{"autoplay":true,"muted":true}""",
        Callback.native { json: String -> events += JSONObject(json) },
      ),
    )
    harness.fireReady()
    events.clear()
    main.idleFor(Duration.ofMillis(1_000))
    val ticks = events.count { it.getString("type") == "progress" }
    assertTrue("expected about 10 progress ticks in 1 s, got $ticks", ticks in 9..11)
  }

  @Test fun mediaSessionFollowsMuteAndEndsWithTheInlineSession() {
    val host = FrameLayout(activity)
    activity.setContentView(host)
    main.idle()
    val harness = FakePlayerHarness()
    val sessions = FakeMediaSessions()
    InlineVideoPlayer.playerFactory = { _, _ -> harness.player }
    InlineVideoPlayer.mediaSessionBinder = sessions
    val noop = Callback.native { _: String -> }

    // Muted: nothing is published, like iOS Now Playing.
    assertTrue(
      InlineVideoPlayer.mount(
        host, "m1", "https://desktop.local:47120/api/item/original?id=v", "t", "clip.mp4",
        """{"autoplay":true,"muted":true}""", noop,
      ),
    )
    assertEquals(0, sessions.bound.size)

    // Unmuting publishes one session for this player and title; repeating it does not add one.
    assertTrue(InlineVideoPlayer.control("m1", """{"op":"mute","value":false}"""))
    assertTrue(InlineVideoPlayer.control("m1", """{"op":"mute","value":false}"""))
    assertEquals(1, sessions.bound.size)
    assertSame(harness.player, sessions.bound.single().first)
    assertEquals("clip.mp4", sessions.bound.single().second)
    assertEquals(1, sessions.live)

    // Muting withdraws it; unmuting publishes a fresh one.
    assertTrue(InlineVideoPlayer.control("m1", """{"op":"mute","value":true}"""))
    assertEquals(0, sessions.live)
    assertTrue(InlineVideoPlayer.control("m1", """{"op":"mute","value":false}"""))
    assertEquals(2, sessions.bound.size)
    assertEquals(1, sessions.live)

    // A playback error withdraws it.
    harness.fireError(PlaybackException.ERROR_CODE_DECODING_FAILED)
    assertEquals(0, sessions.live)

    // An unmuted mount publishes at once; unmount releases it.
    assertTrue(
      InlineVideoPlayer.mount(
        host, "m2", "https://desktop.local:47120/api/item/original?id=w", "t", "",
        """{"autoplay":false,"muted":false}""", noop,
      ),
    )
    assertEquals(3, sessions.bound.size)
    assertEquals(1, sessions.live)
    assertTrue(InlineVideoPlayer.unmount("m2"))
    assertEquals(0, sessions.live)
  }

  @Test fun inflatesTextureBackedPlayerViewAndDrivesLifecycleControlsAndSingleRelease() {
    val host = FrameLayout(activity)
    activity.setContentView(host)
    main.idle()

    val harness = FakePlayerHarness()
    var capturedToken: String? = null
    InlineVideoPlayer.playerFactory = { _, token ->
      capturedToken = token
      harness.player
    }

    val events = mutableListOf<JSONObject>()
    val mounted = InlineVideoPlayer.mount(
      host = host,
      session = "s1",
      url = "https://desktop.local:47120/api/item/original?id=vid1",
      bearerToken = "tok-123",
      title = "clip.mp4",
      optionsJson = """{"startMs":500,"autoplay":true,"muted":true,"loop":false,"rate":1.25}""",
      event = Callback.native { json: String -> events += JSONObject(json) },
    )
    assertTrue(mounted)
    assertEquals("tok-123", capturedToken)
    assertEquals(1, host.childCount)
    val playerView = host.getChildAt(0) as PlayerView
    assertFalse(playerView.useController)
    assertFalse(playerView.isClickable)
    assertFalse(playerView.isFocusable)
    assertTrue("Expected texture_view surface", playerView.videoSurfaceView is TextureView)

    // Ready + first frame + 10 Hz progress tick while playing.
    harness.fireReady()
    harness.fireFirstFrame()
    harness.positionMs = 1500L
    main.idleFor(Duration.ofMillis(InlineVideoPlayer.PROGRESS_TICK_MS))

    assertTrue(events.any { it.getString("type") == "ready" && it.getInt("durationMs") == 30_000 })
    assertTrue(events.any { it.getString("type") == "firstFrame" })
    assertTrue(events.any { it.getString("type") == "progress" && it.getInt("positionMs") == 1500 })

    // Pause emits state with final position and halts progress ticks.
    harness.positionMs = 1800L
    assertTrue(InlineVideoPlayer.control("s1", """{"op":"pause"}"""))
    assertEquals("paused", events.last().getString("state"))
    assertEquals(1800, events.last().getInt("positionMs"))
    val countAfterPause = events.size
    main.idleFor(Duration.ofMillis(600))
    assertEquals(countAfterPause, events.size)

    // Seek emits seeked with matching requestId.
    assertTrue(InlineVideoPlayer.control("s1", """{"op":"seek","ms":12000,"exact":true,"requestId":9}"""))
    assertEquals("seeked", events.last().getString("type"))
    assertEquals(9, events.last().getInt("requestId"))
    assertEquals(12_000, events.last().getInt("positionMs"))

    // Rate, mute, loop, and PiP refusal when the platform does not support PiP.
    assertTrue(InlineVideoPlayer.control("s1", """{"op":"rate","value":1.5}"""))
    assertEquals(1.5, harness.speed.toDouble(), 0.001)
    assertTrue(InlineVideoPlayer.control("s1", """{"op":"mute","value":false}"""))
    assertEquals(1f, harness.volume, 0.001f)
    assertTrue(InlineVideoPlayer.control("s1", """{"op":"loop","value":true}"""))
    assertEquals(Player.REPEAT_MODE_ONE, harness.repeatMode)
    assertFalse(events.last().getBoolean("canPip"))
    assertFalse(InlineVideoPlayer.control("s1", """{"op":"pip","value":true}"""))
    assertTrue(InlineVideoPlayer.control("s1", """{"op":"pip","value":false}"""))

    // Stale session control & unmount return false.
    assertFalse(InlineVideoPlayer.control("stale", """{"op":"play"}"""))
    assertFalse(InlineVideoPlayer.unmount("stale"))

    // Unmount emits exactly one closed event, removes view, and releases player exactly once.
    assertTrue(InlineVideoPlayer.unmount("s1"))
    assertFalse(InlineVideoPlayer.unmount("s1"))
    assertEquals(1, harness.releaseCount)
    assertEquals(0, host.childCount)
    assertEquals(1, events.count { it.getString("type") == "closed" })
    assertEquals("closed", events.last().getString("type"))
    // Sequence numbers are strictly increasing.
    val seqs = events.map { it.getInt("seq") }
    assertEquals(seqs, seqs.sorted().distinct())
  }

  @Test fun replacingSessionClosesOldExactlyOnceAndUnifiedFullscreenKeepsSamePlayerWithoutRelease() {
    val host = FrameLayout(activity)
    activity.setContentView(host)
    main.idle()

    val first = FakePlayerHarness()
    val second = FakePlayerHarness()
    var nextIndex = 0
    InlineVideoPlayer.playerFactory = { _, _ -> if (nextIndex++ == 0) first.player else second.player }

    val firstEvents = mutableListOf<JSONObject>()
    val secondEvents = mutableListOf<JSONObject>()

    assertTrue(
      InlineVideoPlayer.mount(
        host, "s1", "https://example.test/1.mp4", "", "1.mp4", "{}",
        Callback.native { json: String -> firstEvents += JSONObject(json) },
      ),
    )
    val playerView = host.getChildAt(0) as PlayerView

    // Unified fullscreen switches presentation on the same player and PlayerView with zero release or handoff.
    assertTrue(InlineVideoPlayer.control("s1", """{"op":"fullscreen","value":true}"""))
    assertEquals("fullscreen", firstEvents.last().getString("presentation"))
    assertSame(first.player, playerView.player)
    assertEquals(0, first.releaseCount)

    assertTrue(InlineVideoPlayer.control("s1", """{"op":"fullscreen","value":false}"""))
    assertEquals("inline", firstEvents.last().getString("presentation"))
    assertSame(first.player, playerView.player)
    assertEquals(0, first.releaseCount)

    // Replacing s1 with s2 releases s1 exactly once and emits single closed on s1.
    assertTrue(
      InlineVideoPlayer.mount(
        host, "s2", "https://example.test/2.mp4", "", "2.mp4", "{}",
        Callback.native { json: String -> secondEvents += JSONObject(json) },
      ),
    )
    assertEquals(1, first.releaseCount)
    assertEquals(1, firstEvents.count { it.getString("type") == "closed" })
    assertEquals(0, second.releaseCount)
    assertEquals(1, host.childCount)
  }

  @Test fun noisyRoutePausesPlaybackAndErrorsEmitSanitizedCodeAndRecreationRestoresState() {
    val host = FrameLayout(activity)
    activity.setContentView(host)
    main.idle()

    val first = FakePlayerHarness()
    val restored = FakePlayerHarness()
    var count = 0
    InlineVideoPlayer.playerFactory = { _, _ -> if (count++ == 0) first.player else restored.player }

    val events = mutableListOf<JSONObject>()
    assertTrue(
      InlineVideoPlayer.mount(
        host, "s1", "https://example.test/clip.mp4", "", "clip.mp4", """{"autoplay":true}""",
        Callback.native { json: String -> events += JSONObject(json) },
      ),
    )
    first.fireReady()
    assertTrue(first.playing)

    // Headphone disconnect pauses playback.
    activity.sendBroadcast(Intent(AudioManager.ACTION_AUDIO_BECOMING_NOISY))
    main.idle()
    assertFalse(first.playing)
    assertEquals("paused", events.last().getString("state"))

    // Play again, advance position, simulate configuration-change Activity replacement.
    assertTrue(InlineVideoPlayer.control("s1", """{"op":"play"}"""))
    first.positionMs = 9500L
    InlineVideoPlayer.onActivityReplaced(changingConfigurations = true)
    assertEquals(1, first.releaseCount)
    // Remounting the same session after recreation restores remembered position and intent.
    val newHost = FrameLayout(activity)
    assertTrue(
      InlineVideoPlayer.mount(
        newHost, "s1", "https://example.test/clip.mp4", "", "clip.mp4", """{"startMs":0,"autoplay":false}""",
        Callback.native { json: String -> events += JSONObject(json) },
      ),
    )
    assertEquals(9500L, restored.lastStartMs)
    assertTrue(restored.playWhenReady)

    // Decode failure reports sanitized code and never labels stream as ended.
    restored.fireError(PlaybackException.ERROR_CODE_DECODING_FAILED)
    assertEquals("error", events.last().getString("type"))
    assertEquals("failed", events.last().getString("state"))
    assertEquals("decode_error", events.last().getString("code"))
  }

  @Test fun rejectsFileOutsideOfflineCacheAndStripsTokenForLocalCacheFile() {
    val host = FrameLayout(activity)
    activity.setContentView(host)
    main.idle()

    var capturedToken: String? = null
    val harness = FakePlayerHarness()
    InlineVideoPlayer.playerFactory = { _, token ->
      capturedToken = token
      harness.player
    }

    assertThrows(IllegalArgumentException::class.java) {
      InlineVideoPlayer.mount(
        host, "s-bad", "file:///etc/passwd", "secret", "x.mp4", "{}",
        Callback.native { _: String -> },
      )
    }

    val cached = OfflineCache.file("videos/clip.mp4")
    OfflineCache.ensureParent(cached)
    cached.writeBytes(byteArrayOf(0, 1, 2, 3))
    assertTrue(
      InlineVideoPlayer.mount(
        host, "s-local", "file://${cached.absolutePath}", "should-be-stripped", "clip.mp4", "{}",
        Callback.native { _: String -> },
      ),
    )
    assertEquals("", capturedToken)
  }

  @Test fun dynamicCanPipManualOverlayToggleAndExpandToInline() {
    val host = FrameLayout(activity)
    activity.setContentView(host)
    main.idle()

    val harness = FakePlayerHarness()
    val pip = FakePipPlatform(available = true)
    InlineVideoPlayer.playerFactory = { _, _ -> harness.player }
    InlineVideoPlayer.pipPlatform = pip

    val events = mutableListOf<JSONObject>()
    assertTrue(
      InlineVideoPlayer.mount(
        host, "s-pip", "https://example.test/pip.mp4", "", "pip.mp4", """{"autoplay":true}""",
        Callback.native { json: String -> events += JSONObject(json) },
      ),
    )
    // Not ready yet: canPip stays false and manual PiP is rejected.
    assertFalse(events.last().getBoolean("canPip"))
    assertFalse(InlineVideoPlayer.control("s-pip", """{"op":"pip","value":true}"""))

    // Once ready, canPip becomes true and auto-enter PiP params are published.
    harness.fireVideoSize(1920, 1080)
    harness.fireReady()
    assertTrue(events.last().getBoolean("canPip"))
    assertTrue(pip.paramsHistory.last().autoEnter)
    assertEquals(1920, pip.paramsHistory.last().aspectWidth)
    assertEquals(1080, pip.paramsHistory.last().aspectHeight)
    assertTrue(pip.paramsHistory.last().playing)

    // Manual PiP installs a full-window PlayerView overlay on decorView and switches the player.
    val decor = activity.window.decorView as ViewGroup
    val inlineView = host.getChildAt(0) as PlayerView
    val beforeDecorChildren = decor.childCount
    assertTrue(InlineVideoPlayer.control("s-pip", """{"op":"pip","value":true}"""))
    assertEquals(1, pip.enterRequests.size)
    assertEquals(beforeDecorChildren + 1, decor.childCount)
    val overlay = decor.getChildAt(decor.childCount - 1) as PlayerView
    assertSame(harness.player, overlay.player)
    assertNull(inlineView.player)

    // Fullscreen cannot open while PiP entry is pending or active.
    assertFalse(InlineVideoPlayer.control("s-pip", """{"op":"fullscreen","value":true}"""))

    // Mode change confirms PiP presentation and keeps progress ticks alive.
    VideoPictureInPicture.onPictureInPictureModeChanged(activity, true)
    assertEquals("presentation", events.last().getString("type"))
    assertEquals("pip", events.last().getString("presentation"))
    assertFalse(InlineVideoPlayer.control("s-pip", """{"op":"fullscreen","value":true}"""))

    // RemoteAction broadcast toggles pause and play and updates PiP action state.
    activity.sendBroadcast(Intent(SystemPipPlatform.ACTION_TOGGLE).setPackage(activity.packageName))
    main.idle()
    assertFalse(harness.playing)
    assertEquals("paused", events.last().getString("state"))
    assertFalse(pip.paramsHistory.last().playing)

    activity.sendBroadcast(Intent(SystemPipPlatform.ACTION_TOGGLE).setPackage(activity.packageName))
    main.idle()
    assertTrue(harness.playing)
    assertEquals("playing", events.last().getString("state"))
    assertTrue(pip.paramsHistory.last().playing)

    // pip:false asks the platform to expand; exit callback removes overlay and restores inline view.
    assertTrue(InlineVideoPlayer.control("s-pip", """{"op":"pip","value":false}"""))
    assertEquals(1, pip.expandCount)
    VideoPictureInPicture.onPictureInPictureModeChanged(activity, false)
    assertEquals(beforeDecorChildren, decor.childCount)
    assertSame(harness.player, inlineView.player)
    assertEquals("presentation", events.last().getString("type"))
    assertEquals("inline", events.last().getString("presentation"))
    assertTrue(harness.playing)
    assertEquals(0, harness.releaseCount)

    // Unmount turns off autoEnter so leaving the app later cannot enter PiP.
    assertTrue(InlineVideoPlayer.unmount("s-pip"))
    assertFalse(pip.paramsHistory.last().autoEnter)
  }

  @Test fun pipDismissalPausesPlaybackAndFailedEntryRollsBack() {
    val host = FrameLayout(activity)
    activity.setContentView(host)
    main.idle()

    val harness = FakePlayerHarness()
    val pip = FakePipPlatform(available = true, enterResult = false)
    InlineVideoPlayer.playerFactory = { _, _ -> harness.player }
    InlineVideoPlayer.pipPlatform = pip

    val events = mutableListOf<JSONObject>()
    assertTrue(
      InlineVideoPlayer.mount(
        host, "s-dismiss", "https://example.test/d.mp4", "", "d.mp4", """{"autoplay":true}""",
        Callback.native { json: String -> events += JSONObject(json) },
      ),
    )
    harness.fireReady()

    val decor = activity.window.decorView as ViewGroup
    val inlineView = host.getChildAt(0) as PlayerView
    val beforeDecorChildren = decor.childCount

    // Failed PiP entry rolls back overlay and restores the player to the inline view.
    assertFalse(InlineVideoPlayer.control("s-dismiss", """{"op":"pip","value":true}"""))
    assertEquals(beforeDecorChildren, decor.childCount)
    assertSame(harness.player, inlineView.player)
    assertEquals("inline", events.last().getString("presentation"))

    // Enter PiP cleanly, then simulate the user closing the PiP window (ON_STOP then mode change).
    pip.enterResult = true
    assertTrue(InlineVideoPlayer.control("s-dismiss", """{"op":"pip","value":true}"""))
    VideoPictureInPicture.onPictureInPictureModeChanged(activity, true)
    assertEquals("pip", events.last().getString("presentation"))

    val beforeStop = events.size
    controller.pause().stop()
    VideoPictureInPicture.onPictureInPictureModeChanged(activity, false)
    assertFalse(harness.playing)
    assertEquals(beforeDecorChildren, decor.childCount)
    assertSame(harness.player, inlineView.player)
    val afterStop = events.drop(beforeStop)
    assertEquals(1, afterStop.count { it.getString("type") == "state" && it.getString("state") == "paused" })
    assertTrue(afterStop.any { it.getString("type") == "presentation" && it.getString("presentation") == "inline" })
    assertEquals(0, harness.releaseCount)
  }

  @Test fun fullscreenTransitionsIntoPipAndRestoresFullscreenOnExpand() {
    val host = FrameLayout(activity)
    activity.setContentView(host)
    main.idle()

    val harness = FakePlayerHarness()
    val pip = FakePipPlatform(available = true)
    InlineVideoPlayer.playerFactory = { _, _ -> harness.player }
    InlineVideoPlayer.pipPlatform = pip

    val events = mutableListOf<JSONObject>()
    assertTrue(
      InlineVideoPlayer.mount(
        host, "s-fs-pip", "https://example.test/fs.mp4", "", "fs.mp4", """{"autoplay":true}""",
        Callback.native { json: String -> events += JSONObject(json) },
      ),
    )
    harness.fireReady()

    // Enter unified fullscreen, then simulate Android 12+ automatic PiP entry.
    assertTrue(InlineVideoPlayer.control("s-fs-pip", """{"op":"fullscreen","value":true}"""))
    assertEquals("fullscreen", events.last().getString("presentation"))
    assertTrue(pip.paramsHistory.last().autoEnter)

    VideoPictureInPicture.onPictureInPictureModeChanged(activity, true)
    assertEquals("pip", events.last().getString("presentation"))

    // Expanding PiP restores unified fullscreen without releasing the player.
    VideoPictureInPicture.onPictureInPictureModeChanged(activity, false)
    assertEquals("fullscreen", events.last().getString("presentation"))
    assertEquals(0, harness.releaseCount)

    // Manual PiP from unified fullscreen also restores fullscreen on expand; error disables canPip & autoEnter.
    val beforePip = events.size
    assertTrue(InlineVideoPlayer.control("s-fs-pip", """{"op":"pip","value":true}"""))
    VideoPictureInPicture.onPictureInPictureModeChanged(activity, true)
    val transitionPresentations = events.drop(beforePip)
      .filter { it.getString("type") == "presentation" }
      .map { it.getString("presentation") }
    assertEquals(listOf("pip"), transitionPresentations)
    VideoPictureInPicture.onPictureInPictureModeChanged(activity, false)
    assertEquals("fullscreen", events.last().getString("presentation"))

    harness.fireError(PlaybackException.ERROR_CODE_DECODING_FAILED)
    assertFalse(events.last().getBoolean("canPip"))
    assertFalse(pip.paramsHistory.last().autoEnter)
  }

  @Test
  @Config(sdk = [26])
  fun userLeaveHintTriggersPipOnPreAndroid12OnlyWhenPlaying() {
    val host = FrameLayout(activity)
    activity.setContentView(host)
    main.idle()

    val harness = FakePlayerHarness()
    val pip = FakePipPlatform(available = true)
    InlineVideoPlayer.playerFactory = { _, _ -> harness.player }
    InlineVideoPlayer.pipPlatform = pip

    assertTrue(
      InlineVideoPlayer.mount(
        host, "s-legacy-pip", "https://example.test/old.mp4", "", "old.mp4", """{"autoplay":true}""",
        Callback.native { _: String -> },
      ),
    )
    harness.fireReady()

    // Paused video does not auto-enter PiP on leave.
    assertTrue(InlineVideoPlayer.control("s-legacy-pip", """{"op":"pause"}"""))
    VideoPictureInPicture.onUserLeaveHint(activity)
    assertEquals(0, pip.enterRequests.size)

    // Playing video enters PiP on leave on API 26-30.
    assertTrue(InlineVideoPlayer.control("s-legacy-pip", """{"op":"play"}"""))
    VideoPictureInPicture.onUserLeaveHint(activity)
    assertEquals(1, pip.enterRequests.size)
  }

  @Test fun systemPipPlatformChecksFeatureAppOpsAndClampsAspectRatio() {
    shadowOf(activity.packageManager).setSystemFeature(PackageManager.FEATURE_PICTURE_IN_PICTURE, false)
    assertFalse(SystemPipPlatform.isAvailable(activity))

    shadowOf(activity.packageManager).setSystemFeature(PackageManager.FEATURE_PICTURE_IN_PICTURE, true)
    assertTrue(SystemPipPlatform.isAvailable(activity))

    val appOps = activity.getSystemService(AppOpsManager::class.java)
    shadowOf(appOps).setMode(
      AppOpsManager.OPSTR_PICTURE_IN_PICTURE,
      android.os.Process.myUid(),
      activity.packageName,
      AppOpsManager.MODE_IGNORED,
    )
    assertFalse(SystemPipPlatform.isAvailable(activity))

    assertEquals(Rational(16, 9), SystemPipPlatform.aspect(0, 0))
    assertEquals(Rational(1920, 1080), SystemPipPlatform.aspect(1920, 1080))
    assertEquals(Rational(239, 100), SystemPipPlatform.aspect(4000, 1000))
    assertEquals(Rational(100, 239), SystemPipPlatform.aspect(1000, 4000))
  }

  @Test fun progressCommandPausesTicksWhenHiddenAndEmitsSnapshotOnResume() {
    val host = FrameLayout(activity)
    activity.setContentView(host)
    main.idle()

    val harness = FakePlayerHarness()
    InlineVideoPlayer.playerFactory = { _, _ -> harness.player }
    val events = mutableListOf<JSONObject>()
    assertTrue(
      InlineVideoPlayer.mount(
        host, "s-prog", "https://example.test/p.mp4", "", "p.mp4", """{"autoplay":true,"muted":true}""",
        Callback.native { json: String -> events += JSONObject(json) },
      ),
    )
    harness.fireReady()
    val playerView = host.getChildAt(0) as PlayerView
    assertTrue(playerView.keepScreenOn)

    // Disable progress ticks (hidden chrome): zero JS progress events emitted over 1 second.
    events.clear()
    assertTrue(InlineVideoPlayer.control("s-prog", """{"op":"progress","value":false}"""))
    harness.positionMs = 4_200L
    main.idleFor(Duration.ofMillis(1_000))
    assertEquals(0, events.size)

    // Re-enabling progress immediately emits a fresh snapshot with live position and resumes 10 Hz ticks.
    assertTrue(InlineVideoPlayer.control("s-prog", """{"op":"progress","value":true}"""))
    assertEquals(1, events.size)
    assertEquals("progress", events.last().getString("type"))
    assertEquals(4_200, events.last().getInt("positionMs"))
    main.idleFor(Duration.ofMillis(500))
    assertTrue(events.count { it.getString("type") == "progress" } >= 5)

    // Pausing clears keepScreenOn.
    assertTrue(InlineVideoPlayer.control("s-prog", """{"op":"pause"}"""))
    assertFalse(playerView.keepScreenOn)
  }

  @Test fun nativeAbLoopLoopsWhileHiddenHandlesScrubPastBAndRestoresWholeClipLoopOnClear() {
    val host = FrameLayout(activity)
    activity.setContentView(host)
    main.idle()

    val harness = FakePlayerHarness()
    InlineVideoPlayer.playerFactory = { _, _ -> harness.player }
    val events = mutableListOf<JSONObject>()
    assertTrue(
      InlineVideoPlayer.mount(
        host, "s-ab", "https://example.test/ab.mp4", "", "ab.mp4", """{"autoplay":true,"muted":true,"loop":true}""",
        Callback.native { json: String -> events += JSONObject(json) },
      ),
    )
    harness.fireReady()
    assertEquals(Player.REPEAT_MODE_ONE, harness.repeatMode)

    // Hide chrome (disable JS progress ticks) and activate native A-B loop [3000, 8000].
    assertTrue(InlineVideoPlayer.control("s-ab", """{"op":"progress","value":false}"""))
    harness.positionMs = 4_000L
    events.clear()
    assertTrue(InlineVideoPlayer.control("s-ab", """{"op":"abLoop","startMs":3000,"endMs":8000}"""))
    // Whole-clip REPEAT_MODE_ONE is temporarily suppressed so clip end routes to A instead of 0.
    assertEquals(Player.REPEAT_MODE_OFF, harness.repeatMode)

    // Crossing B loops natively back to A with zero JS events emitted while progress is disabled.
    harness.positionMs = 8_050L
    main.idleFor(Duration.ofMillis(InlineVideoPlayer.PROGRESS_TICK_MS))
    assertEquals(3_000L, harness.positionMs)
    assertEquals(0, events.size)

    // Manual paused scrub past B stays at the scrubbed position without fighting; play then loops into [A, B].
    assertTrue(InlineVideoPlayer.control("s-ab", """{"op":"pause"}"""))
    assertTrue(InlineVideoPlayer.control("s-ab", """{"op":"seek","ms":15000,"exact":true,"requestId":5}"""))
    assertEquals(15_000L, harness.positionMs)
    assertTrue(InlineVideoPlayer.control("s-ab", """{"op":"play"}"""))
    assertEquals(3_000L, harness.positionMs)

    // Reaching STATE_ENDED while A-B is active loops back to A.
    harness.positionMs = 30_000L
    harness.fireEnded()
    assertEquals(3_000L, harness.positionMs)
    assertTrue(harness.playWhenReady)

    // Clearing A-B restores whole-clip REPEAT_MODE_ONE.
    assertTrue(InlineVideoPlayer.control("s-ab", """{"op":"abLoop","startMs":null,"endMs":null}"""))
    assertEquals(Player.REPEAT_MODE_ONE, harness.repeatMode)

    // Invalid ranges are rejected.
    assertFalse(InlineVideoPlayer.control("s-ab", """{"op":"abLoop","startMs":8000,"endMs":3000}"""))
    assertFalse(InlineVideoPlayer.control("s-ab", """{"op":"abLoop","startMs":5000,"endMs":5000}"""))
  }

  @Test fun nonFinitePixelRatioFallsBackAndFinishingActivityCleansUpPipOverlay() {
    val host = FrameLayout(activity)
    activity.setContentView(host)
    main.idle()

    val harness = FakePlayerHarness()
    val pip = FakePipPlatform(available = true)
    InlineVideoPlayer.playerFactory = { _, _ -> harness.player }
    InlineVideoPlayer.pipPlatform = pip

    assertTrue(
      InlineVideoPlayer.mount(
        host, "s-edge", "https://example.test/edge.mp4", "", "edge.mp4", """{"autoplay":true}""",
        Callback.native { _: String -> },
      ),
    )
    harness.fireReady()
    harness.fireVideoSize(1920, 1080, Float.NaN)
    assertEquals(1920, pip.paramsHistory.last().aspectWidth)
    assertEquals(1080, pip.paramsHistory.last().aspectHeight)

    harness.fireVideoSize(1280, 720, Float.POSITIVE_INFINITY)
    assertEquals(1280, pip.paramsHistory.last().aspectWidth)
    assertEquals(720, pip.paramsHistory.last().aspectHeight)

    val decor = activity.window.decorView as ViewGroup
    val beforeDecorChildren = decor.childCount
    assertTrue(InlineVideoPlayer.control("s-edge", """{"op":"pip","value":true}"""))
    VideoPictureInPicture.onPictureInPictureModeChanged(activity, true)
    assertEquals(beforeDecorChildren + 1, decor.childCount)

    // Finishing Activity exiting PiP still removes the overlay and pauses playback.
    activity.finish()
    VideoPictureInPicture.onPictureInPictureModeChanged(activity, false)
    assertEquals(beforeDecorChildren, decor.childCount)
    assertFalse(harness.playing)
  }
}
