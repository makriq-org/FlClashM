package com.follow.clashx.service

import android.content.Context
import android.net.ConnectivityManager
import android.os.Build
import android.os.SystemClock
import android.system.OsConstants
import com.google.gson.JsonArray
import com.google.gson.JsonObject
import java.net.InetSocketAddress
import java.util.concurrent.ConcurrentHashMap

/**
 * Attributes one TUN flow to the app UID and every package sharing that UID.
 * A flow whose socket Android cannot attribute is reported as unknown.
 */
internal class ConnectionOwnerResolver(context: Context) {
    private val appContext = context.applicationContext
    private val connectivity = appContext.getSystemService(ConnectivityManager::class.java)

    private data class Packages(val names: List<String>, val expiresAt: Long)

    private val packageCache = ConcurrentHashMap<Int, Packages>()

    fun resolve(protocol: Int, source: InetSocketAddress, target: InetSocketAddress, uidHint: Int): String {
        val answer = JsonObject()
        try {
            // Go passes -1 when /proc/net had no answer; UID 0 is a valid root
            // owner and must reach the guard's system exemption.
            val uid = if (uidHint >= 0) uidHint else ownerUid(protocol, source, target)
            if (uid < 0) {
                answer.addProperty("unknown", true)
                return answer.toString()
            }
            val packages = packagesFor(uid)
            if (packages == null) {
                answer.addProperty("unknown", true)
                return answer.toString()
            }
            answer.addProperty("uid", uid)
            answer.add("packages", JsonArray().apply { packages.forEach { add(it) } })
        } catch (error: Throwable) {
            answer.addProperty("error", "${error.javaClass.simpleName}: ${error.message ?: ""}")
        }
        return answer.toString()
    }

    private fun ownerUid(protocol: Int, source: InetSocketAddress, target: InetSocketAddress): Int {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return -1
        if (protocol != OsConstants.IPPROTO_TCP && protocol != OsConstants.IPPROTO_UDP) return -1
        return connectivity?.getConnectionOwnerUid(protocol, source, target) ?: -1
    }

    /** Returns null when an app UID's packages cannot be read. */
    private fun packagesFor(uid: Int): List<String>? {
        if (uid <= 0) return emptyList()
        val now = SystemClock.elapsedRealtime()
        packageCache[uid]?.let { if (now < it.expiresAt) return it.names }
        val names = appContext.packageManager.getPackagesForUid(uid)?.toList()
        if (names.isNullOrEmpty()) {
            return if (uid % PER_USER_RANGE < FIRST_APPLICATION_UID) emptyList() else null
        }
        if (packageCache.size >= MAX_CACHED_UIDS) packageCache.clear()
        packageCache[uid] = Packages(names, now + PACKAGE_CACHE_TTL_MS)
        return names
    }

    private companion object {
        const val PER_USER_RANGE = 100000
        const val FIRST_APPLICATION_UID = 10000
        const val MAX_CACHED_UIDS = 512
        const val PACKAGE_CACHE_TTL_MS = 10_000L
    }
}
