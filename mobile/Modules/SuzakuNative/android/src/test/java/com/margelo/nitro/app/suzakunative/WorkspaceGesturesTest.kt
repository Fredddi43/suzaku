package com.margelo.nitro.app.suzakunative

import android.os.Bundle
import android.os.Looper
import android.provider.Settings
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import android.widget.Button
import android.widget.FrameLayout
import androidx.activity.ComponentActivity
import androidx.core.view.accessibility.AccessibilityNodeInfoCompat
import com.margelo.nitro.core.Callback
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
class WorkspaceGesturesTest {
  private val controller = Robolectric.buildActivity(ComponentActivity::class.java)
  private val activity = controller.get()
  private val main = shadowOf(Looper.getMainLooper())

  @Before fun setup() {
    controller.setup()
    SuzakuNativeModule.initialize(activity)
    WindowTouch.install(activity)
    WorkspaceGestures.resetForTests(activity)
    WorkspaceGestures.onActivityCreated(activity)
  }

  @After fun cleanup() {
    WorkspaceGestures.resetForTests(activity)
    if (!activity.isDestroyed) controller.pause().stop().destroy()
    main.idle()
  }

  private fun dispatchWindow(downTime: Long, eventTime: Long, action: Int, x: Float, y: Float) {
    val event = MotionEvent.obtain(downTime, eventTime, action, x, y, 0)
    activity.window.callback.dispatchTouchEvent(event)
    event.recycle()
  }

  @Test fun pointTapReportsLogicalCoordinatesDisqualifiesDragHoldAndControlsAndPreservesPinchListener() {
    val host = FrameLayout(activity)
    val button = Button(activity).apply { isClickable = true }
    host.addView(button, FrameLayout.LayoutParams(80, 80))
    activity.setContentView(host)
    main.idle()
    host.layout(0, 0, 400, 800)
    button.layout(0, 0, 80, 80)

    // Register pinch first, then point tap: point tap must never overwrite pinch's OnTouchListener.
    WorkspaceGestures.setPinchHandler(host, Callback.native { _: Double, _: Boolean, _: Double, _: Double -> })
    val taps = mutableListOf<Pair<Double, Double>>()
    WorkspaceGestures.setPointTap(host, Callback.native { x: Double, y: Double -> taps += x to y })

    val density = host.resources.displayMetrics.density
    val loc = IntArray(2)
    host.getLocationOnScreen(loc)
    val tapX = loc[0] + 200f
    val tapY = loc[1] + 300f

    // Valid single tap outside button
    dispatchWindow(100, 100, MotionEvent.ACTION_DOWN, tapX, tapY)
    dispatchWindow(100, 150, MotionEvent.ACTION_UP, tapX, tapY)
    assertEquals(1, taps.size)
    assertEquals(200.0 / density, taps[0].first, 0.5)
    assertEquals(300.0 / density, taps[0].second, 0.5)

    // Drag disqualifies tap
    dispatchWindow(200, 200, MotionEvent.ACTION_DOWN, tapX, tapY)
    dispatchWindow(200, 220, MotionEvent.ACTION_MOVE, tapX + 60f, tapY)
    dispatchWindow(200, 240, MotionEvent.ACTION_UP, tapX + 60f, tapY)
    assertEquals(1, taps.size)

    // Long hold (>300ms) disqualifies tap
    dispatchWindow(300, 300, MotionEvent.ACTION_DOWN, tapX, tapY)
    dispatchWindow(300, 700, MotionEvent.ACTION_UP, tapX, tapY)
    assertEquals(1, taps.size)

    // Tap on excluded clickable button disqualifies stage tap
    dispatchWindow(800, 800, MotionEvent.ACTION_DOWN, loc[0] + 40f, loc[1] + 40f)
    dispatchWindow(800, 840, MotionEvent.ACTION_UP, loc[0] + 40f, loc[1] + 40f)
    assertEquals(1, taps.size)

    // Clearing point tap stops delivery
    WorkspaceGestures.setPointTap(host, null)
    dispatchWindow(900, 900, MotionEvent.ACTION_DOWN, tapX, tapY)
    dispatchWindow(900, 940, MotionEvent.ACTION_UP, tapX, tapY)
    assertEquals(1, taps.size)
  }

