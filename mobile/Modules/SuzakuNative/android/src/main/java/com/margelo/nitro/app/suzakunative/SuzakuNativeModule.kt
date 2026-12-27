package com.margelo.nitro.app.suzakunative

import android.content.Context
import android.os.Handler
import android.os.Looper
import androidx.activity.ComponentActivity
import com.margelo.nitroui.runtime.NitroActivity
import com.margelo.nitroui.runtime.NitroActivityInitializer
import com.margelo.nitro.core.callAndForget
import java.lang.ref.WeakReference

/**
 * Gives SuzakuNative the application context and the current host Activity. Registered as the
 * module's `nitroUI.android.activityInitializer`, so the host calls [onCreate] on the main
 * thread for every Activity instance before JavaScript starts or reattaches.
 *
 * NitroActivity keeps the JS runtime across Activity recreation (rotation, dark mode) but
 * starts every new instance with an empty saved state. Results registered on the old instance
 * are therefore lost, so a new instance settles pending pickers and moves the video player.
 */
object SuzakuNativeModule : NitroActivityInitializer {
  @Volatile private var applicationContext: Context? = null
  @Volatile private var currentActivity: WeakReference<ComponentActivity>? = null
  private val mainHandler = Handler(Looper.getMainLooper())

  /** Set by `observeBackground`; called when an Activity stops for any reason but a configuration change. */
  @Volatile var backgroundCallback: com.margelo.nitro.core.Callback<() -> Unit>? = null

  /** Set by `observeTextScale`; called with the system font scale whenever a new Activity instance starts. */
  @Volatile var textScaleCallback: com.margelo.nitro.core.Callback<(Double) -> Unit>? = null

  /** WorkManager may start a fresh process before Android creates any screen. */
  fun initialize(context: Context) {
    applicationContext = context.applicationContext
  }

  override fun onCreate(activity: NitroActivity) {
    initialize(activity)
    val previous = currentActivity?.get()
    currentActivity = WeakReference(activity)
    WindowTouch.install(activity)
    activity.lifecycle.addObserver(androidx.lifecycle.LifecycleEventObserver { _, event ->
      if (event == androidx.lifecycle.Lifecycle.Event.ON_STOP && !activity.isChangingConfigurations) {
        backgroundCallback?.let { it.callAndForget() }
      }
    })
    if (previous != null && previous !== activity) {
      ImportPickers.onActivityReplaced()
      CameraBackup.onActivityReplaced()
      QrScanner.onActivityReplaced()
      MediaPresenter.onActivityReplaced()
      InlineVideoPlayer.onActivityReplaced(previous.isChangingConfigurations)
      WorkspaceGestures.onActivityReplaced()
    }
    WorkspaceGestures.onActivityCreated(activity)
    // Shown once this instance has a window.
    mainHandler.post {
      MediaPresenter.resumeAfterRecreation(activity)
      textScaleCallback?.callAndForget(activity.resources.configuration.fontScale.toDouble())
    }
  }

  val context: Context
    get() = checkNotNull(applicationContext) { "SuzakuNative is not initialized." }

  /** The live host Activity. Call on the main thread. */
  fun activity(): ComponentActivity {
    val activity = currentActivity?.get()
    check(activity != null && !activity.isFinishing && !activity.isDestroyed) { "No visible Activity to present from." }
    return activity
  }
}
