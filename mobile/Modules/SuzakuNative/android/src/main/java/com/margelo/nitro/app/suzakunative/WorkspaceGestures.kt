package com.margelo.nitro.app.suzakunative

import android.content.Context
import android.database.ContentObserver
import android.graphics.Rect
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.ScaleGestureDetector
import android.view.TouchDelegate
import android.view.VelocityTracker
import android.view.View
import android.view.ViewConfiguration
import android.view.ViewGroup
import android.view.Window
import android.view.accessibility.AccessibilityManager
import android.widget.EditText
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.core.view.AccessibilityDelegateCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.accessibility.AccessibilityNodeInfoCompat
import com.margelo.nitro.core.Callback
import com.margelo.nitro.core.callAndForget
import com.margelo.nitroui.runtime.R
import java.lang.ref.WeakReference
import java.util.WeakHashMap
import kotlin.math.abs
import kotlin.math.hypot
import org.json.JSONObject

/**
 * Platform gesture and accessibility registrations for the Studio workspace on Android:
 * - Pinch zoom on the stable gesture plane (normalized center-relative focus, never overwritten)
 * - Point-bearing single tap (via WindowTouch observation so OnTouchListener is never overwritten)
 * - Gesture-inset-aware edge drag (via WindowTouch with ACTION_CANCEL on horizontal lock)
 * - Timeline touch + TalkBack SeekBar / range accessibility surface
 * - Lifecycle-scoped OnBackPressedCallback for focused overlays/internal history
 * - Accessibility preference observer (TalkBack + Reduce Motion)
 */
internal object WorkspaceGestures {
  private val mainHandler = Handler(Looper.getMainLooper())

  internal class PointTapEntry(host: View, val tap: Callback<(Double, Double) -> Unit>) {
    private val ref = WeakReference(host)
    val host: View? get() = ref.get()
  }

  internal class EdgeDragEntry(
    host: View,
    val edge: String,
    val widthDp: Double,
    val change: Callback<(String, Double, Double) -> Unit>,
  ) {
    private val ref = WeakReference(host)
    val host: View? get() = ref.get()
  }

  private class TimelineEntry(
    var lastFraction: Double = 0.0,
    /** Pointer that is scrubbing, or [MotionEvent.INVALID_POINTER_ID] when idle. */
    var pointerId: Int = MotionEvent.INVALID_POINTER_ID,
    /** A second finger cancelled this scrub; ignore the rest of the gesture. */
    var cancelled: Boolean = false,
    var layoutListener: View.OnLayoutChangeListener? = null,
    var change: Callback<(String, Double) -> Unit>? = null,
  )

  /**
   * The parent's [TouchDelegate] for the timeline's expanded hit area, see [expandTimelineHitArea].
   * The platform delegate moves touches in the margin to the view's center, which would make a
   * scrub that starts there jump to 50%; this one forwards the real position (relative to the
   * timeline, so it clamps to the nearest end) and keeps the gesture until it ends.
   */
  private class TimelineHitDelegate(bounds: Rect, val host: View) : TouchDelegate(bounds, host) {
    private val bounds = Rect(bounds)
    private var targeted = false

    /** Moves the area after a layout without forgetting a gesture in progress. */
    fun update(next: Rect) {
      bounds.set(next)
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
      val forward = when (event.actionMasked) {
        MotionEvent.ACTION_DOWN -> {
          targeted = bounds.contains(event.x.toInt(), event.y.toInt())
          targeted
        }
        MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> targeted.also { targeted = false }
        else -> targeted
      }
      if (!forward) return false
      val local = MotionEvent.obtain(event)
      local.offsetLocation(-host.x, -host.y)
      return try {
        host.dispatchTouchEvent(local)
      } finally {
        local.recycle()
      }
    }
  }

  /** Extra touch area around the timeline, matching iOS `bounds.insetBy(dx: -8, dy: -6)`. */
  private const val TIMELINE_HIT_SLOP_X_DP = 8f
  private const val TIMELINE_HIT_SLOP_Y_DP = 6f

  private class BackEntry(host: View, val onBack: Callback<() -> Unit>) {
    private val ref = WeakReference(host)
    val host: View? get() = ref.get()
  }

  private class KeyCommandEntry(host: View, val onKey: Callback<(String) -> Unit>) {
    private val ref = WeakReference(host)
    val host: View? get() = ref.get()
  }