  @Test fun edgeDragLocksHorizontallySendsCancelToChildAndHonorsVerticalScroll() {
    var childCancelled = 0
    val child = object : View(activity) {
      override fun dispatchTouchEvent(event: MotionEvent): Boolean {
        if (event.actionMasked == MotionEvent.ACTION_CANCEL) childCancelled += 1
        return true
      }
    }
    val host = FrameLayout(activity)
    host.addView(child, FrameLayout.LayoutParams(400, 800))
    activity.setContentView(host)
    main.idle()
    host.layout(0, 0, 400, 800)
    child.layout(0, 0, 400, 800)

    val events = mutableListOf<Triple<String, Double, Double>>()
    WorkspaceGestures.setEdgeDrag(
      host,
      "left",
      24.0,
      Callback.native { phase: String, dx: Double, vx: Double -> events += Triple(phase, dx, vx) },
    )

    // Horizontal drag starting in left edge band locks and cancels targeted child.
    dispatchWindow(100, 100, MotionEvent.ACTION_DOWN, 8f, 200f)
    dispatchWindow(100, 116, MotionEvent.ACTION_MOVE, 30f, 202f)
    dispatchWindow(100, 132, MotionEvent.ACTION_MOVE, 90f, 204f)
    dispatchWindow(100, 148, MotionEvent.ACTION_UP, 140f, 205f)

    assertEquals(1, childCancelled)
    assertEquals(listOf("begin", "change", "end"), events.map { it.first })
    assertTrue(events.last().second > 0.0)

    // Vertical scroll inside edge band does NOT trigger edge drag.
    events.clear()
    dispatchWindow(300, 300, MotionEvent.ACTION_DOWN, 8f, 200f)
    dispatchWindow(300, 320, MotionEvent.ACTION_MOVE, 10f, 260f)
    dispatchWindow(300, 340, MotionEvent.ACTION_UP, 12f, 320f)
    assertTrue(events.isEmpty())

    // Horizontal drag starting outside the edge band does NOT trigger edge drag.
    dispatchWindow(400, 400, MotionEvent.ACTION_DOWN, 200f, 200f)
    dispatchWindow(400, 420, MotionEvent.ACTION_MOVE, 300f, 200f)
    dispatchWindow(400, 440, MotionEvent.ACTION_UP, 340f, 200f)
    assertTrue(events.isEmpty())
  }

  @Test fun timelineInputClampsTouchFractionsAndSupportsAccessibilitySteps() {
    val track = View(activity)
    activity.setContentView(track)
    main.idle()
    track.layout(0, 0, 200, 44)

    val events = mutableListOf<Pair<String, Double>>()
    WorkspaceGestures.setTimelineInput(track, Callback.native { phase: String, f: Double -> events += phase to f })

    fun touch(action: Int, x: Float) {
      val ev = MotionEvent.obtain(0, 10, action, x, 20f, 0)
      track.dispatchTouchEvent(ev)
      ev.recycle()
    }
    touch(MotionEvent.ACTION_DOWN, -20f)
    touch(MotionEvent.ACTION_MOVE, 100f)
    touch(MotionEvent.ACTION_UP, 260f)

    assertEquals(listOf("begin" to 0.0, "change" to 0.5, "end" to 1.0), events)

    // Accessibility RangeInfo and discrete step actions.
    val info = AccessibilityNodeInfoCompat.obtain()
    track.onInitializeAccessibilityNodeInfo(info.unwrap())
    assertEquals("android.widget.SeekBar", info.className)
    assertNotNull(info.rangeInfo)

    events.clear()
    val args = Bundle().apply {
      putFloat(AccessibilityNodeInfoCompat.ACTION_ARGUMENT_PROGRESS_VALUE, 0.25f)
    }
    assertTrue(
      track.performAccessibilityAction(
        AccessibilityNodeInfoCompat.AccessibilityActionCompat.ACTION_SET_PROGRESS.id,
        args,
      ),
    )
    assertEquals(listOf("end" to 0.25), events)

    events.clear()
    assertTrue(track.performAccessibilityAction(AccessibilityNodeInfoCompat.ACTION_SCROLL_FORWARD, null))
    assertEquals("end", events.single().first)
    assertEquals(0.30, events.single().second, 0.001)
  }

