package com.follow.clashx.common

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.NetworkCapabilities
import java.security.MessageDigest

object PhysicalNetworkScope {
    private val physicalTransports = intArrayOf(
        NetworkCapabilities.TRANSPORT_WIFI,
        NetworkCapabilities.TRANSPORT_CELLULAR,
        NetworkCapabilities.TRANSPORT_ETHERNET,
        NetworkCapabilities.TRANSPORT_BLUETOOTH,
        NetworkCapabilities.TRANSPORT_USB,
    )

    data class Observation(val scope: String, val handle: Long?, val transport: String = "none")

    fun read(context: Context): String = observe(context).scope

    fun observe(context: Context): Observation {
        val manager = context.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
        val activeCapabilities = manager.activeNetwork?.let(manager::getNetworkCapabilities)
        val ordered = buildList {
            manager.activeNetwork?.let(::add)
            manager.allNetworks.forEach { if (!contains(it)) add(it) }
        }
        val candidates = ordered.mapNotNull { network ->
            val capabilities = manager.getNetworkCapabilities(network) ?: return@mapNotNull null
            if (!capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) ||
                !capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            ) return@mapNotNull null
            val links = manager.getLinkProperties(network) ?: return@mapNotNull null
            Triple(capabilities, links, network.networkHandle)
        }
        // A VPN is the active network, but its capabilities also expose the
        // physical transport currently carrying it. Prefer that transport over
        // the unspecified order of allNetworks.
        val preferred = activeCapabilities?.let { active ->
            candidates.filter { sharesPhysicalTransport(active, it.first) }
        }.orEmpty()
        val selected = preferred.firstOrNull {
            it.first.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
        } ?: preferred.firstOrNull() ?: candidates.firstOrNull {
            it.first.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
        } ?: candidates.firstOrNull() ?: return Observation("network-offline", null, "none")
        return Observation(fingerprint(selected.first, selected.second), selected.third, primaryTransport(selected.first))
    }

    private fun primaryTransport(capabilities: NetworkCapabilities): String = when {
        capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "wifi"
        capabilities.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "cellular"
        capabilities.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "ethernet"
        capabilities.hasTransport(NetworkCapabilities.TRANSPORT_BLUETOOTH) -> "bluetooth"
        capabilities.hasTransport(NetworkCapabilities.TRANSPORT_USB) -> "usb"
        else -> "other"
    }

    private fun sharesPhysicalTransport(
        left: NetworkCapabilities,
        right: NetworkCapabilities,
    ): Boolean = physicalTransports.any { left.hasTransport(it) && right.hasTransport(it) }

    private fun fingerprint(
        capabilities: NetworkCapabilities,
        links: LinkProperties,
    ): String {
        val transports = buildList {
            if (capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) add("wifi")
            if (capabilities.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR)) add("cellular")
            if (capabilities.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)) add("ethernet")
            if (capabilities.hasTransport(NetworkCapabilities.TRANSPORT_BLUETOOTH)) add("bluetooth")
            if (capabilities.hasTransport(NetworkCapabilities.TRANSPORT_USB)) add("usb")
        }.ifEmpty { listOf("other") }
        val dns = links.dnsServers.mapNotNull { it.hostAddress }.sorted()
        val routes = links.routes
            .filter { it.isDefaultRoute }
            .map { route ->
                listOfNotNull(
                    route.gateway?.hostAddress,
                    links.interfaceName,
                ).joinToString("@")
            }
            .sorted()
        val material = listOf(
            transports.sorted().joinToString(","),
            dns.joinToString(","),
            routes.joinToString(","),
        ).joinToString("|")
        val digest = MessageDigest.getInstance("SHA-256")
            .digest(material.toByteArray(Charsets.UTF_8))
            .joinToString("") { "%02x".format(it) }
        return "network-${digest.take(24)}"
    }
}
