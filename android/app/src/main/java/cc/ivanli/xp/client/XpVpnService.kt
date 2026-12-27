package cc.ivanli.xp.client

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Intent
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.VpnService
import android.os.ParcelFileDescriptor
import java.io.File
import org.json.JSONObject

/** Foreground VpnService running in the default app process sharing ClientRuntime. */
class XpVpnService : VpnService() {
    companion object {
        const val ACTION_START = "cc.ivanli.xp.client.START_VPN"
        const val ACTION_STOP = "cc.ivanli.xp.client.STOP_VPN"
        private const val CHANNEL_ID = "xp_vpn_channel"
        private const val NOTIF_ID = 1001
    }

    private var tunInterface: ParcelFileDescriptor? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            teardown()
            return START_NOT_STICKY
        }
        startForeground(NOTIF_ID, buildNotification("正在连接…"))
        // Idempotent: ensures engine exists if started from TileService or Always-on VPN.
        NativeBridge.nativeInit(File(filesDir, "config.json").absolutePath, false)
        if (!establishTunnel()) {
            teardown()
            return START_NOT_STICKY
        }
        registerNetworkCallback()
        updateNotification("已连接")
        return START_STICKY
    }

    override fun onRevoke() {
        NativeBridge.nativeOnRevoke()
        teardown()
        super.onRevoke()
    }

    override fun onDestroy() {
        teardown()
        super.onDestroy()
    }

    private fun establishTunnel(): Boolean {
        val status = runCatching { JSONObject(NativeBridge.nativeStatusJson()) }.getOrNull()
        val excluded = status?.optJSONArray("disallowed_apps")
        val builder = Builder()
            .setSession("XP")
            .setMtu(1420)
            .addAddress("10.0.0.1", 32)
            .addRoute("0.0.0.0", 0)
            .addDnsServer("1.1.1.1")
            .addDisallowedApplication(packageName)

        if (excluded != null) {
            for (i in 0 until excluded.length()) {
                val pkg = excluded.optString(i)
                if (pkg.isNotBlank() && pkg != packageName) {
                    runCatching { builder.addDisallowedApplication(pkg) }
                }
            }
        }

        val pfd = builder.establish() ?: return false
        tunInterface = pfd
        // Hand ownership of a duped descriptor to Rust while keeping pfd open for lifecycle.
        val dupFd = ParcelFileDescriptor.dup(pfd.fileDescriptor).detachFd()
        return NativeBridge.nativeStartVpn(this, dupFd)
    }

    private fun registerNetworkCallback() {
        val cm = getSystemService(ConnectivityManager::class.java) ?: return
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                NativeBridge.nativeOnNetworkChanged()
            }

            override fun onLost(network: Network) {
                NativeBridge.nativeOnNetworkChanged()
            }
        }
        val req = NetworkRequest.Builder()
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .build()
        cm.registerNetworkCallback(req, cb)
        networkCallback = cb
    }

    private fun teardown() {
        networkCallback?.let { cb ->
            val cm = getSystemService(ConnectivityManager::class.java)
            runCatching { cm?.unregisterNetworkCallback(cb) }
        }
        networkCallback = null
        NativeBridge.nativeStopVpn()
        tunInterface?.let { runCatching { it.close() } }
        tunInterface = null
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    private fun buildNotification(text: String): Notification {
        val mgr = getSystemService(NotificationManager::class.java)
        val channel = NotificationChannel(
            CHANNEL_ID,
            "XP",
            NotificationManager.IMPORTANCE_LOW,
        )
        mgr?.createNotificationChannel(channel)
        val openIntent = Intent(this, MainActivity::class.java)
        val pi = PendingIntent.getActivity(
            this,
            0,
            openIntent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        return Notification.Builder(this, CHANNEL_ID)
            .setContentTitle("XP")
            .setContentText(text)
            .setSmallIcon(android.R.drawable.ic_menu_share)
            .setOngoing(true)
            .setContentIntent(pi)
            .build()
    }

    private fun updateNotification(text: String) {
        val mgr = getSystemService(NotificationManager::class.java)
        mgr?.notify(NOTIF_ID, buildNotification(text))
    }
}
