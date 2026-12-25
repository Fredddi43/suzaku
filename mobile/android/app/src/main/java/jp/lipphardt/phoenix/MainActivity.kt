package jp.lipphardt.phoenix

import android.content.Intent
import android.content.res.Configuration
import android.os.Bundle
import com.margelo.nitro.app.phoenixlinking.HybridPhoenixLinking
import com.margelo.nitro.app.suzakunative.SharedInbox
import com.margelo.nitro.app.suzakunative.VideoPictureInPicture
import com.margelo.nitroui.runtime.NitroActivity

class MainActivity : NitroActivity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    super.onCreate(savedInstanceState)
    forwardPhoenixLink(intent)
    receiveShared(intent)
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    forwardPhoenixLink(intent)
    receiveShared(intent)
  }

  override fun onUserLeaveHint() {
    super.onUserLeaveHint()
    VideoPictureInPicture.onUserLeaveHint(this)
  }

  override fun onPictureInPictureModeChanged(
    isInPictureInPictureMode: Boolean,
    newConfig: Configuration,
  ) {
    super.onPictureInPictureModeChanged(isInPictureInPictureMode, newConfig)
    VideoPictureInPicture.onPictureInPictureModeChanged(this, isInPictureInPictureMode)
  }

  // Files shared from other apps (ACTION_SEND / SEND_MULTIPLE) are copied into the inbox off the
  // main thread, then the app is told to open the library, like the iOS Share extension's hand-off.
  private fun receiveShared(intent: Intent?) {
    if (intent == null || (intent.action != Intent.ACTION_SEND && intent.action != Intent.ACTION_SEND_MULTIPLE)) return
    val shared = Intent(intent)
    intent.action = Intent.ACTION_MAIN
    val context = applicationContext
    Thread {
      if (SharedInbox.receive(context, shared)) HybridPhoenixLinking.deliver("suzaku://inbox")
    }.start()
  }

  // `suzaku://pair?...` (and legacy `phoenix://pair?...`) links reach JavaScript through the
  // app-local PhoenixLinking module.
  private fun forwardPhoenixLink(intent: Intent?) {
    val data = intent?.data ?: return
    if (data.scheme !in LINK_SCHEMES) return
    // Nitro retains the JS session through rotation. Consume the link once
    // so recreating the Activity cannot reopen a dismissed pairing prompt.
    intent.data = null
    HybridPhoenixLinking.deliver(data.toString())
  }

  private companion object {
    val LINK_SCHEMES = setOf("suzaku", "phoenix")
  }
}
