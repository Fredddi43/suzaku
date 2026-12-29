package com.margelo.nitro.app.suzakunative

import android.app.Dialog
import android.content.Context
import android.content.res.Configuration
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Rect
import android.graphics.RectF
import android.graphics.drawable.ColorDrawable
import android.graphics.drawable.Drawable
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.RippleDrawable
import android.content.res.ColorStateList
import android.os.Handler
import android.os.Looper
import android.util.TypedValue
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.view.ViewGroup
import android.view.Window
import android.view.WindowManager
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.drawToBitmap
import com.margelo.nitro.core.Callback
import com.margelo.nitro.core.callAndForget
import com.margelo.nitroui.runtime.R
import java.util.WeakHashMap
import kotlin.coroutines.resume
import org.json.JSONObject

private fun Context.dp(value: Float) = value * resources.displayMetrics.density
private fun Context.dpi(value: Float) = (value * resources.displayMetrics.density).toInt()
private fun Context.isNight() = (resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES

/** Colors for the native popups, following the system light or dark setting. */
internal class Surface(context: Context) {
  val night = context.isNight()
  val card = if (night) Color.rgb(38, 38, 42) else Color.rgb(250, 250, 250)
  val text = if (night) Color.WHITE else Color.rgb(24, 24, 27)
  val secondary = if (night) Color.argb(170, 255, 255, 255) else Color.argb(150, 0, 0, 0)
  val accent = if (night) Color.rgb(255, 128, 102) else Color.rgb(182, 49, 28)
  val divider = if (night) Color.argb(36, 255, 255, 255) else Color.argb(24, 0, 0, 0)
  val destructive = if (night) Color.rgb(255, 105, 97) else Color.rgb(200, 40, 30)
  val ripple = if (night) Color.argb(40, 255, 255, 255) else Color.argb(28, 0, 0, 0)
  fun rowBackground(context: Context): Drawable = RippleDrawable(ColorStateList.valueOf(ripple), null, ColorDrawable(Color.WHITE))
}

/**
 * One window-level touch observer per Activity. It never takes part in gesture recognition: the
 * NitroUI gesture dispatcher keeps working on every view, and this watcher only
 * - closes the keyboard when the user taps outside the field's box or drags (the iOS `KeyboardSupport` rules),
 * - recognises a long press on a tile that registered a media menu and swallows the rest of that touch.
 */
internal object WindowTouch {
  private val installed = WeakHashMap<Window, Boolean>()
  private val mainHandler = Handler(Looper.getMainLooper())

  fun install(activity: ComponentActivity) {
    val window = activity.window ?: return
    if (installed.put(window, true) != null) return
    val original = window.callback
    window.callback = object : Window.Callback by original {
      private var down: MotionEvent? = null
      private var keyboardArmed = false
      private var longPress: Runnable? = null
      private var swallowing = false
      private val gestures = WorkspaceGestures.WindowTracker(activity)

      override fun dispatchTouchEvent(event: MotionEvent): Boolean {
        val slop = ViewConfiguration.get(activity).scaledTouchSlop
        if (!swallowing && gestures.onTouchEvent(event, original)) {
          longPress?.let { mainHandler.removeCallbacks(it) }
          longPress = null
          keyboardArmed = false
          down?.recycle(); down = null
          return true
        }
        when (event.actionMasked) {
          MotionEvent.ACTION_DOWN -> {
            swallowing = false
            longPress?.let { mainHandler.removeCallbacks(it) }
            longPress = null
            down?.recycle()
            down = MotionEvent.obtain(event)
            keyboardArmed = Keyboard.outsideField(activity, event.rawX, event.rawY)
            val entry = MediaMenus.find(event.rawX, event.rawY)
            if (entry != null && event.pointerCount == 1) {
              val task = Runnable {
                longPress = null
                val start = down
                if (start != null && !activity.isFinishing && !activity.isDestroyed &&
                    MediaMenus.find(start.rawX, start.rawY) === entry) {
                  swallowing = true
                  gestures.cancelPointTap()
                  val cancel = MotionEvent.obtain(start)
                  cancel.action = MotionEvent.ACTION_CANCEL
                  original.dispatchTouchEvent(cancel)
                  cancel.recycle()
                  keyboardArmed = false
                  MediaMenus.show(activity, entry)
                }
              }
              longPress = task
              mainHandler.postDelayed(task, ViewConfiguration.getLongPressTimeout().toLong())
            }
          }
          MotionEvent.ACTION_MOVE -> {
            val start = down
            if (start != null && (Math.hypot((event.rawX - start.rawX).toDouble(), (event.rawY - start.rawY).toDouble()) > slop || event.pointerCount > 1)) {
              longPress?.let { mainHandler.removeCallbacks(it) }
              longPress = null
              if (keyboardArmed) { keyboardArmed = false; Keyboard.hide(activity) }
            }
          }
          MotionEvent.ACTION_POINTER_DOWN -> { longPress?.let { mainHandler.removeCallbacks(it) }; longPress = null }
          MotionEvent.ACTION_UP -> {
            longPress?.let { mainHandler.removeCallbacks(it) }
            longPress = null
            val tapOutside = keyboardArmed
            keyboardArmed = false
            down?.recycle(); down = null
            if (swallowing) { swallowing = false; return true }
            val handled = original.dispatchTouchEvent(event)
            if (tapOutside && Keyboard.outsideField(activity, event.rawX, event.rawY)) Keyboard.hide(activity)
            return handled
          }
          MotionEvent.ACTION_CANCEL -> {
            longPress?.let { mainHandler.removeCallbacks(it) }
            longPress = null
            keyboardArmed = false
            down?.recycle(); down = null
            if (swallowing) { swallowing = false; return true }
          }
        }
        if (swallowing) return true
        return original.dispatchTouchEvent(event)
      }

      override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (event.action == KeyEvent.ACTION_DOWN && event.hasNoModifiers() && activity.currentFocus !is EditText) {
          val key = when (event.keyCode) {
            KeyEvent.KEYCODE_COMMA -> ","
            KeyEvent.KEYCODE_PERIOD -> "."
            else -> null
          }
          if (key != null && WorkspaceGestures.triggerTopKeyCommand(key)) {
            return true
          }
        }
        return original.dispatchKeyEvent(event)
      }
    }
  }
}

