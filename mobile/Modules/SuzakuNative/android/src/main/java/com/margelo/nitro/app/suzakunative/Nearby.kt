package com.margelo.nitro.app.suzakunative

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Build
import android.os.Handler
import android.os.Looper
import kotlinx.coroutines.delay
import org.json.JSONArray
import org.json.JSONObject

/**
 * Finds desktops that advertise `_suzaku._tcp` on the local network (Bonjour on iOS, NsdManager
 * here). Resolves each service to its address so a saved pairing can follow the desktop when
 * its DHCP address changes. Answers a JSON array of `{"name","url"}` after about 2.5 seconds.
 */
internal object Nearby {
  suspend fun scan(): String {
    val context = SuzakuNativeModule.context
    val manager = context.getSystemService(Context.NSD_SERVICE) as NsdManager
    val handler = Handler(Looper.getMainLooper())
    val found = LinkedHashMap<String, NsdServiceInfo>()
    val resolved = ArrayList<JSONObject>()
    val queue = ArrayDeque<NsdServiceInfo>()
    var resolving = false
    var stopped = false

    @Suppress("DEPRECATION")
    fun next() {
      if (stopped || resolving) return
      val service = queue.removeFirstOrNull() ?: return
      resolving = true
      val listener = object : NsdManager.ResolveListener {
        override fun onResolveFailed(info: NsdServiceInfo, errorCode: Int) { handler.post { resolving = false; next() } }
        override fun onServiceResolved(info: NsdServiceInfo) {
          handler.post {
            resolving = false
            val host = if (Build.VERSION.SDK_INT >= 34) info.hostAddresses.firstOrNull { it is java.net.Inet4Address }?.hostAddress ?: info.hostAddresses.firstOrNull()?.hostAddress
            else info.host?.hostAddress
            if (host != null && info.port > 0 && !stopped) {
              val bracketed = if (host.contains(':')) "[${host.substringBefore('%')}]" else host
              resolved.add(JSONObject().put("name", info.serviceName).put("url", "http://$bracketed:${info.port}"))
            }
            next()
          }
        }
      }
      runCatching { manager.resolveService(service, listener) }.onFailure { resolving = false; next() }
    }

    val discovery = object : NsdManager.DiscoveryListener {
      override fun onDiscoveryStarted(serviceType: String) {}
      override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {}
      override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) {}
      override fun onDiscoveryStopped(serviceType: String) {}
      override fun onServiceLost(info: NsdServiceInfo) {}
      override fun onServiceFound(info: NsdServiceInfo) {
        handler.post {
          if (found.putIfAbsent(info.serviceName, info) == null) { queue.add(info); next() }
        }
      }
    }
    val multicast = (context.applicationContext.getSystemService(Context.WIFI_SERVICE) as? android.net.wifi.WifiManager)
      ?.createMulticastLock("suzaku-nsd")?.apply { setReferenceCounted(false); runCatching { acquire() } }
    try {
      manager.discoverServices("_suzaku._tcp", NsdManager.PROTOCOL_DNS_SD, discovery)
    } catch (error: Exception) {
      multicast?.release()
      return "[]"
    }
    delay(2_500)
    return kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.Main) {
      stopped = true
      runCatching { manager.stopServiceDiscovery(discovery) }
      if (multicast?.isHeld == true) multicast.release()
      JSONArray(resolved).toString()
    }
  }
}
