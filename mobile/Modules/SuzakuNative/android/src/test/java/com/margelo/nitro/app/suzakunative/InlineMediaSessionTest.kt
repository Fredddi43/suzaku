package com.margelo.nitro.app.suzakunative

import android.app.Notification
import android.app.NotificationManager
import android.content.Context
import android.os.Looper
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.Player
import androidx.media3.common.SimpleBasePlayer
import androidx.media3.common.util.UnstableApi
import org.robolectric.RuntimeEnvironment
import com.google.common.util.concurrent.Futures
import com.google.common.util.concurrent.ListenableFuture
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

/** The real Media3 session and notification, driven by a ready player with one video. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
@LooperMode(LooperMode.Mode.PAUSED)
@androidx.annotation.OptIn(UnstableApi::class)
class InlineMediaSessionTest {
  private val context: Context = RuntimeEnvironment.getApplication()
  private val main = shadowOf(Looper.getMainLooper())
  private val notifications = shadowOf(context.getSystemService(NotificationManager::class.java))

  private class ReadyPlayer : SimpleBasePlayer(Looper.getMainLooper()) {
    var wantsPlay = true
    var stops = 0

    override fun getState(): State =
      State.Builder()
        .setAvailableCommands(Player.Commands.Builder().addAllCommands().build())
        .setPlaylist(
          listOf(
            MediaItemData.Builder("clip")
              .setMediaItem(
                MediaItem.Builder()
                  .setMediaId("clip")
                  .setMediaMetadata(MediaMetadata.Builder().setTitle("clip.mp4").build())
                  .build(),
              )
              .setDurationUs(30_000_000L)
              .build(),
          ),
        )
        .setPlaybackState(Player.STATE_READY)
        .setPlayWhenReady(wantsPlay, Player.PLAY_WHEN_READY_CHANGE_REASON_USER_REQUEST)
        .build()

    override fun handleSetPlayWhenReady(playWhenReady: Boolean): ListenableFuture<*> {
      wantsPlay = playWhenReady
      return Futures.immediateVoidFuture()
    }

    override fun handleRelease(): ListenableFuture<*> = Futures.immediateVoidFuture()

    override fun handleStop(): ListenableFuture<*> {
      stops += 1
      return Futures.immediateVoidFuture()
    }
  }

  private fun posted(): List<Notification> = notifications.allNotifications

  @Test fun publishesOneMediaNotificationWithTheTitleAndRemovesItOnRelease() {
    val player = ReadyPlayer()
    val handle = Media3InlineSessionBinder.bind(context, player, "clip.mp4")
    assertNotNull(handle)
    main.idle()
    val shown = posted()
    assertEquals(1, shown.size)
    val notification = shown.single()
    assertEquals("clip.mp4", notification.extras.getCharSequence(Notification.EXTRA_TITLE)?.toString())
    assertNotNull("media style carries the session token", notification.extras.get(Notification.EXTRA_MEDIA_SESSION))

    handle!!.release()
    main.idle()
    assertTrue(posted().isEmpty())
    player.release()
  }

  @Test fun sessionsCanBeBoundAgainWithoutADuplicateIdAndAnEmptyTitleFallsBack() {
    val player = ReadyPlayer()
    val first = Media3InlineSessionBinder.bind(context, player, "")
    val second = Media3InlineSessionBinder.bind(context, ReadyPlayer(), "other")
    assertNotNull(first)
    assertNotNull(second)
    second!!.release()
    main.idle()
    first!!.release()
    val again = Media3InlineSessionBinder.bind(context, player, "")
    assertNotNull(again)
    main.idle()
    assertEquals(
      "Suzaku Video",
      posted().single().extras.getCharSequence(Notification.EXTRA_TITLE)?.toString(),
    )
    again!!.release()
    main.idle()
  }

  @Test fun remoteControlsCanPlayPauseAndSeekButAStopOnlyPauses() {
    val player = ReadyPlayer()
    val remote = Media3InlineSessionBinder.RemoteControlledPlayer(player)
    assertTrue(remote.isCommandAvailable(Player.COMMAND_PLAY_PAUSE))
    assertTrue(remote.isCommandAvailable(Player.COMMAND_SEEK_IN_CURRENT_MEDIA_ITEM))
    for (blocked in intArrayOf(Player.COMMAND_STOP, Player.COMMAND_SET_VOLUME, Player.COMMAND_SET_SPEED_AND_PITCH)) {
      assertFalse(remote.isCommandAvailable(blocked))
      assertFalse(remote.availableCommands.contains(blocked))
    }
    remote.stop()
    main.idle()
    assertEquals(0, player.stops)
    assertFalse(player.wantsPlay)
    player.release()
  }
}
