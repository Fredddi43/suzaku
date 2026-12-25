package com.margelo.nitro.app.suzakunative

import android.graphics.RectF
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
@LooperMode(LooperMode.Mode.PAUSED)
class ViewerTest {
  @Test fun loopWaitsForTheFirstFrameAndKeepsItsShapeWhenResized() {
    val texture = PreviewTexture(org.robolectric.RuntimeEnvironment.getApplication())
    texture.layout(0, 0, 400, 800)
    texture.onVideoSizeChanged(androidx.media3.common.VideoSize(640, 320))
    assertEquals(0f, texture.alpha, 0f)
    assertEquals(1f, texture.scaleX, 0f)
    assertEquals(0.25f, texture.scaleY, 0f)
    texture.onRenderedFirstFrame()
    texture.layout(0, 0, 900, 300)
    assertEquals(1f, texture.alpha, 0f)
    assertEquals(2f / 3, texture.scaleX, 0.0001f)
    assertEquals(1f, texture.scaleY, 0f)
    texture.onPlayerError(androidx.media3.common.PlaybackException("Missing", null, 2005))
    assertEquals(0f, texture.alpha, 0f)
  }

  @Test fun fitReevaluatesPortraitLandscapeAndFoldedWindows() {
    assertEquals(RectF(0f, 330f, 360f, 510f), fitMedia(360, 840, 2.0))
    assertEquals(RectF(60f, 0f, 780f, 360f), fitMedia(840, 360, 2.0))
    assertEquals(RectF(0f, 190f, 800f, 590f), fitMedia(800, 780, 2.0))
    assertNull(fitMedia(0, 840, 2.0))
    assertNull(fitMedia(360, 840, Double.NaN))
    assertNull(fitMedia(360, 840, 0.0))
  }
}