  internal class PinchEntry(
    host: View,
    val onPinch: Callback<(Double, Boolean, Double, Double) -> Unit>,
  ) {
    private val ref = WeakReference(host)
    val host: View? get() = ref.get()
    private var scale = 1.0
    val detector = ScaleGestureDetector(
      host.context,
      object : ScaleGestureDetector.SimpleOnScaleGestureListener() {
        override fun onScaleBegin(d: ScaleGestureDetector): Boolean {
          scale = 1.0
          return true
        }

        private fun emit(d: ScaleGestureDetector, ended: Boolean) {
          val view = ref.get() ?: return
          val density = view.resources.displayMetrics.density.coerceAtLeast(0.5f)
          val fx = (d.focusX - view.width / 2.0) / density
          val fy = (d.focusY - view.height / 2.0) / density
          onPinch.callAndForget(scale, ended, fx, fy)
        }

        override fun onScale(d: ScaleGestureDetector): Boolean {
          scale *= d.scaleFactor
          emit(d, false)
          return true
        }

        override fun onScaleEnd(d: ScaleGestureDetector) {
          emit(d, true)
        }
      },
    )
  }

  private val pinchHandlers = WeakHashMap<View, PinchEntry>()
  private val pointTaps = WeakHashMap<View, PointTapEntry>()
  private val edgeDrags = WeakHashMap<View, EdgeDragEntry>()
  private val timelines = WeakHashMap<View, TimelineEntry>()
  private val backStack = ArrayList<BackEntry>()
  private val keyCommandStack = ArrayList<KeyCommandEntry>()

  /**
   * Computes [view]'s clipped visible rect in **screen** coordinates (matching `MotionEvent.rawX/rawY`),
   * avoiding window-vs-screen coordinate mismatches in split-screen, foldable, or dialog windows.
   */
  internal fun viewScreenRect(view: View, out: Rect): Boolean {
    if (!view.isShown || view.width <= 0 || view.height <= 0) return false
    if (!view.getGlobalVisibleRect(out)) return false
    val winLoc = IntArray(2)
    val scrLoc = IntArray(2)
    view.getLocationInWindow(winLoc)
    view.getLocationOnScreen(scrLoc)
    out.offset(scrLoc[0] - winLoc[0], scrLoc[1] - winLoc[1])
    return true
  }

  private data class TouchStart(val viewIdentity: Int, val x: Double, val y: Double)
  @Volatile private var lastTouchStart: TouchStart? = null

  internal fun recordTouchStart(host: View, rawX: Float, rawY: Float) {
    val loc = IntArray(2)
    host.getLocationOnScreen(loc)
    val density = host.resources.displayMetrics.density.coerceAtLeast(0.5f)
    val x = ((rawX - loc[0]) / density).toDouble()
    val y = ((rawY - loc[1]) / density).toDouble()
    if (x.isFinite() && y.isFinite()) {
      lastTouchStart = TouchStart(System.identityHashCode(host), x, y)
    }
  }

  fun lastTouchPoint(host: View?): String {
    val view = host ?: return ""
    val hit = lastTouchStart ?: return ""
    if (hit.viewIdentity != System.identityHashCode(view)) return ""
    return "${hit.x},${hit.y}"
  }

  private var backActivityRef: WeakReference<ComponentActivity>? = null
  private var backCallback: OnBackPressedCallback? = null

  private var accessCallback: Callback<(String) -> Unit>? = null
  private var accessManager: AccessibilityManager? = null
  private var touchExplorationListener: AccessibilityManager.TouchExplorationStateChangeListener? = null
  private var accessMotionObserver: ContentObserver? = null
  private var lastAccessJson: String? = null

  // ---- Pinch Handler (normalized center-relative focus, fed via WindowTracker) ----

  fun setPinchHandler(host: View, onPinch: Callback<(Double, Boolean, Double, Double) -> Unit>?) {
    if (onPinch == null) {
      pinchHandlers.remove(host)
      return
    }
    pinchHandlers[host] = PinchEntry(host, onPinch)
  }

  internal fun findPinchHandler(rawX: Float, rawY: Float): PinchEntry? {
    var best: PinchEntry? = null
    var bestArea = Long.MAX_VALUE
    val rect = Rect()
    for (entry in pinchHandlers.values.toList()) {
      val view = entry.host ?: continue
      if (!viewScreenRect(view, rect)) continue
      if (!rect.contains(rawX.toInt(), rawY.toInt())) continue
      val area = rect.width().toLong() * rect.height()
      if (area < bestArea) {
        best = entry
        bestArea = area
      }
    }
    return best
  }

