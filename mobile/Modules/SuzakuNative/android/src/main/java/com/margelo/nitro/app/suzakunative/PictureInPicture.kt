package com.margelo.nitro.app.suzakunative

import android.app.Activity
import android.app.AppOpsManager
import android.app.PendingIntent
import android.app.PictureInPictureParams
import android.app.RemoteAction
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Rect
import android.graphics.drawable.Icon
import android.os.Build
import android.os.Process
import android.util.Rational
import com.margelo.nitroui.runtime.R

/**
 * Forwards the host Activity's Picture-in-Picture callbacks to the inline video player.
 * `MainActivity` declares `supportsPictureInPicture` and handles the size, layout and orientation
 * changes of the PiP transition itself, so the Activity (and the inline player) survives entering
 * and leaving the mini window. Main thread only.
 */
object VideoPictureInPicture {
  /** Android 8-11 have no automatic entry: a playing video enters PiP when the user leaves the app. */
  fun onUserLeaveHint(activity: Activity) {
    InlineVideoPlayer.onUserLeaveHint(activity)
  }

  fun onPictureInPictureModeChanged(activity: Activity, inPictureInPicture: Boolean) {
    InlineVideoPlayer.onPictureInPictureModeChanged(activity, inPictureInPicture)
  }
}

/** What the inline player wants from the system PiP window. */
internal data class PipRequest(
  val aspectWidth: Int,
  val aspectHeight: Int,
  /** Where the video sits on screen, so the system animates from it (null when unknown). */
  val sourceRect: Rect?,
  /** Android 12+: enter PiP automatically when the user leaves the app. */
  val autoEnter: Boolean,
  /** Chooses the play or pause action shown in the PiP window. */
  val playing: Boolean,
)

/** Platform PiP calls, replaced by a fake in Robolectric tests. */
internal interface PipPlatform {
  /** The device supports PiP and the user has not turned it off for the app. */
  fun isAvailable(activity: Activity): Boolean
  fun setParams(activity: Activity, request: PipRequest)
  fun enter(activity: Activity, request: PipRequest): Boolean
  /** Restores the full-size window from PiP. */
  fun expand(activity: Activity)
}

internal object SystemPipPlatform : PipPlatform {
  /** Broadcast sent by the PiP window's play/pause action (scoped to this app package; non-exported on API 33+). */
  const val ACTION_TOGGLE = "com.margelo.nitro.app.suzakunative.PIP_TOGGLE"

  // The system rejects ratios outside 1:2.39..2.39:1.
  private const val MAX_ASPECT = 2.39

  @Suppress("DEPRECATION")
  override fun isAvailable(activity: Activity): Boolean {
    if (!activity.packageManager.hasSystemFeature(PackageManager.FEATURE_PICTURE_IN_PICTURE)) return false
    val appOps = activity.getSystemService(Context.APP_OPS_SERVICE) as? AppOpsManager ?: return true
    val mode = runCatching {
      if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        appOps.unsafeCheckOpNoThrow(AppOpsManager.OPSTR_PICTURE_IN_PICTURE, Process.myUid(), activity.packageName)
      } else {
        appOps.checkOpNoThrow(AppOpsManager.OPSTR_PICTURE_IN_PICTURE, Process.myUid(), activity.packageName)
      }
    }.getOrDefault(AppOpsManager.MODE_ALLOWED)
    return mode == AppOpsManager.MODE_ALLOWED
  }

  override fun setParams(activity: Activity, request: PipRequest) {
    runCatching { activity.setPictureInPictureParams(params(activity, request)) }
  }

  override fun enter(activity: Activity, request: PipRequest): Boolean =
    runCatching { activity.enterPictureInPictureMode(params(activity, request)) }.getOrDefault(false)

  override fun expand(activity: Activity) {
    // MainActivity is singleTask: bringing it to the front restores the full-size window.
    val intent = Intent(activity, activity.javaClass)
      .addFlags(Intent.FLAG_ACTIVITY_REORDER_TO_FRONT or Intent.FLAG_ACTIVITY_SINGLE_TOP)
    runCatching { activity.startActivity(intent) }
  }

  private fun params(activity: Activity, request: PipRequest): PictureInPictureParams {
    val builder = PictureInPictureParams.Builder()
      .setAspectRatio(aspect(request.aspectWidth, request.aspectHeight))
      .setActions(listOf(toggleAction(activity, request.playing)))
    request.sourceRect?.takeIf { !it.isEmpty }?.let { builder.setSourceRectHint(it) }
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
      builder.setAutoEnterEnabled(request.autoEnter)
      // Video frames: let the system crossfade instead of resizing the content mid-animation.
      builder.setSeamlessResizeEnabled(false)
    }
    return builder.build()
  }

  internal fun aspect(width: Int, height: Int): Rational {
    if (width <= 0 || height <= 0) return Rational(16, 9)
    val ratio = width.toDouble() / height.toDouble()
    return when {
      ratio > MAX_ASPECT -> Rational(239, 100)
      ratio < 1.0 / MAX_ASPECT -> Rational(100, 239)
      else -> Rational(width, height)
    }
  }

  private fun toggleAction(activity: Activity, playing: Boolean): RemoteAction {
    val intent = Intent(ACTION_TOGGLE).setPackage(activity.packageName)
    val pending = PendingIntent.getBroadcast(
      activity,
      0,
      intent,
      PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )
    val label = L10n.text(activity, if (playing) R.string.suzaku_pause else R.string.suzaku_play)
    val icon = Icon.createWithResource(
      activity,
      if (playing) R.drawable.suzaku_ic_pip_pause else R.drawable.suzaku_ic_pip_play,
    )
    return RemoteAction(icon, label, label, pending)
  }
}
