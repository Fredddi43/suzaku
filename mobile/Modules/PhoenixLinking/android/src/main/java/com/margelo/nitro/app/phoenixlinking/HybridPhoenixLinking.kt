package com.margelo.nitro.app.phoenixlinking

import com.margelo.nitro.core.Callback
import com.margelo.nitro.core.invoke

/**
 * Forwards `suzaku://` (and legacy `phoenix://`) URLs to JavaScript. The host activity calls [deliver] from `onCreate`
 * and `onNewIntent`; URLs that arrive before JavaScript subscribes are buffered.
 */
class HybridPhoenixLinking : HybridPhoenixLinkingSpec() {
  private var listener: Callback<(url: String) -> Unit>? = null

  init {
    instances.add(this)
  }

  private fun receive(url: String) {
    val current = listener
    if (current != null) current(url) else pending.add(url)
  }

  override fun setOpenURLListener(listener: Callback<(url: String) -> Unit>) {
    this.listener = listener
    val buffered = pending.toList()
    pending.clear()
    for (url in buffered) listener(url)
  }

  override fun clearOpenURLListener() {
    listener = null
  }

  companion object : HybridPhoenixLinkingSpec.Companion {
    override fun constructor() = HybridPhoenixLinking()

    private val instances = mutableListOf<HybridPhoenixLinking>()
    private val pending = mutableListOf<String>()

    @JvmStatic
    @Synchronized
    fun deliver(url: String) {
      val target = instances.lastOrNull()
      if (target != null) target.receive(url) else pending.add(url)
    }
  }
}