  // ---- Point Tap ----

  fun setPointTap(host: View, tap: Callback<(Double, Double) -> Unit>?) {
    if (tap == null) {
      pointTaps.remove(host)
      return
    }
    pointTaps[host] = PointTapEntry(host, tap)
  }

  internal fun findPointTap(rawX: Float, rawY: Float): PointTapEntry? {
    var best: PointTapEntry? = null
    var bestArea = Long.MAX_VALUE
    val rect = Rect()
    for (entry in pointTaps.values.toList()) {
      val view = entry.host ?: continue
      if (!viewScreenRect(view, rect)) continue
      if (!rect.contains(rawX.toInt(), rawY.toInt())) continue
      if (hitsExcludedControl(view, rawX, rawY)) continue
      val area = rect.width().toLong() * rect.height()
      if (area < bestArea) {
        best = entry
        bestArea = area
      }
    }
    return best
  }

  private fun hitsExcludedControl(root: View, rawX: Float, rawY: Float): Boolean {
    val group = root as? ViewGroup ?: return false
    val rect = Rect()
    for (i in group.childCount - 1 downTo 0) {
      val child = group.getChildAt(i)
      if (!viewScreenRect(child, rect)) continue
      if (!rect.contains(rawX.toInt(), rawY.toInt())) continue
      if (child is EditText || timelines.containsKey(child) || child.isClickable) {
        return true
      }
      if (hitsExcludedControl(child, rawX, rawY)) return true
    }
    return false
  }

  // ---- Edge Drag ----

  fun setEdgeDrag(
    host: View,
    edge: String,
    width: Double,
    change: Callback<(String, Double, Double) -> Unit>?,
  ) {
    if (change == null) {
      edgeDrags.remove(host)
      return
    }
    val normalized = edge.lowercase()
    if ((normalized != "left" && normalized != "right") || !width.isFinite() || width <= 0.0) {
      edgeDrags.remove(host)
      return
    }
    edgeDrags[host] = EdgeDragEntry(host, normalized, width, change)
  }

  internal fun findEdgeDrag(rawX: Float, rawY: Float): EdgeDragEntry? {
    val rect = Rect()
    val loc = IntArray(2)
    for (entry in edgeDrags.values.toList()) {
      val view = entry.host ?: continue
      if (!viewScreenRect(view, rect)) continue
      if (!rect.contains(rawX.toInt(), rawY.toInt())) continue
      view.getLocationOnScreen(loc)
      val localX = rawX - loc[0]
      val density = view.resources.displayMetrics.density.coerceAtLeast(0.5f)
      val bandPx = (entry.widthDp * density).toFloat()
      val insets = ViewCompat.getRootWindowInsets(view)?.getInsets(WindowInsetsCompat.Type.systemGestures())
      val leftInset = insets?.left ?: 0
      val rightInset = insets?.right ?: 0
      val matches = if (entry.edge == "right") {
        localX >= view.width - rightInset - bandPx && localX <= view.width
      } else {
        localX >= 0f && localX <= leftInset + bandPx
      }
      if (matches) return entry
    }
    return null
  }

  // ---- WindowTouch Tracker (one per Window callback) ----

  internal class WindowTracker(private val activity: ComponentActivity) {
    private val maxTapHoldMs = 300L

    private var edgeEntry: EdgeDragEntry? = null
    private var edgeStartRawX = 0f
    private var edgeStartRawY = 0f
    private var edgeLocked = false
    private var edgeVelocity: VelocityTracker? = null

    private var tapEntry: PointTapEntry? = null
    private var tapStartRawX = 0f
    private var tapStartRawY = 0f
    private var tapDownTime = 0L

    private var pinchEntry: PinchEntry? = null
    private var pinchActive = false

    val isSwallowing: Boolean get() = edgeLocked || pinchActive

    fun cancelPointTap() {
      tapEntry = null
    }

