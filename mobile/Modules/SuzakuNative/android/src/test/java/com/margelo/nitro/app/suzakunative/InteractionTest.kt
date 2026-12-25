package com.margelo.nitro.app.suzakunative

import android.os.Looper
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.ListView
import androidx.activity.ComponentActivity
import androidx.core.view.descendants
import com.margelo.nitro.core.Callback
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.async
import kotlinx.coroutines.runBlocking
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
import org.robolectric.shadows.ShadowAlertDialog

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
@LooperMode(LooperMode.Mode.PAUSED)
class InteractionTest {
  private val controller = Robolectric.buildActivity(ComponentActivity::class.java)
  private val activity = controller.get()
  private val main = shadowOf(Looper.getMainLooper())

  @Before fun setup() { controller.setup() }
  @After fun cleanup() {
    if (!activity.isDestroyed) controller.pause().stop().destroy()
    main.idle()
  }

  @Test fun destroyingTheReviewScreenDismissesBothPromptsAndPreservesTheSharedFile() = runBlocking {
    SuzakuNativeModule.initialize(activity)
    val file = java.io.File(SharedInbox.imports, "incoming.mp4").apply { writeText("test clip") }
    val review = async(start = CoroutineStart.UNDISPATCHED) {
      SharedInbox.review(activity, listOf(file.name), "Test library")
    }
    val dialog = ShadowAlertDialog.getLatestAlertDialog()
    val list = (dialog.window!!.decorView as ViewGroup).descendants.filterIsInstance<ListView>().first()
    list.performItemClick(null, 0, 0)
    val prompt = ShadowAlertDialog.getLatestAlertDialog()
    assertNotSame(dialog, prompt)
    assertFalse(review.isCompleted)
    controller.pause().stop().destroy()
    main.idle()
    assertTrue(kotlinx.coroutines.withTimeout(2000) { review.await() }.isEmpty())
    assertFalse(dialog.isShowing)
    assertFalse(prompt.isShowing)
    assertEquals("test clip", file.readText())
  }

  @Test fun trashAppearsOnceAndOnlyAnExplicitChoiceCanConfirmIt() = runBlocking {
    val spec = JSONObject("""{"title":"Trash?","message":"You can restore this file.","choices":["Move to Trash"],"destructive":"Move to Trash"}""")
    val confirm = async(start = CoroutineStart.UNDISPATCHED) { Menus.choose(activity, spec) }
    val dialog = ShadowAlertDialog.getLatestAlertDialog()
    val list = (dialog.window!!.decorView as ViewGroup).descendants.filterIsInstance<ListView>().first()
    assertEquals(1, list.headerViewsCount)
    assertEquals(2, list.count)
    list.performItemClick(null, 0, 0)
    assertFalse(confirm.isCompleted)
    list.performItemClick(null, 1, 1)
    main.idle()
    assertEquals("Move to Trash", confirm.await())
    val cancel = async(start = CoroutineStart.UNDISPATCHED) { Menus.choose(activity, spec) }
    ShadowAlertDialog.getLatestAlertDialog().dismiss()
    main.idle()
    assertEquals("", cancel.await())
  }

  @Test @Config(qualifiers = "w720dp-h320dp-land-mdpi")
  fun heldTileFitsShortLandscapeAndLateLoopCannotStartOnTheGrid() {
    val tile = FrameLayout(activity)
    activity.setContentView(tile)
    main.idle()
    val actions = mutableListOf<String>()
    val callback = Callback.native { name: String -> actions += name }
    MediaMenus.configure(tile, false, callback)
    val entry = MediaMenus.find(20f, 120f)!!
    MediaMenus.show(activity, entry)
    val session = MediaMenus.active!!
    assertEquals(listOf("Preview"), actions)
    assertTrue((session.image.parent as View).layoutParams.height in 1..135)
    (session.image.parent as View).performClick()
    main.idle()
    assertEquals(listOf("Preview", "Open"), actions)
    assertNull(MediaMenus.active)
    assertTrue(MediaMenus.loop(tile, "file:///missing", ""))
    MediaMenus.configure(tile, false, null)
    assertNull(MediaMenus.find(20f, 120f))
  }

  @Test fun singleLineReturnDoesNotReplaceMultilineEditing() {
    val field = EditText(activity)
    field.setSingleLine(true)
    var submits = 0
    Keyboard.configure(field, "Search", false, false, Callback.native { submits++; Unit })
    field.onEditorAction(EditorInfo.IME_ACTION_DONE)
    assertEquals(1, submits)
    val multiline = EditText(activity)
    multiline.setSingleLine(false)
    Keyboard.configure(multiline, "Notes", false, false, null)
    assertNotEquals(EditorInfo.IME_ACTION_DONE, multiline.imeOptions and EditorInfo.IME_MASK_ACTION)
  }
}
