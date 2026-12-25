package com.margelo.nitro.app.suzakunative

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import androidx.media3.common.ForwardingPlayer
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.session.MediaSession
import androidx.media3.ui.PlayerNotificationManager
import com.margelo.nitroui.runtime.R

/** A live system media session for the active inline player; [release] ends it. */
internal fun interface InlineMediaSessionHandle {
  fun release()
}

/**
 * Publishes the active inline player to the system (lock screen, notification shade, Bluetooth
 * and headset buttons). The Android counterpart of iOS Now Playing in `InlineVideoPlayer.swift`.
 * Swappable so unit tests can drive [InlineVideoPlayer] with a fake player.
 */
internal fun interface InlineMediaSessionBinder {
  /** Binds [player] to a new session titled [title]; null when the platform refuses it. */
  fun bind(context: Context, player: Player, title: String): InlineMediaSessionHandle?
}

/**
 * In-process Media3 [MediaSession] plus a media-style notification from
 * [PlayerNotificationManager]. No service: the session lives exactly as long as the inline
 * session that owns it, across inline, full-screen and Picture in Picture presentation, because
 * all three share the same [Player]. Media session notifications are exempt from the Android 13
 * notification permission.
 */
@androidx.annotation.OptIn(UnstableApi::class)
internal object Media3InlineSessionBinder : InlineMediaSessionBinder {
  private const val CHANNEL_ID = "suzaku_playback"
  private const val NOTIFICATION_ID = 0x53_5A_56 // "SZV"
  private var sequence = 0L

  override fun bind(context: Context, player: Player, title: String): InlineMediaSessionHandle? {
    val app = context.applicationContext ?: context
    val displayTitle = title.ifEmpty { L10n.text(app, R.string.suzaku_video_title) }
    val contentIntent = launchIntent(app)
    val remote = RemoteControlledPlayer(player)
    val session = runCatching {
      sequence += 1
      MediaSession.Builder(app, remote)
        .setId("suzaku-inline-$sequence")
        .apply { contentIntent?.let { setSessionActivity(it) } }
        .build()
    }.getOrNull() ?: return null
    val notifications = runCatching {
      // Media3 would name the channel in the system language. Creating it again only renames it.
      val channel = NotificationChannel(
        CHANNEL_ID, L10n.text(app, R.string.suzaku_playback_channel_name), NotificationManager.IMPORTANCE_LOW)
      channel.description = L10n.text(app, R.string.suzaku_playback_channel_description)
      app.getSystemService(NotificationManager::class.java).createNotificationChannel(channel)
      PlayerNotificationManager.Builder(app, NOTIFICATION_ID, CHANNEL_ID)
        .setMediaDescriptionAdapter(
          object : PlayerNotificationManager.MediaDescriptionAdapter {
            override fun getCurrentContentTitle(player: Player): CharSequence = displayTitle

            override fun createCurrentContentIntent(player: Player): PendingIntent? = contentIntent

            override fun getCurrentContentText(player: Player): CharSequence? = null

            override fun getCurrentLargeIcon(
              player: Player,
              callback: PlayerNotificationManager.BitmapCallback,
            ): Bitmap? = null
          },
        )
        .build()
        .apply {
          setMediaSessionToken(session.platformToken)
          setUseNextAction(false)
          setUsePreviousAction(false)
          setUseStopAction(false)
          setPlayer(remote)
        }
    }.getOrNull()
    return InlineMediaSessionHandle {
      runCatching { notifications?.setPlayer(null) }
      runCatching { session.release() }
    }
  }

  /**
   * What the system (notification, lock screen, headset, car) may do to the inline player:
   * play, pause and seek within the video. A remote stop pauses instead, because the app's
   * player is never prepared again after a stop, and volume, playlist and speed stay with the
   * app so its mute and rate state never go stale.
   */
  internal class RemoteControlledPlayer(player: Player) : ForwardingPlayer(player) {
    override fun stop() {
      pause()
    }

    override fun getAvailableCommands(): Player.Commands =
      super.getAvailableCommands().buildUpon().removeAll(*BLOCKED).build()

    override fun isCommandAvailable(command: Int): Boolean =
      command !in BLOCKED && super.isCommandAvailable(command)

    companion object {
      val BLOCKED = intArrayOf(
        Player.COMMAND_STOP,
        Player.COMMAND_SET_VOLUME,
        Player.COMMAND_ADJUST_DEVICE_VOLUME_WITH_FLAGS,
        Player.COMMAND_SET_DEVICE_VOLUME_WITH_FLAGS,
        Player.COMMAND_SET_SPEED_AND_PITCH,
        Player.COMMAND_SET_REPEAT_MODE,
        Player.COMMAND_SET_SHUFFLE_MODE,
        Player.COMMAND_SET_MEDIA_ITEM,
        Player.COMMAND_CHANGE_MEDIA_ITEMS,
        Player.COMMAND_SET_PLAYLIST_METADATA,
        Player.COMMAND_SET_TRACK_SELECTION_PARAMETERS,
        Player.COMMAND_SEEK_TO_NEXT,
        Player.COMMAND_SEEK_TO_NEXT_MEDIA_ITEM,
        Player.COMMAND_SEEK_TO_PREVIOUS_MEDIA_ITEM,
        Player.COMMAND_SEEK_TO_MEDIA_ITEM,
        Player.COMMAND_SET_VIDEO_SURFACE,
        Player.COMMAND_RELEASE,
      )
    }
  }

  private fun launchIntent(context: Context): PendingIntent? {
    val intent = context.packageManager.getLaunchIntentForPackage(context.packageName) ?: return null
    intent.addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_REORDER_TO_FRONT)
    return PendingIntent.getActivity(
      context,
      0,
      intent,
      PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )
  }
}