/** The keyboard rules of the iOS `KeyboardSupport`: tap outside or drag closes it, Return closes single-line fields. */
internal object Keyboard {
  private fun imeVisible(activity: ComponentActivity): Boolean =
    ViewCompat.getRootWindowInsets(activity.window.decorView)?.isVisible(WindowInsetsCompat.Type.ime()) == true

  fun hide(activity: ComponentActivity) {
    val focus = activity.currentFocus
    val manager = activity.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager
    (focus ?: activity.window.decorView).let { manager?.hideSoftInputFromWindow(it.windowToken, 0) }
    if (focus is EditText) focus.clearFocus()
  }

  /** The visible box around an input: the nearest rounded ancestor of a field-sized height. */
  private fun box(input: View): View {
    val limit = input.resources.displayMetrics.density * 160
    var node: View? = input
    var depth = 0
    while (node != null && depth < 6 && node !== input.rootView) {
      val drawable = node.background
      val rounded = (drawable as? GradientDrawable)?.let { it.cornerRadius > 0f || it.cornerRadii?.any { r -> r > 0f } == true } == true
      if (rounded && node.height <= limit) return node
      node = node.parent as? View
      depth++
    }
    return input
  }

  /** True when the keyboard is up and the touch lands outside the editing field's box. */
  fun outsideField(activity: ComponentActivity, x: Float, y: Float): Boolean {
    val focus = activity.currentFocus as? EditText ?: return false
    if (!imeVisible(activity)) return false
    val rect = Rect()
    val location = IntArray(2)
    val area = box(focus)
    area.getLocationOnScreen(location)
    rect.set(location[0], location[1], location[0] + area.width, location[1] + area.height)
    return !rect.contains(x.toInt(), y.toInt())
  }

  /** Done action on single-line fields: hide the keyboard and run [onReturn]. */
  fun configure(field: EditText, placeholder: String, secure: Boolean, address: Boolean, onReturn: Callback<() -> Unit>?) {
    // TextView.isSingleLine was added in API 29. NitroUI sets this flag on multiline inputs.
    val single = field.inputType and android.text.InputType.TYPE_TEXT_FLAG_MULTI_LINE == 0
    if (secure || address) {
      val variation = if (secure) android.text.InputType.TYPE_TEXT_VARIATION_PASSWORD else android.text.InputType.TYPE_TEXT_VARIATION_URI
      field.inputType = android.text.InputType.TYPE_CLASS_TEXT or variation or android.text.InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
      if (secure) field.transformationMethod = android.text.method.PasswordTransformationMethod.getInstance()
      field.setSingleLine(single)
      field.importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO
    }
    if (single) {
      field.imeOptions = EditorInfo.IME_ACTION_DONE or EditorInfo.IME_FLAG_NO_EXTRACT_UI
      field.setOnEditorActionListener { view, actionId, event ->
        if (actionId == EditorInfo.IME_ACTION_DONE || (event != null && event.keyCode == KeyEvent.KEYCODE_ENTER && event.action == KeyEvent.ACTION_DOWN)) {
          val manager = view.context.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager
          manager?.hideSoftInputFromWindow(view.windowToken, 0)
          view.clearFocus()
          onReturn?.callAndForget()
          true
        } else false
      }
    }
    field.setTextSize(TypedValue.COMPLEX_UNIT_SP, 17f)
    if (placeholder.isNotEmpty()) {
      field.hint = placeholder
      field.contentDescription = placeholder
      field.setHintTextColor(if (field.context.isNight()) Color.rgb(191, 191, 191) else Color.rgb(92, 92, 92))
    }
    // Reveal the focused field above the keyboard, like iOS's InputVisibility.
    field.setOnFocusChangeListener { view, focused -> if (focused) view.postDelayed({ view.requestRectangleOnScreen(Rect(0, 0, view.width, view.height + view.context.dpi(72f))) }, 250) }
  }
}

