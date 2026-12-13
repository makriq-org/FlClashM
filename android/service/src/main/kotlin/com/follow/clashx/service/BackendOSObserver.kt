package com.follow.clashx.service

import android.Manifest
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.PowerManager
import androidx.core.content.ContextCompat
import com.follow.clashx.common.GlobalState
import com.follow.clashx.common.PhysicalNetworkScope
import com.follow.clashx.common.registerReceiverCompat
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

/** Process-lifetime OS observations; no retry, health, sleep or recovery policy. */
internal object BackendOSObserver {
    private val installed = AtomicBoolean()
    private val sequence = AtomicLong()
    private val wifiCallbackLock = Any()
    private val publishLock = Any()
    private val wifiInfoByNetwork = ConcurrentHashMap<Network, WifiInfo>()
    @Volatile
    private var wifiCallback: ConnectivityManager.NetworkCallback? = null
    private val context get() = GlobalState.application
    private val connectivity get() = context.getSystemService(ConnectivityManager::class.java)

    fun install() {
        if (!installed.compareAndSet(false, true)) return
        connectivity.registerNetworkCallback(NetworkRequest.Builder()
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN).build(), networkCallback)
        ensureWifiCallback()
        val filter = IntentFilter().apply {
            addAction(Intent.ACTION_SCREEN_ON)
            addAction(Intent.ACTION_SCREEN_OFF)
            addAction(PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED)
            if (Build.VERSION.SDK_INT >= 33) addAction(PowerManager.ACTION_DEVICE_LIGHT_IDLE_MODE_CHANGED)
        }
        context.registerReceiverCompat(screenReceiver, filter)
        publishNetwork()
        screen()
    }

    /** Re-checks Wi-Fi SSID callback registration (e.g. after location permission grant) and publishes fresh state. */
    fun refreshNetwork() {
        if (!installed.get()) return
        ensureWifiCallback()
        publishNetwork()
    }

    private val networkCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = publishNetwork()
        override fun onLost(network: Network) = publishNetwork()
        override fun onCapabilitiesChanged(network: Network, capabilities: NetworkCapabilities) = publishNetwork()
        override fun onLinkPropertiesChanged(network: Network, links: LinkProperties) = publishNetwork()
    }
    private val screenReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) = screen()
    }

    private fun hasLocationPermission(): Boolean =
        ContextCompat.checkSelfPermission(context, Manifest.permission.ACCESS_FINE_LOCATION) == PackageManager.PERMISSION_GRANTED

    private fun ensureWifiCallback() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return
        synchronized(wifiCallbackLock) {
            if (!hasLocationPermission()) {
                wifiCallback?.let { cb ->
                    runCatching { connectivity.unregisterNetworkCallback(cb) }
                }
                wifiCallback = null
                wifiInfoByNetwork.clear()
                return
            }
            if (wifiCallback != null) return
            val callback = object : ConnectivityManager.NetworkCallback(FLAG_INCLUDE_LOCATION_INFO) {
                override fun onCapabilitiesChanged(network: Network, capabilities: NetworkCapabilities) {
                    val info = capabilities.transportInfo as? WifiInfo
                    if (info == null) {
                        wifiInfoByNetwork.remove(network)
                    } else {
                        wifiInfoByNetwork[network] = info
                    }
                    publishNetwork()
                }

                override fun onLost(network: Network) {
                    if (wifiInfoByNetwork.remove(network) != null) {
                        publishNetwork()
                    }
                }
            }
            val request = NetworkRequest.Builder()
                .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
                .build()
            runCatching { connectivity.registerNetworkCallback(request, callback) }
                .onSuccess { wifiCallback = callback }
        }
    }

    /** SSID of the physical network carrying traffic; empty unless that network is Wi-Fi. */
    private fun currentSsid(physical: PhysicalNetworkScope.Observation): String {
        if (physical.transport != "wifi" || !hasLocationPermission()) return ""
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            ensureWifiCallback()
            val info = wifiInfoByNetwork.entries.firstOrNull { it.key.networkHandle == physical.handle }?.value
            return normalizeSsid(info?.ssid)
        }
        val wifi = context.applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager ?: return ""
        @Suppress("DEPRECATION")
        return normalizeSsid(wifi.connectionInfo?.ssid)
    }

    internal fun normalizeSsid(raw: String?): String {
        // Spaces are part of an SSID; the exclusions compare names exactly.
        val value = raw?.removeSurrounding("\"").orEmpty()
        if (value.isEmpty() || value == WifiManager.UNKNOWN_SSID || value == "<unknown ssid>" || value == "0x") {
            return ""
        }
        return value
    }

    /**
     * Callbacks and [refreshNetwork] publish from different threads. Go keeps the
     * event with the highest seq, so the snapshot is taken under the same lock
     * as its seq: a later seq never carries an older observation.
     */
    private fun publishNetwork() {
        val event = synchronized(publishLock) {
            val networks = connectivity.allNetworks.mapNotNull { connectivity.getNetworkCapabilities(it) }
                .filter { it.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN) &&
                    it.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) }
            val physical = PhysicalNetworkScope.observe(context)
            JSONObject().put("kind", "network")
                .put("available", networks.isNotEmpty())
                .put("validated", networks.any { it.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED) })
                .put("dns", JSONArray(SystemDnsReader.read()))
                .put("scope", physical.scope)
                .put("transport", physical.transport)
                .put("ssid", currentSsid(physical))
                .put("networkHandle", physical.handle)
                .put("seq", sequence.incrementAndGet())
        }
        emit(event)
    }
    private fun screen() {
        val power = context.getSystemService(PowerManager::class.java)
        val dozing = power.isDeviceIdleMode || (Build.VERSION.SDK_INT >= 33 && power.isDeviceLightIdleMode)
        emit(JSONObject().put("kind", "screen").put("seq", sequence.incrementAndGet())
            .put("screenOn", power.isInteractive).put("dozing", dozing))
    }
    fun service(kind: String) {
        emit(JSONObject().put("kind", kind).put("seq", sequence.incrementAndGet()))
    }
    private fun emit(event: JSONObject) {
        GlobalState.launch {
            runCatching { BackendHost.invoke("backend.host.event", event) }
                .onFailure { GlobalState.log("backend OS observation failed: ${it.message}") }
        }
    }
}
