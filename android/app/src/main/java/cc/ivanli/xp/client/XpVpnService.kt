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
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import java.io.File
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicLong
import org.json.JSONObject

/** Foreground VpnService running in the default app process sharing ClientRuntime. */
class XpVpnService : VpnService() {
    companion object {
        const val ACTION_START = "cc.ivanli.xp.client.START_VPN"
        const val ACTION_STOP = "cc.ivanli.xp.client.STOP_VPN"
        const val ACTION_RELOAD = "cc.ivanli.xp.client.RELOAD_VPN"
        private const val CHANNEL_ID = "xp_vpn_channel"
        private const val NOTIF_ID = 1001
        private const val TUN_LOCAL_ADDR = "10.0.0.2"
        private const val TUN_DNS_ADDR = "10.0.0.1"
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private val vpnExecutor = Executors.newSingleThreadExecutor()
    private val sessionGen = AtomicLong(0L)
    private var tunInterface: ParcelFileDescriptor? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    @Volatile
    private var lastNetworkHandle: Long? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val action = intent?.action ?: ACTION_START
        if (action == ACTION_STOP) {
            sessionGen.incrementAndGet()
            teardown()
            return START_NOT_STICKY
        }
        startForeground(NOTIF_ID, buildNotification("正在连接…"))
        // Idempotent: ensures engine exists if started from TileService or Always-on VPN.
        NativeBridge.nativeInit(File(filesDir, "config.json").absolutePath, false)
        val gen = sessionGen.incrementAndGet()
        val isReload = action == ACTION_RELOAD
        vpnExecutor.execute {
            if (sessionGen.get() != gen) return@execute
            if (isReload) {
                closeTunnelOnly()
            }
            val started = establishTunnel()
            if (sessionGen.get() != gen) {
                if (started) {
                    closeTunnelOnly()
                }
                return@execute
            }
            if (!started) {
                mainHandler.post {
                    if (sessionGen.get() == gen) {
                        teardown()
                    }
                }
                return@execute
            }
            registerNetworkCallback(gen)
            mainHandler.post {
                if (sessionGen.get() == gen) {
                    updateNotification("已连接")
                }
            }
        }
        return START_STICKY
    }

    override fun onRevoke() {
        sessionGen.incrementAndGet()
        NativeBridge.nativeOnRevoke()
        teardown()
        super.onRevoke()
    }

    override fun onDestroy() {
        sessionGen.incrementAndGet()
        teardown()
        vpnExecutor.shutdownNow()
        super.onDestroy()
    }

    private fun establishTunnel(): Boolean {
        val status = runCatching { JSONObject(NativeBridge.nativeStatusJson()) }.getOrNull()
        val mtu = status?.optInt("mtu", 1420)?.takeIf { it in 576..9000 } ?: 1420
        val excluded = status?.optJSONArray("disallowed_apps")
        val builder = Builder()
            .setSession("XP")
            .setMtu(mtu)
            .addAddress(TUN_LOCAL_ADDR, 30)
            .addRoute("0.0.0.0", 0)
            .addDnsServer(TUN_DNS_ADDR)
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

    private fun registerNetworkCallback(gen: Long) {
        unregisterNetworkCallback()
        lastNetworkHandle = null
        val cm = getSystemService(ConnectivityManager::class.java) ?: return
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                val handle = network.networkHandle
                val prev = lastNetworkHandle
                lastNetworkHandle = handle
                if (prev == null || prev == handle) return
                vpnExecutor.execute {
                    if (sessionGen.get() == gen) {
                        NativeBridge.nativeOnNetworkChanged()
                    }
                }
            }

            override fun onLost(network: Network) {
                if (lastNetworkHandle == network.networkHandle) {
                    lastNetworkHandle = null
                }
                vpnExecutor.execute {
                    if (sessionGen.get() == gen) {
                        NativeBridge.nativeOnNetworkChanged()
                    }
                }
            }
        }
        val req = NetworkRequest.Builder()
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            .build()
        cm.registerNetworkCallback(req, cb)
        networkCallback = cb
    }

    private fun unregisterNetworkCallback() {
        networkCallback?.let { cb ->
            val cm = getSystemService(ConnectivityManager::class.java)
            runCatching { cm?.unregisterNetworkCallback(cb) }
        }
        networkCallback = null
    }

    private fun closeTunnelOnly() {
        unregisterNetworkCallback()
        NativeBridge.nativeStopVpn()
        tunInterface?.let { runCatching { it.close() } }
        tunInterface = null
    }

    private fun teardown() {
        closeTunnelOnly()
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