internal class MediaEntry(host: View, val favorite: Boolean, val action: Callback<(String) -> Unit>) {
  private val ref = java.lang.ref.WeakReference(host)
  val host: View? get() = ref.get()
  val accessibilityIds = ArrayList<Int>(4)
}

/** Tiles that registered a long-press menu (the Android counterpart of `UIContextMenuInteraction`). */
internal object MediaMenus {
  private val entries = WeakHashMap<View, MediaEntry>()
  var active: Session? = null

  fun configure(host: View, favorite: Boolean, action: Callback<(String) -> Unit>?) {
    entries.remove(host)?.accessibilityIds?.forEach { ViewCompat.removeAccessibilityAction(host, it) }
    if (action == null) return
    val entry = MediaEntry(host, favorite, action)
    entries[host] = entry
    // TalkBack: the same four actions as VoiceOver's custom actions.
    for (label in listOf("Select", if (favorite) "Unfavorite" else "Favorite", "Rate", "More actions")) {
      entry.accessibilityIds += ViewCompat.addAccessibilityAction(host, L10n.command(host.context, label)) { _, _ -> action.callAndForget(label); true }
    }
  }

  private fun coversPoint(view: View, rawX: Float, rawY: Float): Boolean {
    if (!view.isShown || view.alpha <= 0f) return false
    val rect = Rect()
    if (!WorkspaceGestures.viewScreenRect(view, rect)) return false
    if (!rect.contains(rawX.toInt(), rawY.toInt())) return false
    if (view.isClickable || view.isFocusable || view.background != null || view is EditText) return true
    val group = view as? ViewGroup ?: return false
    for (i in group.childCount - 1 downTo 0) {
      if (coversPoint(group.getChildAt(i), rawX, rawY)) return true
    }
    return false
  }

  /** True when a modal sheet, sidebar, or overlaying sibling covers [target] at screen `(rawX, rawY)`. */
  private fun isOccludedAt(target: View, rawX: Float, rawY: Float): Boolean {
    var current: View = target
    while (true) {
      if (current.importantForAccessibility == View.IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS) {
        return true
      }
      val parent = current.parent as? ViewGroup ?: break
      val currentIndex = parent.indexOfChild(current)
      val currentZ = current.z
      for (i in 0 until parent.childCount) {
        if (i == currentIndex) continue
        val sibling = parent.getChildAt(i)
        val drawnAbove = sibling.z > currentZ || (sibling.z == currentZ && i > currentIndex)
        if (drawnAbove && coversPoint(sibling, rawX, rawY)) return true
      }
      current = parent
    }
    return false
  }

  fun find(x: Float, y: Float): MediaEntry? {
    var best: MediaEntry? = null
    var bestArea = Long.MAX_VALUE
    val rect = Rect()
    for (entry in entries.values.toList()) {
      val view = entry.host ?: continue
      if (!WorkspaceGestures.viewScreenRect(view, rect)) continue
      if (!rect.contains(x.toInt(), y.toInt())) continue
      if (isOccludedAt(view, x, y)) continue
      val area = rect.width().toLong() * rect.height()
      if (area < bestArea) { best = entry; bestArea = area }
    }
    return best
  }

  class Session(val entry: MediaEntry, val dialog: Dialog, val image: ImageView, val loopHost: FrameLayout) {
    var loop: LoopPlayer? = null
    fun close() {
      loop?.release(); loop = null
      if (dialog.isShowing) dialog.dismiss()
      if (active === this) active = null
    }
  }