    private fun feedPinch(entry: PinchEntry, event: MotionEvent): Boolean {
      val host = entry.host ?: return false
      if (!host.isShown) return false
      val loc = IntArray(2)
      host.getLocationOnScreen(loc)
      val local = MotionEvent.obtain(event)
      // Convert window-space coordinates to host-local coordinates via rawX/rawY delta.
      val offsetX = (event.rawX - event.x) - loc[0]
      val offsetY = (event.rawY - event.y) - loc[1]
      local.offsetLocation(offsetX, offsetY)
      return try {
        entry.detector.onTouchEvent(local)
        entry.detector.isInProgress
      } finally {
        local.recycle()
      }
    }

    /**
     * Observes a window [MotionEvent]. Returns `true` when an edge drag or pinch has locked and owns
     * the event stream (having already delivered `ACTION_CANCEL` to previously targeted children).
     */
    fun onTouchEvent(event: MotionEvent, original: Window.Callback): Boolean {
      val slop = ViewConfiguration.get(activity).scaledTouchSlop.toFloat()
      val density = activity.resources.displayMetrics.density.coerceAtLeast(0.5f)
      val edgeLockSlop = minOf(slop, 6f * density).coerceAtLeast(1f)

      when (event.actionMasked) {
        MotionEvent.ACTION_DOWN -> {
          resetEdge()
          tapEntry = null
          pinchEntry = null
          pinchActive = false
          if (event.pointerCount == 1) {
            val foundPinch = findPinchHandler(event.rawX, event.rawY)
            if (foundPinch != null) {
              pinchEntry = foundPinch
              feedPinch(foundPinch, event)
            }
            val foundEdge = findEdgeDrag(event.rawX, event.rawY)
            if (foundEdge != null) {
              edgeEntry = foundEdge
              edgeStartRawX = event.rawX
              edgeStartRawY = event.rawY
              edgeLocked = false
              edgeVelocity = VelocityTracker.obtain().also { it.addMovement(event) }
            }
            val foundTap = findPointTap(event.rawX, event.rawY)
            if (foundTap != null) {
              tapEntry = foundTap
              tapStartRawX = event.rawX
              tapStartRawY = event.rawY
              tapDownTime = event.eventTime
              foundTap.host?.let { recordTouchStart(it, event.rawX, event.rawY) }
            }
          }
          return false
        }

        MotionEvent.ACTION_POINTER_DOWN -> {
          tapEntry = null
          // A second finger anywhere on screen cancels a scrub, as on iOS. The timeline itself
          // only sees fingers that land on it.
          cancelTimelineScrubs()
          val activeEdge = edgeEntry
          if (activeEdge != null) {
            if (edgeLocked) {
              val dx = (event.rawX - edgeStartRawX) / density
              activeEdge.change.callAndForget("cancel", dx.toDouble(), 0.0)
              resetEdge()
              return true
            }
            resetEdge()
          }
          val activePinch = pinchEntry ?: findPinchHandler(event.rawX, event.rawY)?.also { pinchEntry = it }
          if (activePinch != null) {
            val inProgress = feedPinch(activePinch, event)
            if (inProgress && !pinchActive) {
              pinchActive = true
              val cancel = MotionEvent.obtain(event)
              cancel.action = MotionEvent.ACTION_CANCEL
              original.dispatchTouchEvent(cancel)
              cancel.recycle()
              return true
            }
          }
          return pinchActive
        }

        MotionEvent.ACTION_MOVE -> {
          val activePinch = pinchEntry
          if (activePinch != null && (pinchActive || event.pointerCount >= 2)) {
            val inProgress = feedPinch(activePinch, event)
            if (inProgress && !pinchActive) {
              pinchActive = true
              tapEntry = null
              resetEdge()
              val cancel = MotionEvent.obtain(event)
              cancel.action = MotionEvent.ACTION_CANCEL
              original.dispatchTouchEvent(cancel)
              cancel.recycle()
              return true
            }
            if (pinchActive) return true
          }

          val activeTap = tapEntry
          if (activeTap != null) {
            val moved = hypot((event.rawX - tapStartRawX).toDouble(), (event.rawY - tapStartRawY).toDouble())
            if (moved > slop || event.pointerCount > 1) {
              tapEntry = null
            }
          }

          val activeEdge = edgeEntry ?: return false
          val host = activeEdge.host
          if (host == null || !host.isShown) {
            if (edgeLocked) activeEdge.change.callAndForget("cancel", 0.0, 0.0)
            resetEdge()
            return false
          }
          val vt = edgeVelocity
          vt?.addMovement(event)
          val rawDx = event.rawX - edgeStartRawX
          val rawDy = event.rawY - edgeStartRawY

          if (!edgeLocked) {
            val dist = hypot(rawDx.toDouble(), rawDy.toDouble())
            if (dist >= edgeLockSlop) {
              val correctDir = if (activeEdge.edge == "right") rawDx < 0f else rawDx > 0f
              if (correctDir && abs(rawDx) > 1.3f * abs(rawDy)) {
                edgeLocked = true
                tapEntry = null
                // Cancel previously targeted children/scroll views once horizontal lock occurs.
                val cancel = MotionEvent.obtain(event)
                cancel.action = MotionEvent.ACTION_CANCEL
                original.dispatchTouchEvent(cancel)
                cancel.recycle()
                vt?.computeCurrentVelocity(1000)
                val vx = (vt?.xVelocity ?: 0f) / density
                activeEdge.change.callAndForget("begin", (rawDx / density).toDouble(), vx.toDouble())
                return true
              } else {
                // Vertical scroll or opposite direction wins.
                resetEdge()
                return false
              }
            }
            return false
          } else {
            vt?.computeCurrentVelocity(1000)
            val vx = (vt?.xVelocity ?: 0f) / density
            activeEdge.change.callAndForget("change", (rawDx / density).toDouble(), vx.toDouble())
            return true
          }
        }

        MotionEvent.ACTION_POINTER_UP -> {
          val activePinch = pinchEntry
          if (activePinch != null) {
            feedPinch(activePinch, event)
            if (pinchActive) return true
          }
          return false
        }

        MotionEvent.ACTION_UP -> {
          val activePinch = pinchEntry
          val wasPinching = pinchActive
          pinchEntry = null
          pinchActive = false
          if (activePinch != null) {
            feedPinch(activePinch, event)
            if (wasPinching) {
              resetEdge()
              tapEntry = null
              return true
            }
          }

          val activeEdge = edgeEntry
          if (activeEdge != null && edgeLocked) {
            val vt = edgeVelocity
            vt?.addMovement(event)
            vt?.computeCurrentVelocity(1000)
            val rawDx = event.rawX - edgeStartRawX
            val vx = (vt?.xVelocity ?: 0f) / density
            resetEdge()
            tapEntry = null
            activeEdge.change.callAndForget("end", (rawDx / density).toDouble(), vx.toDouble())
            return true
          }
          resetEdge()

          val activeTap = tapEntry
          tapEntry = null
          if (activeTap != null && event.eventTime - tapDownTime <= maxTapHoldMs) {
            val host = activeTap.host
            if (host != null && host.isShown) {
              val rect = Rect()
              if (viewScreenRect(host, rect) && rect.contains(event.rawX.toInt(), event.rawY.toInt())) {
                val moved = hypot((event.rawX - tapStartRawX).toDouble(), (event.rawY - tapStartRawY).toDouble())
                if (moved <= slop) {
                  val loc = IntArray(2)
                  host.getLocationOnScreen(loc)
                  val hostDensity = host.resources.displayMetrics.density.coerceAtLeast(0.5f)
                  val x = ((event.rawX - loc[0]) / hostDensity).toDouble()
                  val y = ((event.rawY - loc[1]) / hostDensity).toDouble()
                  activeTap.tap.callAndForget(x, y)
                }
              }
            }
          }
          return false
        }

        MotionEvent.ACTION_CANCEL -> {
          tapEntry = null
          val activePinch = pinchEntry
          val wasPinching = pinchActive
          pinchEntry = null
          pinchActive = false
          if (activePinch != null) {
            feedPinch(activePinch, event)
            if (wasPinching) {
              resetEdge()
              return true
            }
          }
          val activeEdge = edgeEntry
          val wasLocked = edgeLocked
          val rawDx = event.rawX - edgeStartRawX
          resetEdge()
          if (activeEdge != null && wasLocked) {
            activeEdge.change.callAndForget("cancel", (rawDx / density).toDouble(), 0.0)
            return true
          }
          return false
        }

        else -> return edgeLocked
      }
    }

