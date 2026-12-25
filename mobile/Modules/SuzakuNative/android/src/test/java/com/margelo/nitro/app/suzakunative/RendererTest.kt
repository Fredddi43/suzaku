package com.margelo.nitro.app.suzakunative

import android.graphics.Typeface
import android.os.Build
import android.widget.FrameLayout
import android.widget.TextView
import androidx.fragment.app.FragmentActivity
import com.margelo.nitro.core.RuntimeResources
import com.margelo.nitro.navigation.ShadowLayoutNode
import com.margelo.nitro.renderer.AndroidHost
import com.margelo.nitro.renderer.FontWeight
import com.margelo.nitro.renderer.HybridLabel
import com.margelo.nitro.renderer.TextAlignment
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [26, 34], shadows = [ShadowLayoutNode::class])
class RendererTest {
  @Test fun nativeLabelsCanChangeWeightAndAlignmentOnOlderAndNewerAndroid() {
    val controller = Robolectric.buildActivity(FragmentActivity::class.java)
    val activity = controller.get()
    activity.setTheme(com.google.android.material.R.style.Theme_Material3_DayNight_NoActionBar)
    controller.setup()
    activity.setContentView(FrameLayout(activity))
    AndroidHost.attach(activity) {}
    RuntimeResources.setActive(true)
    try {
      val label = HybridLabel.constructor(null)
      val view = label.nativeState.view as TextView
      label.text = "Library"
      for (weight in listOf(FontWeight.MEDIUM, FontWeight.SEMIBOLD, FontWeight.BOLD, FontWeight.REGULAR)) {
        label.fontWeight = weight
        label.textAlign = TextAlignment.CENTER
        label.afterUpdate()
        assertEquals("Library", view.text.toString())
        assertNotNull(view.typeface)
        if (weight == FontWeight.REGULAR) assertEquals(Typeface.DEFAULT, view.typeface)
        if (Build.VERSION.SDK_INT < 28 && weight == FontWeight.SEMIBOLD) assertEquals(Typeface.DEFAULT_BOLD, view.typeface)
      }
      label.textAlign = TextAlignment.JUSTIFY
      assertEquals(1, view.justificationMode)
      label.textAlign = TextAlignment.START
      assertEquals(0, view.justificationMode)
    } finally {
      controller.pause().stop().destroy()
      AndroidHost.detach(activity, preserve = false)
      RuntimeResources.close()
    }
  }
}