  fun show(activity: ComponentActivity, entry: MediaEntry) {
    active?.close()
    val host = entry.host ?: return
    host.performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
    val surface = Surface(activity)
    val dialog = Dialog(activity, android.R.style.Theme_Translucent_NoTitleBar)
    val card = LinearLayout(activity).apply {
      orientation = LinearLayout.VERTICAL
      background = GradientDrawable().apply { cornerRadius = activity.dp(18f); setColor(surface.card) }
      clipToOutline = true
      elevation = activity.dp(12f)
    }
    val width = (activity.resources.displayMetrics.widthPixels - activity.dpi(48f)).coerceIn(1, activity.dpi(320f))
    // The decoded tile (without the grid's crop) as the held preview; the cached thumbnail refines it.
    val bitmap = runCatching { host.drawToBitmap() }.getOrNull()
    val aspect = if (bitmap != null && bitmap.height > 0) bitmap.width.toFloat() / bitmap.height else 1f
    val maxHeight = minOf(activity.dpi(360f), (activity.resources.displayMetrics.heightPixels * 0.42f).toInt()).coerceAtLeast(1)
    val previewHeight = (width / aspect).toInt().coerceIn(minOf(activity.dpi(160f), maxHeight), maxHeight)
    val loopHost = FrameLayout(activity)
    val image = ImageView(activity).apply { scaleType = ImageView.ScaleType.FIT_CENTER; setBackgroundColor(Color.BLACK); setImageBitmap(bitmap) }
    val preview = FrameLayout(activity).apply { addView(image, FrameLayout.LayoutParams(-1, -1)); addView(loopHost, FrameLayout.LayoutParams(-1, -1)) }
    card.addView(preview, LinearLayout.LayoutParams(width, previewHeight))
    val session = Session(entry, dialog, image, loopHost)
    // `command` is the English name JavaScript matches on; the row shows its translation.
    fun row(command: String, destructive: Boolean = false, onClick: () -> Unit): TextView = TextView(activity).apply {
      val label = L10n.command(activity, command)
      text = label
      setTextSize(TypedValue.COMPLEX_UNIT_SP, 16f)
      setTextColor(if (destructive) surface.destructive else surface.text)
      gravity = Gravity.CENTER_VERTICAL
      setPadding(activity.dpi(18f), 0, activity.dpi(18f), 0)
      background = surface.rowBackground(activity)
      isClickable = true
      contentDescription = label
      setOnClickListener { onClick() }
    }
    val menu = LinearLayout(activity).apply { orientation = LinearLayout.VERTICAL }
    fun add(view: View) = menu.addView(view, LinearLayout.LayoutParams(-1, activity.dpi(50f)))
    fun pick(label: String) { session.close(); entry.action.callAndForget(label) }
    preview.contentDescription = L10n.command(activity, "Open")
    preview.setOnClickListener { pick("Open") }
    fun divider() = menu.addView(View(activity).apply { setBackgroundColor(surface.divider) }, LinearLayout.LayoutParams(-1, 1))
    add(row("Select") { pick("Select") })
    add(row(if (entry.favorite) "Unfavorite" else "Favorite") { pick(if (entry.favorite) "Unfavorite" else "Favorite") })
    val ratings = LinearLayout(activity).apply { orientation = LinearLayout.VERTICAL; visibility = View.GONE }
    for (stars in 1..5) ratings.addView(row(if (stars == 1) "1 star" else "$stars stars") { pick(if (stars == 1) "1 star" else "$stars stars") }.apply { setPadding(activity.dpi(34f), 0, activity.dpi(18f), 0) }, LinearLayout.LayoutParams(-1, activity.dpi(44f)))
    ratings.addView(row("Clear rating") { pick("Clear rating") }.apply { setPadding(activity.dpi(34f), 0, activity.dpi(18f), 0) }, LinearLayout.LayoutParams(-1, activity.dpi(44f)))
    add(row("Rate") { ratings.visibility = if (ratings.visibility == View.GONE) View.VISIBLE else View.GONE })
    menu.addView(ratings)
    add(row("Add to folder") { pick("Add to folder") })
    add(row("Share") { pick("Share") })
    divider()
    add(row("Move to Trash", destructive = true) { pick("Move to Trash") })
    val scroller = ScrollView(activity).apply { addView(menu) }
    card.addView(scroller, LinearLayout.LayoutParams(width, ViewGroup.LayoutParams.WRAP_CONTENT))
    card.layoutParams = ViewGroup.LayoutParams(width, ViewGroup.LayoutParams.WRAP_CONTENT)
    dialog.setContentView(card)
    dialog.window?.apply {
      setBackgroundDrawable(ColorDrawable(Color.TRANSPARENT))
      setLayout(width, WindowManager.LayoutParams.WRAP_CONTENT)
      setGravity(Gravity.CENTER)
      addFlags(WindowManager.LayoutParams.FLAG_DIM_BEHIND)
      setDimAmount(0.45f)
    }
    dialog.setCanceledOnTouchOutside(true)
    val observer = androidx.lifecycle.LifecycleEventObserver { _, event ->
      if (event == androidx.lifecycle.Lifecycle.Event.ON_DESTROY) session.close()
    }
    activity.lifecycle.addObserver(observer)
    dialog.setOnDismissListener {
      activity.lifecycle.removeObserver(observer)
      session.close()
    }
    active = session
    dialog.show()
    // Let the app start the cached still and the loop for the held tile.
    entry.action.callAndForget("Preview")
  }

