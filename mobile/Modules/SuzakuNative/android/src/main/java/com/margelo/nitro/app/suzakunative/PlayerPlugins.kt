package com.margelo.nitro.app.suzakunative

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RectF
import android.graphics.drawable.GradientDrawable
import android.os.Handler
import android.os.Looper
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.TextView
import android.os.SystemClock
import androidx.media3.common.C
import androidx.media3.common.Player
import com.margelo.nitro.core.Callback
import com.margelo.nitro.core.callAndForget
import com.margelo.nitroui.runtime.R
import org.json.JSONArray
import org.json.JSONObject

/**
 * What plugins see of the player: the event stream and the strip drawn over the video. The model
 * and the callbacks outlive one player (the app sets them before the player opens and clears the
 * model when its session ends). Main-thread only.
 */
internal object PlayerPlugins {
  var events: Callback<(String) -> Unit>? = null
    set(value) {
      field = value
      // The JS host subscribes after the player's presentation promise resolves.
      if (value != null) monitor?.sample()
    }
  private var monitor: Monitor? = null
  private var hudAction: Callback<(String) -> Unit>? = null
  private var hudModel: String = ""
  private var hudView: HudView? = null

  fun setHud(model: String, action: Callback<(String) -> Unit>?) {
    hudAction = action
    hudModel = model
    hudView?.apply(model)
  }

