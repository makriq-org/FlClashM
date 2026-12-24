package com.follow.clashx.services

import android.content.ComponentName
import android.content.Context
import android.os.Build
import android.os.SystemClock
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService
import androidx.annotation.RequiresApi
import androidx.lifecycle.Observer
import com.follow.clashx.GlobalState
import com.follow.clashx.R

/**
 * Quick Settings tile for cycling routing mode (Rule / Global / Direct)
 * directly through `:remote` without opening the Flutter UI.
 */
@RequiresApi(Build.VERSION_CODES.N)
class FlClashMModeTileService : TileService() {

    companion object {
        fun requestUpdate(context: Context) {
            requestListeningState(
                context,
                ComponentName(context, FlClashMModeTileService::class.java),
            )
        }

        @Volatile
        private var lastClickTime: Long = 0L
        private const val DEBOUNCE_MS = 400L

        internal fun nextMode(current: String, globalEnabled: Boolean): String {
            val cycle = if (globalEnabled) {
                listOf("rule", "global", "direct")
            } else {
                listOf("rule", "direct")
            }
            val index = cycle.indexOf(current.lowercase())
            return cycle[(index + 1) % cycle.size]
        }

        internal fun modeLabel(mode: String): String = when (mode.lowercase()) {
            "global" -> "Global"
            "direct" -> "Direct"
            else -> "Rule"
        }
    }

    private val modeObserver = Observer<String> { syncTile() }
    private val globalObserver = Observer<Boolean> { syncTile() }

    override fun onStartListening() {
        super.onStartListening()
        GlobalState.syncStatus()
        syncTile()
        GlobalState.currentMode.observeForever(modeObserver)
        GlobalState.globalModeEnabled.observeForever(globalObserver)
    }

    override fun onStopListening() {
        GlobalState.currentMode.removeObserver(modeObserver)
        GlobalState.globalModeEnabled.removeObserver(globalObserver)
        super.onStopListening()
    }

    override fun onDestroy() {
        GlobalState.currentMode.removeObserver(modeObserver)
        GlobalState.globalModeEnabled.removeObserver(globalObserver)
        super.onDestroy()
    }

    override fun onClick() {
        val tile = qsTile ?: return
        val now = SystemClock.elapsedRealtime()
        if (now - lastClickTime < DEBOUNCE_MS) return
        lastClickTime = now

        val current = GlobalState.currentMode.value ?: GlobalState.readPersistedMode()
        val globalEnabled = GlobalState.globalModeEnabled.value ?: true
        val target = nextMode(current, globalEnabled)
        updateTileLabels(tile, target)
        GlobalState.handleChangeMode(target)
    }

    private fun syncTile() {
        val tile = qsTile ?: return
        val mode = GlobalState.currentMode.value ?: GlobalState.readPersistedMode()
        tile.state = if (GlobalState.hasActiveProfile()) Tile.STATE_ACTIVE else Tile.STATE_UNAVAILABLE
        updateTileLabels(tile, mode)
    }

    private fun updateTileLabels(tile: Tile, mode: String) {
        val appLabel = getString(R.string.fl_clashm)
        val label = modeLabel(mode)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            tile.label = appLabel
            tile.subtitle = label
        } else {
            tile.label = "$appLabel · $label"
        }
        tile.updateTile()
    }
}