  /** Replaces the held tile's preview with the encoded thumbnail from the cache. */
  fun previewThumbnail(host: View, relPath: String) {
    val session = active?.takeIf { it.entry.host === host } ?: return
    if (!relPath.startsWith("libraries/") || !relPath.contains("/thumbnail/")) return
    val file = OfflineCache.file(relPath)
    Thread {
      val options = BitmapFactory.Options().apply { inJustDecodeBounds = true }
      BitmapFactory.decodeFile(file.path, options)
      if (options.outWidth <= 0) return@Thread
      var sample = 1
      while (maxOf(options.outWidth, options.outHeight) / sample > 1080) sample *= 2
      val bitmap = BitmapFactory.decodeFile(file.path, BitmapFactory.Options().apply { inSampleSize = sample }) ?: return@Thread
      Handler(Looper.getMainLooper()).post { if (active === session) session.image.setImageBitmap(bitmap) }
    }.start()
  }

  fun loop(host: View, url: String, token: String): Boolean {
    // A URL may arrive after the held popup closed. Never fall through to a grid player.
    val session = active?.takeIf { it.entry.host === host } ?: return entries.containsKey(host)
    session.loop?.release(); session.loop = null
    if (url.isEmpty() || Motion.reduced(host.context)) return true
    session.loop = LoopPlayer.attach(session.loopHost, url, token)
    return true
  }
}

/** Reduce Motion on Android: animations switched off in the system settings. */
internal object Motion {
  fun reduced(context: Context): Boolean = runCatching {
    android.provider.Settings.Global.getFloat(context.contentResolver, android.provider.Settings.Global.ANIMATOR_DURATION_SCALE, 1f) == 0f
  }.getOrDefault(false)
}

/** A native action menu on a view (the popup menu the iOS `UIButton.menu` becomes). */
internal object Menus {
  suspend fun choose(activity: ComponentActivity, spec: JSONObject): String {
    val labels = (0 until (spec.optJSONArray("choices")?.length() ?: 0)).map { spec.getJSONArray("choices").getString(it) }
    val destructive = spec.optString("destructive")
    return kotlinx.coroutines.suspendCancellableCoroutine<String> { continuation ->
      val surface = Surface(activity)
      val list = android.widget.ListView(activity)
      val message = spec.optString("message")
      if (message.isNotEmpty()) list.addHeaderView(TextView(activity).apply {
        text = message
        setPadding(activity.dpi(24f), activity.dpi(4f), activity.dpi(24f), activity.dpi(12f))
      }, null, false)
      list.adapter = object : android.widget.ArrayAdapter<String>(activity, android.R.layout.simple_list_item_1, labels) {
        override fun getView(position: Int, convert: View?, parent: ViewGroup): View {
          val row = super.getView(position, convert, parent) as TextView
          row.setTextColor(if (labels[position] == destructive) surface.destructive else surface.text)
          return row
        }
      }
      val builder = android.app.AlertDialog.Builder(activity).setTitle(spec.optString("title")).setView(list)
      builder.setNegativeButton(spec.optString("cancel").ifEmpty { L10n.text(activity, R.string.suzaku_cancel) }, null)
      val dialog = builder.create()
      list.setOnItemClickListener { _, _, position, _ ->
        val index = position - list.headerViewsCount
        if (index in labels.indices && continuation.isActive) { continuation.resume(labels[index]); dialog.dismiss() }
      }
      val observer = androidx.lifecycle.LifecycleEventObserver { _, event ->
        if (event == androidx.lifecycle.Lifecycle.Event.ON_DESTROY) dialog.dismiss()
      }
      activity.lifecycle.addObserver(observer)
      dialog.setOnDismissListener {
        activity.lifecycle.removeObserver(observer)
        if (continuation.isActive) continuation.resume("")
      }
      continuation.invokeOnCancellation { activity.runOnUiThread { dialog.dismiss() } }
      dialog.show()
    }
  }