  /** Adds the strip to the player's container when a model is set. */
  fun attachHud(container: FrameLayout, onSeekFraction: (Double) -> Unit) {
    hudView?.let { (it.parent as? ViewGroup)?.removeView(it) }
    val hud = HudView(container.context, onSeekFraction) { id -> hudAction?.callAndForget(id) }
    val params = FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT, android.view.Gravity.TOP)
    val density = container.resources.displayMetrics.density
    params.topMargin = (68 * density).toInt()
    params.leftMargin = (12 * density).toInt()
    params.rightMargin = (12 * density).toInt()
    container.addView(hud, params)
    hud.apply(hudModel)
    hudView = hud
  }

  fun detachHud(container: FrameLayout) {
    val hud = hudView?.takeIf { it.parent === container } ?: return
    container.removeView(hud)
    hudView = null
  }

  fun setProgress(fraction: Double) { hudView?.setProgress(fraction) }

  private fun emit(type: String, state: String, positionMs: Long, rate: Double, durationMs: Long) {
    val callback = events ?: return
    val body = JSONObject()
      .put("type", type).put("state", state).put("positionMs", positionMs)
      .put("rate", rate).put("durationMs", durationMs).put("wall", System.currentTimeMillis())
    callback.callAndForget(body.toString())
  }

  /**
   * Reports an ExoPlayer to the plugins: a `state` event after every play, pause, buffering,
   * seek, rate change and end, a `tick` about once a second while playing, and `closed` once.
   * Position, rate and the wall-clock time are read together, so a plugin can place the
   * position on its own clock.
   */
  class Monitor(private val player: Player) : Player.Listener {
    private val handler = Handler(Looper.getMainLooper())
    private var running = false
    private var lastTick = 0L

    private val poll = object : Runnable {
      override fun run() {
        if (!running) return
        val duration = duration()
        if (duration > 0) PlayerPlugins.setProgress(player.currentPosition.toDouble() / duration)
        val now = SystemClock.elapsedRealtime()
        if (state() == "playing" && now - lastTick >= 1000) { lastTick = now; emit("tick") }
        handler.postDelayed(this, 100)
      }
    }

    fun start() {
      monitor?.stop(emitClosed = false)
      monitor = this
      running = true
      player.addListener(this)
      lastTick = SystemClock.elapsedRealtime()
      emit("state")
      handler.post(poll)
    }

    fun stop(emitClosed: Boolean) {
      if (!running) return
      running = false
      monitor = null
      handler.removeCallbacks(poll)
      player.removeListener(this)
      if (emitClosed) emit("closed")
    }

    private fun duration(): Long = player.duration.takeIf { it != C.TIME_UNSET && it > 0 } ?: 0L

    private fun state(): String = when {
      player.playbackState == Player.STATE_ENDED -> "ended"
      player.playbackState == Player.STATE_BUFFERING && player.playWhenReady -> "buffering"
      player.isPlaying -> "playing"
      else -> "paused"
    }

    private fun emit(type: String) {
      val state = if (type == "closed") "paused" else state()
      PlayerPlugins.emit(type, state, player.currentPosition, player.playbackParameters.speed.toDouble(), duration())
    }

    fun sample() {
      if (!running) return
      lastTick = SystemClock.elapsedRealtime()
      emit("state")
    }

    // Media3 batches the simultaneous state changes from one seek or play into one callback.
    override fun onEvents(player: Player, events: Player.Events) {
      if (events.containsAny(
          Player.EVENT_IS_PLAYING_CHANGED, Player.EVENT_PLAYBACK_STATE_CHANGED,
          Player.EVENT_PLAY_WHEN_READY_CHANGED, Player.EVENT_PLAYBACK_PARAMETERS_CHANGED,
          Player.EVENT_POSITION_DISCONTINUITY,
        )) sample()
    }
  }

  /** A heatmap with a live marker; tapping or dragging it seeks. */
  private class HeatView(context: Context, private val onSeek: (Double) -> Unit) : View(context) {
    init { contentDescription = L10n.text(context, R.string.suzaku_timeline_heatmap) }
    var heat: DoubleArray = DoubleArray(0)
      set(value) { field = value; invalidate() }
    var progress = 0.0
      set(value) { field = value; invalidate() }
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val clip = RectF()

    override fun onDraw(canvas: Canvas) {
      val w = width.toFloat()
      val h = height.toFloat()
      clip.set(0f, 0f, w, h)
      val save = canvas.save()
      val path = android.graphics.Path().apply { addRoundRect(clip, 12f, 12f, android.graphics.Path.Direction.CW) }
      canvas.clipPath(path)
      paint.color = Color.argb(26, 255, 255, 255)
      canvas.drawRect(clip, paint)
      if (heat.isNotEmpty()) {
        val bar = w / heat.size
        for ((i, value) in heat.withIndex()) {
          if (value <= 0.01) continue
          val v = value.coerceIn(0.0, 1.0).toFloat()
          paint.color = Color.HSVToColor(floatArrayOf(40f - 40f * v, 0.85f, 0.55f + 0.45f * v))
          val bh = Math.max(4f, h * (0.25f + 0.75f * v))
          canvas.drawRect(i * bar, h - bh, (i + 1) * bar + 1f, h, paint)
        }
      }
      paint.color = Color.WHITE
      val x = (w * progress).toFloat()
      canvas.drawRect(x - 2f, 0f, x + 2f, h, paint)
      canvas.restoreToCount(save)
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
      if (width <= 0) return false
      when (event.actionMasked) {
        MotionEvent.ACTION_DOWN -> parent.requestDisallowInterceptTouchEvent(true)
        MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> parent.requestDisallowInterceptTouchEvent(false)
      }
      if (event.actionMasked == MotionEvent.ACTION_DOWN || event.actionMasked == MotionEvent.ACTION_MOVE || event.actionMasked == MotionEvent.ACTION_UP) {
        onSeek((event.x / width).toDouble().coerceIn(0.0, 1.0))
      }
      return true
    }
  }

  private class HudView(context: Context, onSeek: (Double) -> Unit, private val action: (String) -> Unit) : LinearLayout(context) {
    private val density = resources.displayMetrics.density
    private val status = TextView(context).apply {
      setTextColor(Color.argb(217, 255, 255, 255))
      textSize = 12f
      maxLines = 2
      ellipsize = android.text.TextUtils.TruncateAt.END
    }
    private val heat = HeatView(context, onSeek)
    private val chips = LinearLayout(context).apply { orientation = HORIZONTAL }
    private val scroll = HorizontalScrollView(context).apply { isHorizontalScrollBarEnabled = false; addView(chips) }

    init {
      orientation = VERTICAL
      val pad = (10 * density).toInt()
      setPadding(pad + 2, pad, pad + 2, pad)
      background = GradientDrawable().apply { cornerRadius = 14 * density; setColor(Color.argb(150, 20, 20, 24)) }
      addView(status)
      addView(heat, LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, (28 * density).toInt()).apply { topMargin = (8 * density).toInt() })
      addView(scroll, LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, (40 * density).toInt()).apply { topMargin = (8 * density).toInt() })
    }

    fun setProgress(fraction: Double) {
      if (visibility == VISIBLE && heat.progress != fraction) heat.progress = fraction.coerceIn(0.0, 1.0)
    }

    fun apply(json: String) {
      val model = if (json.isBlank()) null else runCatching { JSONObject(json) }.getOrNull()
      if (model == null) { visibility = GONE; return }
      visibility = VISIBLE
      status.text = model.optString("status")
      val heatArray = model.optJSONArray("heat") ?: JSONArray()
      heat.heat = DoubleArray(heatArray.length()) { heatArray.optDouble(it, 0.0) }
      heat.visibility = if (heatArray.length() == 0) GONE else VISIBLE
      chips.removeAllViews()
      val list = model.optJSONArray("chips") ?: JSONArray()
      for (i in 0 until list.length()) {
        val chip = list.optJSONObject(i) ?: continue
        val on = chip.optBoolean("on", false)
        val button = TextView(context).apply {
          text = chip.optString("label")
          textSize = 13f
          setTypeface(typeface, android.graphics.Typeface.BOLD)
          gravity = android.view.Gravity.CENTER
          setTextColor(if (on) Color.BLACK else Color.WHITE)
          background = GradientDrawable().apply { cornerRadius = 20 * density; setColor(if (on) Color.argb(230, 255, 255, 255) else Color.argb(41, 255, 255, 255)) }
          val h = (14 * density).toInt()
          setPadding(h, 0, h, 0)
          minHeight = (36 * density).toInt()
          contentDescription = chip.optString("label")
          val id = chip.optString("id")
          setOnClickListener { action(id) }
        }
        chips.addView(button, LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, (36 * density).toInt()).apply { rightMargin = (8 * density).toInt() })
      }
    }
  }
}
