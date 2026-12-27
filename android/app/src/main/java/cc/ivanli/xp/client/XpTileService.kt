package cc.ivanli.xp.client

import android.app.PendingIntent
import android.content.Intent
import android.net.VpnService
import android.os.Build
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService
import org.json.JSONObject

/** Same-process Quick Settings tile controlling XpVpnService. */
class XpTileService : TileService() {
    override fun onStartListening() {
        super.onStartListening()
        refreshTile()
    }

    override fun onClick() {
        super.onClick()
        val connected = runCatching {
            JSONObject(NativeBridge.nativeStatusJson()).optBoolean("connected", false)
        }.getOrDefault(false)
        if (connected) {
            val stop = Intent(this, XpVpnService::class.java).apply {
                action = XpVpnService.ACTION_STOP
            }
            startService(stop)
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
            }
        }
        refreshTile()
    }

    private fun refreshTile() {
        val tile = qsTile ?: return
        val connected = runCatching {
            JSONObject(NativeBridge.nativeStatusJson()).optBoolean("connected", false)
        }.getOrDefault(false)
        tile.state = if (connected) Tile.STATE_ACTIVE else Tile.STATE_INACTIVE
        tile.label = if (connected) "XP · 已连接" else "XP · 未连接"
        tile.updateTile()
    }
}