  fun configure(host: View, options: String, action: Callback<(String) -> Unit>?) {
    host.setOnClickListener(null)
    host.isClickable = false
    if (action == null || options.isEmpty()) return
    val model = runCatching { JSONObject(options) }.getOrNull() ?: return
    val choices = model.optJSONArray("choices")?.let { array -> (0 until array.length()).map { array.getString(it) } } ?: emptyList()
    val label = model.optString("label").ifEmpty { model.optString("title") }
    val selected = model.optString("selected")
    val destructive = model.optString("destructive")
    val disabled = model.optJSONArray("disabled")?.let { array -> (0 until array.length()).map { array.getString(it) } }?.toSet() ?: emptySet()
    val groups = model.optJSONArray("groups")?.let { array ->
      (0 until array.length()).map { index ->
        val group = array.getJSONObject(index)
        group.optString("title") to group.getJSONArray("choices").let { c -> (0 until c.length()).map { c.getString(it) } }
      }
    } ?: emptyList()
    host.contentDescription = if (selected.isNotEmpty()) "$label, $selected" else label
    host.isClickable = true
    host.setOnClickListener { view ->
      val popup = android.widget.PopupMenu(view.context, view, Gravity.END)
      val menu = popup.menu
      val labels = ArrayList<String>()
      fun add(target: android.view.Menu, text: String) {
        // Submenu parents use Menu.NONE (zero). Only leaves have a callback.
        val item = target.add(0, labels.size + 1, 0, if (text == destructive) android.text.SpannableString(text).apply {
          setSpan(android.text.style.ForegroundColorSpan(Surface(view.context).destructive), 0, text.length, 0)
        } else text)
        labels.add(text)
        item.isEnabled = text !in disabled
        if (text == selected) { item.isCheckable = true; item.isChecked = true }
      }
      for (text in choices) {
        if (text == destructive) continue
        val group = groups.firstOrNull { text in it.second }
        if (group == null) add(menu, text)
        else if (text == group.second.first()) {
          val sub = menu.addSubMenu(group.first)
          for (child in group.second) add(sub, child)
        }
      }
      if (destructive.isNotEmpty() && destructive in choices) add(menu, destructive)
      popup.setOnMenuItemClickListener { item ->
        val text = labels.getOrNull(item.itemId - 1) ?: return@setOnMenuItemClickListener false
        action.callAndForget(text)
        true
      }
      popup.show()
    }
  }
}

/** Keep the still visible until Media3 has painted a frame. Buffering after playback starts
 * keeps the last decoded frame. A failed preview falls back to the still beneath it.
 */
internal class PreviewTexture(context: Context) : android.view.TextureView(context), androidx.media3.common.Player.Listener {
  private var aspect = 0.0

  init {
    isOpaque = false
    alpha = 0f
  }

  override fun onRenderedFirstFrame() { alpha = 1f }
  override fun onPlayerError(error: androidx.media3.common.PlaybackException) { alpha = 0f }

  override fun onVideoSizeChanged(videoSize: androidx.media3.common.VideoSize) {
    if (videoSize.width <= 0 || videoSize.height <= 0) return
    aspect = videoSize.width * videoSize.pixelWidthHeightRatio.toDouble() / videoSize.height
    fit()
  }

  override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
    super.onSizeChanged(w, h, oldw, oldh)
    fit()
  }

  private fun fit() {
    val rect = fitMedia(width, height, aspect) ?: return
    scaleX = rect.width() / width
    scaleY = rect.height() / height
  }
}

/** A looping, muted preview inside a host view or the held-tile preview. */
internal class LoopPlayer private constructor(private val texture: PreviewTexture, private val player: androidx.media3.exoplayer.ExoPlayer, private val onRelease: () -> Unit) {
  fun release() {
    player.removeListener(texture)
    player.release()
    onRelease()
  }

  companion object {
    /** Adds a [android.view.TextureView] filling [container] (a FrameLayout in a popup). */
    fun attach(container: FrameLayout, url: String, token: String): LoopPlayer? {
      val context = container.context
      val texture = PreviewTexture(context)
      container.addView(texture, FrameLayout.LayoutParams(-1, -1))
      return start(texture, context, url, token) { container.removeView(texture) }
    }

    /** Draws into [host]'s overlay; the host's own children stay untouched. */
    fun overlay(host: View, url: String, token: String): LoopPlayer? {
      val group = host as? ViewGroup ?: return null
      val context = host.context
      val texture = PreviewTexture(context)
      val overlay = group.overlay
      overlay.add(texture)
      fun layout() { texture.layout(0, 0, group.width, group.height) }
      layout()
      val listener = View.OnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> layout() }
      group.addOnLayoutChangeListener(listener)
      return start(texture, context, url, token) { group.removeOnLayoutChangeListener(listener); overlay.remove(texture) }
    }