  private fun twoFingerEvent(action: Int, actionIndex: Int, x0: Float, x1: Float): MotionEvent {
    val props = Array(2) { id -> MotionEvent.PointerProperties().apply { this.id = id; toolType = MotionEvent.TOOL_TYPE_FINGER } }
    val coords = arrayOf(
      MotionEvent.PointerCoords().apply { x = x0; y = 20f; pressure = 1f; size = 1f },
      MotionEvent.PointerCoords().apply { x = x1; y = 20f; pressure = 1f; size = 1f },
    )
    val masked = action or (actionIndex shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)
    return MotionEvent.obtain(0, 20, masked, 2, props, coords, 0, 0, 1f, 1f, 0, 0, 0, 0)
  }

  @Test fun timelineScrubTicksOnStartAndASecondFingerCancelsIt() {
    val track = View(activity)
    activity.setContentView(track)
    main.idle()
    track.layout(0, 0, 200, 44)

    val events = mutableListOf<Pair<String, Double>>()
    WorkspaceGestures.setTimelineInput(track, Callback.native { phase: String, f: Double -> events += phase to f })

    fun touch(action: Int, x: Float) {
      val ev = MotionEvent.obtain(0, 10, action, x, 20f, 0)
      track.dispatchTouchEvent(ev)
      ev.recycle()
    }
    touch(MotionEvent.ACTION_DOWN, 50f)
    assertEquals(HapticFeedbackConstants.GESTURE_START, shadowOf(track).lastHapticFeedbackPerformed())
    touch(MotionEvent.ACTION_MOVE, 100f)

    // A second finger cancels at the last scrubbed position; the rest of the gesture is ignored.
    twoFingerEvent(MotionEvent.ACTION_POINTER_DOWN, 1, 100f, 150f).also { track.dispatchTouchEvent(it); it.recycle() }
    twoFingerEvent(MotionEvent.ACTION_MOVE, 0, 180f, 190f).also { track.dispatchTouchEvent(it); it.recycle() }
    twoFingerEvent(MotionEvent.ACTION_POINTER_UP, 1, 180f, 190f).also { track.dispatchTouchEvent(it); it.recycle() }
    touch(MotionEvent.ACTION_MOVE, 160f)
    touch(MotionEvent.ACTION_UP, 160f)
    assertEquals(listOf("begin" to 0.25, "change" to 0.5, "cancel" to 0.5), events)

    // The next gesture scrubs normally again.
    events.clear()
    touch(MotionEvent.ACTION_DOWN, 50f)
    touch(MotionEvent.ACTION_UP, 150f)
    assertEquals(listOf("begin" to 0.25, "end" to 0.75), events)
  }

  @Test fun aSecondFingerAnywhereInTheWindowCancelsTheScrub() {
    val root = FrameLayout(activity)
    val track = View(activity)
    val video = View(activity).apply { isClickable = true }
    root.addView(video, FrameLayout.LayoutParams(300, 200))
    root.addView(track, FrameLayout.LayoutParams(200, 40).apply { topMargin = 240 })
    activity.setContentView(root)
    main.idle()

    val events = mutableListOf<Pair<String, Double>>()
    WorkspaceGestures.setTimelineInput(track, Callback.native { phase: String, f: Double -> events += phase to f })
    main.idle()
    val at = IntArray(2).also { track.getLocationInWindow(it) }
    val videoAt = IntArray(2).also { video.getLocationInWindow(it) }
    val trackY = at[1] + 20f
    fun trackX(fraction: Float) = at[0] + 200f * fraction
    val vx = videoAt[0] + 100f
    val vy = videoAt[1] + 100f

    fun window(action: Int, pointers: List<Pair<Float, Float>>, actionIndex: Int = 0) {
      val props = Array(pointers.size) { id ->
        MotionEvent.PointerProperties().apply { this.id = id; toolType = MotionEvent.TOOL_TYPE_FINGER }
      }
      val coords = Array(pointers.size) { i ->
        MotionEvent.PointerCoords().apply { this.x = pointers[i].first; this.y = pointers[i].second; pressure = 1f; size = 1f }
      }
      val masked = action or (actionIndex shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)
      val ev = MotionEvent.obtain(0, 20, masked, pointers.size, props, coords, 0, 0, 1f, 1f, 0, 0, 0, 0)
      activity.window.callback.dispatchTouchEvent(ev)
      ev.recycle()
    }
    window(MotionEvent.ACTION_DOWN, listOf(trackX(0.25f) to trackY))
    window(MotionEvent.ACTION_MOVE, listOf(trackX(0.5f) to trackY))
    // The second finger lands on the video, not on the timeline.
    window(MotionEvent.ACTION_POINTER_DOWN, listOf(trackX(0.5f) to trackY, vx to vy), actionIndex = 1)
    window(MotionEvent.ACTION_MOVE, listOf(trackX(0.9f) to trackY, vx + 10f to vy))
    window(MotionEvent.ACTION_POINTER_UP, listOf(trackX(0.9f) to trackY, vx + 10f to vy), actionIndex = 1)
    window(MotionEvent.ACTION_UP, listOf(trackX(0.9f) to trackY))
    assertEquals(listOf("begin" to 0.25, "change" to 0.5, "cancel" to 0.5), events)
  }

