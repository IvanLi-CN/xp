package cc.ivanli.xp.client

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.ProxyInfo
import android.net.VpnService
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.util.Log
import java.io.File
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicLong
import org.json.JSONObject

/** Foreground VpnService running in the default app process sharing ClientRuntime. */
class XpVpnService : VpnService() {
    companion object {
        private const val TAG = "XPClient"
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
    private val physicalNetworks = ConcurrentHashMap<Long, NetworkCapabilities>()
    @Volatile
    private var preferredPhysicalHandle: Long? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val action = intent?.action ?: ACTION_START
        Log.i(TAG, "XpVpnService.onStartCommand action=$action")
        if (action == ACTION_STOP) {
            sessionGen.incrementAndGet()
            teardown()
            return START_NOT_STICKY
        }
        val notif = buildNotification("正在连接…")
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
        } else {
            startForeground(NOTIF_ID, notif)
        }
        // Idempotent: ensures engine exists if started from TileService or Always-on VPN.
        NativeBridge.nativeInit(File(filesDir, "config.json").absolutePath, false)
        XpTileService.requestSync(this)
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
                    XpTileService.requestSync(this)
                }
            }
        }
        return START_STICKY
    }

    override fun onRevoke() {
        sessionGen.incrementAndGet()
        NativeBridge.nativeOnRevoke()
        teardown()
        XpTileService.requestSync(this)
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

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            val proxyPort = NativeBridge.nativeReserveLocalProxyPort()
            if (proxyPort in 1..65535) {
                builder.setHttpProxy(
                    ProxyInfo.buildDirectProxy(
                        "127.0.0.1",
                        proxyPort,
                        listOf("localhost", "127.0.0.1", "::1"),
                    ),
                )
                Log.i(TAG, "configured VPN loopback HTTP proxy 127.0.0.1:$proxyPort")
            }
        }

        val pfd = builder.establish()
        if (pfd == null) {
            Log.e(TAG, "VpnService.Builder.establish() returned null")
            return false
        }
        tunInterface = pfd
        // Hand ownership of a duped descriptor to Rust while keeping pfd open for lifecycle.
        val dupFd = ParcelFileDescriptor.dup(pfd.fileDescriptor).detachFd()
        val ok = NativeBridge.nativeStartVpn(this, dupFd)
        Log.i(TAG, "nativeStartVpn result=$ok mtu=$mtu")
        return ok
    }

    private fun registerNetworkCallback(gen: Long) {
        unregisterNetworkCallback()
        physicalNetworks.clear()
        val cm = getSystemService(ConnectivityManager::class.java) ?: return
        @Suppress("DEPRECATION")
        for (network in cm.allNetworks) {
            val caps = cm.getNetworkCapabilities(network) ?: continue
            if (isPhysicalInternet(caps)) {
                physicalNetworks[network.networkHandle] = caps
            }
        }
        preferredPhysicalHandle = pickPreferredPhysicalHandle()
        Log.i(TAG, "XpVpnService initial physical network handle=$preferredPhysicalHandle")
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                val caps = cm.getNetworkCapabilities(network) ?: return
                if (!isPhysicalInternet(caps)) return
                physicalNetworks[network.networkHandle] = caps
                reconcilePhysicalNetwork(gen)
            }

            override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                if (isPhysicalInternet(caps)) {
                    physicalNetworks[network.networkHandle] = caps
                } else {
                    physicalNetworks.remove(network.networkHandle)
                }
                reconcilePhysicalNetwork(gen)
            }

            override fun onLost(network: Network) {
                physicalNetworks.remove(network.networkHandle)
                reconcilePhysicalNetwork(gen)
            }
        }
        val req = NetworkRequest.Builder()
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            .build()
        cm.registerNetworkCallback(req, cb)
        networkCallback = cb
    }

    private fun isPhysicalInternet(caps: NetworkCapabilities): Boolean {
        return caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) &&
            caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
    }

    private fun pickPreferredPhysicalHandle(): Long? {
        var bestHandle: Long? = null
        var bestScore = Int.MIN_VALUE
        for ((handle, caps) in physicalNetworks) {
            val validated = if (caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)) {
                100
            } else {
                0
            }
            val transport = when {
                caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> 30
                caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> 20
                caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> 10
                else -> 1
            }
            val score = validated + transport
            if (score > bestScore) {
                bestScore = score
                bestHandle = handle
            }
        }
        return bestHandle
    }

    private fun reconcilePhysicalNetwork(gen: Long) {
        val next = pickPreferredPhysicalHandle() ?: return
        val prev = preferredPhysicalHandle
        if (next == prev) return
        preferredPhysicalHandle = next
        Log.i(TAG, "XpVpnService physical network switched prev=$prev next=$next")
        vpnExecutor.execute {
            if (sessionGen.get() == gen) {
                NativeBridge.nativeOnNetworkChanged()
            }
        }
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
        Log.i(TAG, "XpVpnService.teardown")
        closeTunnelOnly()
        stopForeground(STOP_FOREGROUND_REMOVE)
        XpTileService.requestSync(this)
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
        val stopIntent = Intent(this, XpVpnService::class.java).apply {
            action = ACTION_STOP
        }
        val stopPi = PendingIntent.getService(
            this,
            1,
            stopIntent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val stopAction = Notification.Action.Builder(null, "断开", stopPi).build()
        return Notification.Builder(this, CHANNEL_ID)
            .setContentTitle("XP")
            .setContentText(text)
            .setSmallIcon(android.R.drawable.ic_menu_share)
            .setCategory(Notification.CATEGORY_SERVICE)
            .setVisibility(Notification.VISIBILITY_PUBLIC)
            .setOngoing(true)
            .setContentIntent(pi)
            .addAction(stopAction)
            .build()
    }

    private fun updateNotification(text: String) {
        val mgr = getSystemService(NotificationManager::class.java)
        mgr?.notify(NOTIF_ID, buildNotification(text))
    }
}
