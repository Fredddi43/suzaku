package com.margelo.nitro.app.suzakunative

import android.os.Looper
import android.view.MotionEvent
import android.view.View
import android.widget.FrameLayout
import android.widget.TextView
import androidx.core.view.descendants
import androidx.media3.common.FlagSet
import androidx.media3.common.PlaybackParameters
import androidx.media3.common.Player
import com.margelo.nitro.core.Callback
import java.lang.reflect.Proxy
import java.time.Duration
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
@LooperMode(LooperMode.Mode.PAUSED)
class PlayerPluginsTest {
  @After fun reset() {
    PlayerPlugins.events = null
    PlayerPlugins.setHud("", null)
  }

  @Test fun controlsCanArriveLateAndOldDialogDismissalCannotDetachTheNewStrip() {
    val context = RuntimeEnvironment.getApplication()
    val old = FrameLayout(context)
    val next = FrameLayout(context)
    val actions = mutableListOf<String>()
    val model = """{"status":"Connected","heat":[0,0.5,1],"chips":[{"id":"offset:+50","label":"+50 ms"},{"id":"invert","label":"Invert"}]}"""
    PlayerPlugins.attachHud(old) { fail("Old seek callback") }
    assertEquals(View.GONE, old.getChildAt(0).visibility)
    PlayerPlugins.setHud(model, Callback.native { id: String -> actions += id })
    assertEquals(View.VISIBLE, old.getChildAt(0).visibility)
    var position = 0.0
    PlayerPlugins.attachHud(next) { fraction -> position = fraction }
    PlayerPlugins.detachHud(old)
    assertEquals(0, old.childCount)
    fun tap(label: String) = next.descendants.filterIsInstance<TextView>().first { it.text == label }.performClick()
    tap("+50 ms")
    tap("Invert")
    assertEquals(listOf("offset:+50", "invert"), actions)
    val heat = next.descendants.first { it.contentDescription == "Timeline heatmap" }
    heat.layout(0, 0, 400, 50)
    for (action in listOf(MotionEvent.ACTION_DOWN, MotionEvent.ACTION_MOVE, MotionEvent.ACTION_UP)) {
      val event = MotionEvent.obtain(0, 1, action, 300f, 20f, 0)
      heat.dispatchTouchEvent(event)
      event.recycle()
    }
    assertEquals(0.75, position, 0.001)
    PlayerPlugins.setHud("", null)
    assertEquals(View.GONE, next.getChildAt(0).visibility)
    PlayerPlugins.detachHud(next)
    assertEquals(0, next.childCount)
  }

  @Test fun positionRateBufferingAndCloseSurviveLateSubscriptionAndRotation() {
    var playing = true
    var state = Player.STATE_READY
    var position = 2500L
    var rate = 1f
    val player = Proxy.newProxyInstance(Player::class.java.classLoader, arrayOf(Player::class.java)) { _, method, _ ->
      when (method.name) {
        "addListener", "removeListener" -> null
        "isPlaying", "getPlayWhenReady" -> playing
        "getPlaybackState" -> state
        "getDuration" -> 120_000L
        "getCurrentPosition" -> position
        "getPlaybackParameters" -> PlaybackParameters(rate)
        else -> error("Unexpected call " + method.name)
      }
    } as Player
    val events = mutableListOf<JSONObject>()
    val old = PlayerPlugins.Monitor(player)
    old.start()
    PlayerPlugins.events = Callback.native { event: String -> events += JSONObject(event) }
    assertEquals("playing", events.single().getString("state"))
    assertEquals(2500, events.single().getInt("positionMs"))
    assertEquals(120_000, events.single().getInt("durationMs"))
    val main = shadowOf(Looper.getMainLooper())
    main.idleFor(Duration.ofMillis(1100))
    assertEquals("tick", events.last().getString("type"))
    val rotated = PlayerPlugins.Monitor(player)
    rotated.start()
    old.stop(emitClosed = true)
    assertFalse(events.any { it.getString("type") == "closed" })
    val changes = FlagSet.Builder().add(Player.EVENT_POSITION_DISCONTINUITY).add(Player.EVENT_PLAYBACK_PARAMETERS_CHANGED).build()
    position = 53_500L
    rate = 1.5f
    val count = events.size
    rotated.onEvents(player, Player.Events(changes))
    assertEquals(count + 1, events.size)
    assertEquals(53_500, events.last().getInt("positionMs"))
    assertEquals(1.5, events.last().getDouble("rate"), 0.001)
    state = Player.STATE_BUFFERING
    rotated.sample()
    assertEquals("buffering", events.last().getString("state"))
    playing = false
    rotated.sample()
    assertEquals("paused", events.last().getString("state"))
    state = Player.STATE_ENDED
    rotated.sample()
    assertEquals("ended", events.last().getString("state"))
    rotated.stop(emitClosed = true)
    rotated.stop(emitClosed = true)
    main.idleFor(Duration.ofSeconds(2))
    assertEquals(1, events.count { it.getString("type") == "closed" })
    assertEquals("closed", events.last().getString("type"))
  }
}
