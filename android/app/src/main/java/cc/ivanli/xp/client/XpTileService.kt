package cc.ivanli.xp.client

import android.app.PendingIntent
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.VpnService
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService
import android.util.Log
import java.io.File
import org.json.JSONObject

/** Same-process Quick Settings tile controlling XpVpnService. */
class XpTileService : TileService() {
    companion object {
        private const val TAG = "XPClient"
        private val mainHandler = Handler(Looper.getMainLooper())
        @Volatile
        private var activeInstance: XpTileService? = null

        fun requestSync(context: Context) {
            mainHandler.post { activeInstance?.refreshTile() }
            runCatching {
                requestListeningState(
                    context,
                    ComponentName(context, XpTileService::class.java),
                )
            }
        }
    }

    override fun onStartListening() {
        super.onStartListening()
        activeInstance = this
        ensureEngine()
        refreshTile()
    }

    override fun onStopListening() {
        if (activeInstance === this) {
            activeInstance = null
        }
        super.onStopListening()
    }

    override fun onClick() {
        super.onClick()
        ensureEngine()
        val status = runCatching { JSONObject(NativeBridge.nativeStatusJson()) }.getOrNull()
        val connected = status?.optBoolean("connected", false) ?: false
        val connecting = status?.optBoolean("connecting", false) ?: false
        Log.i(TAG, "XpTileService.onClick connected=$connected connecting=$connecting")
        if (connected || connecting) {
            val stop = Intent(this, XpVpnService::class.java).apply {
                action = XpVpnService.ACTION_STOP
            }
            startService(stop)
            applyTileVisual(connected = false, connecting = false)
        } else {
            val consent = VpnService.prepare(this)
            if (consent != null) {
                val launch = Intent(this, MainActivity::class.java).apply {
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                }
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                    val pi = PendingIntent.getActivity(
                        this,
                        0,
                        launch,
                        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
                    )
                    startActivityAndCollapse(pi)
                } else {
                    @Suppress("DEPRECATION")
                    startActivityAndCollapse(launch)
                }
            } else {
                val start = Intent(this, XpVpnService::class.java).apply {
                    action = XpVpnService.ACTION_START
                }
                startForegroundService(start)
                applyTileVisual(connected = false, connecting = true)
            }
        }
    }

    private fun ensureEngine() {
        runCatching {
            NativeBridge.nativeInit(File(filesDir, "config.json").absolutePath, false)
        }
    }

    private fun refreshTile() {
        val status = runCatching { JSONObject(NativeBridge.nativeStatusJson()) }.getOrNull()
        val connected = status?.optBoolean("connected", false) ?: false
        val connecting = status?.optBoolean("connecting", false) ?: false
        applyTileVisual(connected = connected, connecting = connecting)
    }

    private fun applyTileVisual(connected: Boolean, connecting: Boolean) {
        val tile = qsTile ?: return
        tile.state = if (connected || connecting) Tile.STATE_ACTIVE else Tile.STATE_INACTIVE
        val stateText = when {
            connected -> "已连接"
            connecting -> "连接中…"
            else -> "未连接"
        }
        tile.label = "XP · $stateText"
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            tile.subtitle = stateText
        }
        tile.updateTile()
    }
}