    private fun start(texture: PreviewTexture, context: Context, url: String, token: String, onRelease: () -> Unit): LoopPlayer? {
      val uri = android.net.Uri.parse(url)
      val scheme = uri.scheme?.lowercase()
      if (scheme != "http" && scheme != "https" && scheme != "file") { onRelease(); return null }
      if (scheme == "file") runCatching { OfflineCache.requireInside(java.io.File(uri.path.orEmpty())) }.onFailure { onRelease(); return null }
      val player = PlayerFactory.create(context, token.takeIf { scheme != "file" }.orEmpty())
      player.addListener(texture)
      player.volume = 0f
      player.repeatMode = androidx.media3.common.Player.REPEAT_MODE_ONE
      player.setVideoTextureView(texture)
      player.setMediaItem(androidx.media3.common.MediaItem.fromUri(uri))
      player.prepare()
      player.playWhenReady = true
      return LoopPlayer(texture, player, onRelease)
    }
  }
}

/** Per-host overlays and small view effects the app asks for. */
internal object Effects {
  private val loops = WeakHashMap<View, LoopPlayer>()
  private val releaseOnDetach = object : View.OnAttachStateChangeListener {
    override fun onViewAttachedToWindow(view: View) = Unit
    override fun onViewDetachedFromWindow(view: View) {
      view.removeOnAttachStateChangeListener(this)
      loops.remove(view)?.release()
    }
  }
  private val tiles = WeakHashMap<View, UploadTile>()
  private val modals = WeakHashMap<View, List<Pair<View, Int>>>()

  fun loop(host: View, url: String, token: String) {
    host.removeOnAttachStateChangeListener(releaseOnDetach)
    loops.remove(host)?.release()
    if (MediaMenus.loop(host, url, token)) return
    if (url.isEmpty() || Motion.reduced(host.context)) return
    LoopPlayer.overlay(host, url, token)?.let {
      loops[host] = it
      host.addOnAttachStateChangeListener(releaseOnDetach)
    }
  }

  fun transfer(host: View, path: String, percent: Double) {
    if (!path.startsWith("uploads/") || !path.endsWith(".transfer")) return
    val file = runCatching { OfflineCache.file(path) }.getOrNull() ?: return
    val tile = tiles.getOrPut(host) { UploadTile(host).also { host.overlay.add(it) } }
    tile.setProgress(percent)
    if (tile.path != path) {
      tile.path = path
      tile.image = null
      tile.invalidateSelf()
      Thread {
        if (!file.isFile) return@Thread
        val options = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeFile(file.path, options)
        if (options.outWidth <= 0) return@Thread
        var sample = 1
        while (maxOf(options.outWidth, options.outHeight) / sample > 288) sample *= 2
        val bitmap = BitmapFactory.decodeFile(file.path, BitmapFactory.Options().apply { inSampleSize = sample }) ?: return@Thread
        host.post { if (tile.path == path) { tile.image = bitmap; tile.invalidateSelf() } }
      }.start()
    }
  }

  /** A circle with the file's thumbnail and a progress ring. */
  class UploadTile(private val host: View) : Drawable() {
    var path = ""
    var image: Bitmap? = null
    private var percent = -1.0
    private val ring = Paint(Paint.ANTI_ALIAS_FLAG).apply { style = Paint.Style.STROKE; strokeCap = Paint.Cap.ROUND; strokeWidth = host.context.dp(3f); color = Surface(host.context).accent }
    private val fill = Paint(Paint.ANTI_ALIAS_FLAG or Paint.FILTER_BITMAP_FLAG).apply { color = Color.argb(60, 128, 128, 128) }
    fun setProgress(value: Double) { percent = value; invalidateSelf() }
    override fun draw(canvas: Canvas) {
      val density = host.resources.displayMetrics.density
      val size = 48 * density
      val cx = size / 2; val cy = host.height.coerceAtLeast((size).toInt()) / 2f
      val radius = 18 * density
      val save = canvas.save()
      val clip = android.graphics.Path().apply { addCircle(cx, cy, radius, android.graphics.Path.Direction.CW) }
      canvas.clipPath(clip)
      val bitmap = image
      if (bitmap != null) canvas.drawBitmap(bitmap, null, RectF(cx - radius, cy - radius, cx + radius, cy + radius), fill) else canvas.drawCircle(cx, cy, radius, fill)
      canvas.restoreToCount(save)
      if (percent >= 0) canvas.drawArc(RectF(cx - 22 * density, cy - 22 * density, cx + 22 * density, cy + 22 * density), -90f, (360 * (percent / 100).coerceIn(0.0, 1.0)).toFloat(), false, ring)
    }
    override fun setAlpha(alpha: Int) {}
    override fun setColorFilter(colorFilter: android.graphics.ColorFilter?) {}
    @Deprecated("Deprecated in Java") override fun getOpacity() = android.graphics.PixelFormat.TRANSLUCENT
  }