    private fun resetEdge() {
      edgeEntry = null
      edgeLocked = false
      edgeVelocity?.recycle()
      edgeVelocity = null
    }
  }

  // ---- Timeline Input ----

  fun setTimelineInput(host: View, change: Callback<(String, Double) -> Unit>?) {
    if (change == null) {
      timelines.remove(host)?.layoutListener?.let { host.removeOnLayoutChangeListener(it) }
      clearTimelineHitArea(host)
      host.setOnTouchListener(null)
      ViewCompat.setAccessibilityDelegate(host, null)
      return
    }
    val entry = timelines.getOrPut(host) { TimelineEntry() }
    entry.change = change
    host.isFocusable = true
    host.contentDescription = host.contentDescription ?: L10n.text(host.context, R.string.suzaku_timeline)

    fun fractionFor(x: Float): Double {
      val w = host.width
      if (w <= 0) return 0.0
      return (x / w.toFloat()).toDouble().coerceIn(0.0, 1.0)
    }

    if (entry.layoutListener == null) {
      val listener = View.OnLayoutChangeListener { v, _, _, _, _, _, _, _, _ -> expandTimelineHitArea(v) }
      entry.layoutListener = listener
      host.addOnLayoutChangeListener(listener)
    }
    expandTimelineHitArea(host)

    fun finish(v: View) {
      v.parent?.requestDisallowInterceptTouchEvent(false)
      entry.pointerId = MotionEvent.INVALID_POINTER_ID
      entry.cancelled = false
    }

    // One finger scrubs. A second finger cancels the scrub, as on iOS; the rest of that gesture
    // is ignored until every finger lifts.
    host.setOnTouchListener { v, event ->
      when (event.actionMasked) {
        MotionEvent.ACTION_DOWN -> {
          v.parent?.requestDisallowInterceptTouchEvent(true)
          entry.pointerId = event.getPointerId(0)
          entry.cancelled = false
          v.performHapticFeedback(scrubStartHaptic())
          val f = fractionFor(event.x)
          entry.lastFraction = f
          change.callAndForget("begin", f)
          true
        }
        MotionEvent.ACTION_POINTER_DOWN -> {
          if (entry.pointerId != MotionEvent.INVALID_POINTER_ID && !entry.cancelled) {
            entry.cancelled = true
            v.parent?.requestDisallowInterceptTouchEvent(false)
            change.callAndForget("cancel", entry.lastFraction)
          }
          true
        }
        MotionEvent.ACTION_MOVE -> {
          if (entry.cancelled) return@setOnTouchListener true
          val index = event.findPointerIndex(entry.pointerId)
          if (index < 0) return@setOnTouchListener true
          val f = fractionFor(event.getX(index))
          entry.lastFraction = f
          change.callAndForget("change", f)
          true
        }
        MotionEvent.ACTION_POINTER_UP -> true
        MotionEvent.ACTION_UP -> {
          if (!entry.cancelled && entry.pointerId != MotionEvent.INVALID_POINTER_ID) {
            val index = event.findPointerIndex(entry.pointerId).coerceAtLeast(0)
            val f = fractionFor(event.getX(index))
            entry.lastFraction = f
            change.callAndForget("end", f)
          }
          finish(v)
          true
        }
        MotionEvent.ACTION_CANCEL -> {
          if (!entry.cancelled && entry.pointerId != MotionEvent.INVALID_POINTER_ID) {
            change.callAndForget("cancel", entry.lastFraction)
          }
          finish(v)
          true
        }
        else -> false
      }
    }

    ViewCompat.setAccessibilityDelegate(
      host,
      object : AccessibilityDelegateCompat() {
        override fun onInitializeAccessibilityNodeInfo(
          v: View,
          info: AccessibilityNodeInfoCompat,
        ) {
          super.onInitializeAccessibilityNodeInfo(v, info)
          val current = InlineVideoPlayer.activeProgressFraction ?: entry.lastFraction
          info.className = "android.widget.SeekBar"
          info.rangeInfo = AccessibilityNodeInfoCompat.RangeInfoCompat.obtain(
            AccessibilityNodeInfoCompat.RangeInfoCompat.RANGE_TYPE_FLOAT,
            0f,
            1f,
            current.toFloat(),
          )
          info.addAction(AccessibilityNodeInfoCompat.AccessibilityActionCompat.ACTION_SCROLL_FORWARD)
          info.addAction(AccessibilityNodeInfoCompat.AccessibilityActionCompat.ACTION_SCROLL_BACKWARD)
          info.addAction(AccessibilityNodeInfoCompat.AccessibilityActionCompat.ACTION_SET_PROGRESS)
        }

        override fun performAccessibilityAction(v: View, action: Int, args: Bundle?): Boolean {
          val step = computeTimelineStep()
          val current = InlineVideoPlayer.activeProgressFraction ?: entry.lastFraction
          when (action) {
            AccessibilityNodeInfoCompat.ACTION_SCROLL_FORWARD -> {
              val next = (current + step).coerceIn(0.0, 1.0)
              entry.lastFraction = next
              change.callAndForget("end", next)
              return true
            }
            AccessibilityNodeInfoCompat.ACTION_SCROLL_BACKWARD -> {
              val next = (current - step).coerceIn(0.0, 1.0)
              entry.lastFraction = next
              change.callAndForget("end", next)
              return true
            }
            AccessibilityNodeInfoCompat.AccessibilityActionCompat.ACTION_SET_PROGRESS.id -> {
              val value = args?.getFloat(
                AccessibilityNodeInfoCompat.ACTION_ARGUMENT_PROGRESS_VALUE,
                current.toFloat(),
              )?.toDouble() ?: return false
              if (!value.isFinite()) return false
              val clamped = value.coerceIn(0.0, 1.0)
              entry.lastFraction = clamped
              change.callAndForget("end", clamped)
              return true
            }
          }
          return super.performAccessibilityAction(v, action, args)
        }
      },
    )
  }