  @Test fun timelineTouchAreaExtendsPastItsBoundsAndIsRemovedWithTheInput() {
    val parent = FrameLayout(activity)
    val track = View(activity)
    parent.addView(track, FrameLayout.LayoutParams(200, 20))
    activity.setContentView(parent)
    main.idle()
    parent.layout(0, 0, 400, 200)
    track.layout(100, 50, 300, 70)

    val events = mutableListOf<Pair<String, Double>>()
    WorkspaceGestures.setTimelineInput(track, Callback.native { phase: String, f: Double -> events += phase to f })
    track.layout(100, 50, 300, 70)

    val density = activity.resources.displayMetrics.density
    fun touchParent(action: Int, x: Float, y: Float) {
      val ev = MotionEvent.obtain(0, 10, action, x, y, 0)
      parent.dispatchTouchEvent(ev)
      ev.recycle()
    }
    // Just left of and just below the track: inside the 8 x 6 dp margin.
    touchParent(MotionEvent.ACTION_DOWN, 100f - 4f * density, 70f + 3f * density)
    touchParent(MotionEvent.ACTION_MOVE, 150f, 60f)
    touchParent(MotionEvent.ACTION_UP, 300f + 6f * density, 60f)
    assertEquals(listOf("begin" to 0.0, "change" to 0.25, "end" to 1.0), events)

    // Outside the margin nothing reaches the timeline.
    events.clear()
    touchParent(MotionEvent.ACTION_DOWN, 100f - 20f * density, 60f)
    touchParent(MotionEvent.ACTION_UP, 100f - 20f * density, 60f)
    assertTrue(events.isEmpty())

    WorkspaceGestures.setTimelineInput(track, null)
    assertNull(parent.touchDelegate)
  }

  @Test fun backHandlerConsumesWhenRegisteredAndReleasesWhenCleared() {
    val overlay = FrameLayout(activity)
    activity.setContentView(overlay)
    main.idle()

    var handled = 0
    WorkspaceGestures.setBackHandler(overlay, Callback.native { handled += 1; Unit })
    activity.onBackPressedDispatcher.onBackPressed()
    assertEquals(1, handled)
    assertFalse(activity.isFinishing)

    WorkspaceGestures.setBackHandler(overlay, null)
    activity.onBackPressedDispatcher.onBackPressed()
    assertEquals(1, handled)
  }

  @Test fun observeAccessPublishesInitialSnapshotAndMotionUpdates() {
    Settings.Global.putFloat(activity.contentResolver, Settings.Global.ANIMATOR_DURATION_SCALE, 1f)
    val snapshots = mutableListOf<JSONObject>()
    WorkspaceGestures.observeAccess(activity, Callback.native { json: String -> snapshots += JSONObject(json) })
    assertEquals(1, snapshots.size)
    assertEquals(false, snapshots[0].getBoolean("screenReader"))
    assertEquals(false, snapshots[0].getBoolean("reduceTransparency"))
    assertEquals(false, snapshots[0].getBoolean("reduceMotion"))

    Settings.Global.putFloat(activity.contentResolver, Settings.Global.ANIMATOR_DURATION_SCALE, 0f)
    activity.contentResolver.notifyChange(Settings.Global.getUriFor(Settings.Global.ANIMATOR_DURATION_SCALE), null)
    main.idle()
    assertEquals(true, snapshots.last().getBoolean("reduceMotion"))

    WorkspaceGestures.observeAccess(activity, null)
  }
}