  /** TalkBack ignores the view's siblings while it is shown (an overlay sheet over the screen). */
  fun modal(view: View, modal: Boolean) {
    val previous = modals.remove(view)
    previous?.forEach { (sibling, mode) -> sibling.importantForAccessibility = mode }
    if (!modal) { ViewCompat.setAccessibilityPaneTitle(view, null); return }
    val parent = view.parent as? ViewGroup ?: return
    val saved = ArrayList<Pair<View, Int>>()
    for (index in 0 until parent.childCount) {
      val sibling = parent.getChildAt(index)
      if (sibling === view) continue
      saved.add(sibling to sibling.importantForAccessibility)
      sibling.importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
    }
    modals[view] = saved
    view.importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_YES
    ViewCompat.setAccessibilityPaneTitle(view, view.contentDescription ?: L10n.text(view.context, R.string.suzaku_dialog))
  }

  fun button(view: View, label: String, selected: Boolean, disabled: Boolean) {
    view.contentDescription = label.ifEmpty { null }
    view.isSelected = selected
    view.isFocusable = label.isNotEmpty()
    ViewCompat.setAccessibilityDelegate(view, object : androidx.core.view.AccessibilityDelegateCompat() {
      override fun onInitializeAccessibilityNodeInfo(host: View, info: androidx.core.view.accessibility.AccessibilityNodeInfoCompat) {
        super.onInitializeAccessibilityNodeInfo(host, info)
        info.className = "android.widget.Button"
        info.isSelected = selected
        info.isEnabled = !disabled
      }
    })
  }
}

/** Pairing link entry: a button drawn into the host (Paste when the clipboard has text, else Enter link). */
internal object Paste {
  private val buttons = WeakHashMap<View, Drawable>()

  private fun clipboardText(context: Context): String? {
    val manager = context.getSystemService(Context.CLIPBOARD_SERVICE) as? android.content.ClipboardManager ?: return null
    val clip = manager.primaryClip ?: return null
    if (clip.itemCount == 0) return null
    return clip.getItemAt(0).coerceToText(context)?.toString()?.trim()?.takeIf { it.isNotEmpty() }
  }

  private fun link(text: String?) = text != null && (text.startsWith("suzaku://") || text.startsWith("phoenix://"))

  class ButtonDrawable(private val host: View, var label: String) : Drawable() {
    private val surface = Surface(host.context)
    private val fill = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = surface.accent }
    private val ink = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = if (surface.night) Color.BLACK else Color.WHITE; textAlign = Paint.Align.CENTER; typeface = android.graphics.Typeface.DEFAULT_BOLD; textSize = host.context.dp(16f) }
    override fun draw(canvas: Canvas) {
      val rect = RectF(0f, 0f, host.width.toFloat(), host.height.toFloat())
      canvas.drawRoundRect(rect, rect.height() / 2, rect.height() / 2, fill)
      canvas.drawText(label, rect.centerX(), rect.centerY() - (ink.descent() + ink.ascent()) / 2, ink)
    }
    override fun setAlpha(alpha: Int) {}
    override fun setColorFilter(colorFilter: android.graphics.ColorFilter?) {}
    @Deprecated("Deprecated in Java") override fun getOpacity() = android.graphics.PixelFormat.TRANSLUCENT
  }

  fun configure(host: View, onLink: Callback<(String) -> Unit>?) {
    buttons.remove(host)?.let { host.overlay.remove(it) }
    host.setOnClickListener(null)
    host.isClickable = false
    if (onLink == null) return
    val drawable = ButtonDrawable(host, if (link(clipboardText(host.context))) L10n.text(host.context, R.string.suzaku_paste_link) else L10n.text(host.context, R.string.suzaku_enter_link))
    host.overlay.add(drawable)
    buttons[host] = drawable
    host.isClickable = true
    host.contentDescription = L10n.text(host.context, R.string.suzaku_paste_pairing_link)
    host.setOnClickListener { view ->
      val activity = SuzakuNativeModule.activity()
      val clipboard = clipboardText(activity).takeIf { link(it) }
      val field = EditText(activity).apply {
        hint = "suzaku://…"
        setSingleLine(true)
        inputType = android.text.InputType.TYPE_CLASS_TEXT or android.text.InputType.TYPE_TEXT_VARIATION_URI or android.text.InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        setText(clipboard ?: "")
        setSelection(text.length)
      }
      val holder = FrameLayout(activity).apply { setPadding(activity.dpi(20f), activity.dpi(8f), activity.dpi(20f), 0); addView(field) }
      android.app.AlertDialog.Builder(activity).setTitle(L10n.text(activity, R.string.suzaku_enter_pairing_link)).setView(holder)
        .setNegativeButton(L10n.text(activity, R.string.suzaku_cancel), null)
        .setPositiveButton(L10n.text(activity, R.string.suzaku_continue)) { _, _ -> onLink.callAndForget(field.text.toString().trim()) }
        .show()
    }
  }
}