  /** Light tick when a scrub starts, like the iOS `UIImpactFeedbackGenerator(style: .light)`. */
  private fun scrubStartHaptic(): Int =
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
      HapticFeedbackConstants.GESTURE_START
    } else {
      HapticFeedbackConstants.CLOCK_TICK
    }

  /**
   * Widens the timeline's touch target past its bounds through the parent's [TouchDelegate].
   * Touches in the margin that no sibling takes reach the timeline (their fractions clamp to
   * `0..1`). A parent that already has another delegate keeps it.
   */
  private fun expandTimelineHitArea(host: View) {
    val parent = host.parent as? View ?: return
    val existing = parent.touchDelegate
    if (existing != null && existing !is TimelineHitDelegate) return
    val density = host.resources.displayMetrics.density
    val bounds = Rect()
    host.getHitRect(bounds)
    bounds.inset(-(TIMELINE_HIT_SLOP_X_DP * density).toInt(), -(TIMELINE_HIT_SLOP_Y_DP * density).toInt())
    if (existing is TimelineHitDelegate && existing.host === host) {
      existing.update(bounds)
    } else {
      parent.touchDelegate = TimelineHitDelegate(bounds, host)
    }
  }

  /** Cancels every scrub in progress (a second finger landed somewhere in the window). */
  private fun cancelTimelineScrubs() {
    for ((host, entry) in timelines) {
      if (entry.pointerId == MotionEvent.INVALID_POINTER_ID || entry.cancelled) continue
      entry.cancelled = true
      host?.parent?.requestDisallowInterceptTouchEvent(false)
      entry.change?.callAndForget("cancel", entry.lastFraction)
    }
  }

  private fun clearTimelineHitArea(host: View) {
    val parent = host.parent as? View ?: return
    if ((parent.touchDelegate as? TimelineHitDelegate)?.host === host) parent.touchDelegate = null
  }

  private fun computeTimelineStep(): Double {
    val dur = InlineVideoPlayer.activeDurationMs
    return if (dur > 0L) (10_000.0 / dur.toDouble()).coerceIn(0.01, 0.25) else 0.05
  }

  // ---- Back Handler (lifecycle-scoped OnBackPressedCallback) ----

  fun setBackHandler(host: View, onBack: Callback<() -> Unit>?) {
    backStack.removeAll { it.host == null || it.host === host }
    if (onBack != null) {
      backStack.add(BackEntry(host, onBack))
    }
    syncBackCallback(runCatching { SuzakuNativeModule.activity() }.getOrNull())
  }

  fun onActivityCreated(activity: ComponentActivity) {
    attachBackCallback(activity)
  }

  fun onActivityReplaced() {
    backCallback?.remove()
    backCallback = null
    backActivityRef = null
  }

  private fun attachBackCallback(activity: ComponentActivity) {
    if (backActivityRef?.get() === activity && backCallback != null) {
      syncBackCallback(activity)
      return
    }
    backCallback?.remove()
    val callback = object : OnBackPressedCallback(false) {
      override fun handleOnBackPressed() {
        val entry = popOrFindActiveBackEntry()
        if (entry != null) {
          entry.onBack.callAndForget()
          syncBackCallback(activity)
        } else {
          // No active view remains; disable and pass through to Activity / Nitro navigation.
          isEnabled = false
          activity.onBackPressedDispatcher.onBackPressed()
        }
      }
    }
    activity.onBackPressedDispatcher.addCallback(activity, callback)
    backActivityRef = WeakReference(activity)
    backCallback = callback
    syncBackCallback(activity)
  }

  private fun popOrFindActiveBackEntry(): BackEntry? {
    backStack.removeAll { it.host == null }
    for (i in backStack.size - 1 downTo 0) {
      val entry = backStack[i]
      val view = entry.host ?: continue
      if (view.isShown) return entry
    }
    return null
  }

  private fun syncBackCallback(activity: ComponentActivity?) {
    backStack.removeAll { it.host == null }
    val hasActive = backStack.any { it.host?.isShown == true }
    if (hasActive && activity != null && (backActivityRef?.get() !== activity || backCallback == null)) {
      attachBackCallback(activity)
    }
    backCallback?.isEnabled = hasActive
  }

  // ---- Hardware Key Command Handler ----

  fun setKeyCommandHandler(host: View, onKey: Callback<(String) -> Unit>?) {
    keyCommandStack.removeAll { it.host == null || it.host === host }
    if (onKey != null) {
      keyCommandStack.add(KeyCommandEntry(host, onKey))
    }
  }

  internal fun triggerTopKeyCommand(key: String): Boolean {
    keyCommandStack.removeAll { it.host == null }
    for (i in keyCommandStack.size - 1 downTo 0) {
      val entry = keyCommandStack[i]
      val view = entry.host ?: continue
      if (!view.isShown || !view.isAttachedToWindow) continue
      entry.onKey.callAndForget(key)
      return true
    }
    return false
  }

  // ---- Accessibility Observer ----

  fun observeAccess(context: Context, callback: Callback<(String) -> Unit>?) {
    stopAccessObserver(context)
    if (callback == null) return
    accessCallback = callback
    val appCtx = context.applicationContext ?: context
    val am = appCtx.getSystemService(Context.ACCESSIBILITY_SERVICE) as? AccessibilityManager
    accessManager = am

    val emit = {
      val json = buildAccessJson(appCtx, am)
      if (json != lastAccessJson) {
        lastAccessJson = json
        accessCallback?.callAndForget(json)
      }
    }

    if (am != null) {
      val listener = AccessibilityManager.TouchExplorationStateChangeListener {
        mainHandler.post { emit() }
      }
      am.addTouchExplorationStateChangeListener(listener)
      touchExplorationListener = listener
    }

    val motionObserver = object : ContentObserver(mainHandler) {
      override fun onChange(selfChange: Boolean) {
        emit()
      }
    }
    runCatching {
      appCtx.contentResolver.registerContentObserver(
        Settings.Global.getUriFor(Settings.Global.ANIMATOR_DURATION_SCALE),
        false,
        motionObserver,
      )
      accessMotionObserver = motionObserver
    }

    emit()
  }

  private fun stopAccessObserver(context: Context?) {
    accessCallback = null
    lastAccessJson = null
    touchExplorationListener?.let { listener ->
      accessManager?.removeTouchExplorationStateChangeListener(listener)
    }
    touchExplorationListener = null
    accessManager = null
    accessMotionObserver?.let { observer ->
      runCatching { (context?.applicationContext ?: context)?.contentResolver?.unregisterContentObserver(observer) }
    }
    accessMotionObserver = null
  }

  private fun buildAccessJson(context: Context, am: AccessibilityManager?): String {
    val screenReader = am?.isTouchExplorationEnabled == true
    val reduceMotion = Motion.reduced(context)
    return JSONObject()
      .put("screenReader", screenReader)
      .put("reduceTransparency", false)
      .put("reduceMotion", reduceMotion)
      .toString()
  }

  /** Resets all state for Robolectric unit tests. */
  internal fun resetForTests(context: Context? = null) {
    pinchHandlers.clear()
    pointTaps.clear()
    edgeDrags.clear()
    timelines.clear()
    backStack.clear()
    keyCommandStack.clear()
    lastTouchStart = null
    backCallback?.remove()
    backCallback = null
    backActivityRef = null
    stopAccessObserver(context)
  }
}
