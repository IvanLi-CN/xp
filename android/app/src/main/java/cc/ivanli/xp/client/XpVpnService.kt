package cc.ivanli.xp.client

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.LinkProperties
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
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.atomic.AtomicLong
import org.json.JSONArray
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
        private const val TUN_LOCAL_ADDR_V6 = "fd00:5850::2"
        private const val TUN_DNS_ADDR = "10.0.0.1"
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private val vpnExecutor = Executors.newSingleThreadExecutor()
    private val sessionGen = AtomicLong(0L)
    // Only accessed on vpnExecutor so open/close/callback swaps stay strictly serialized.
    private var tunInterface: ParcelFileDescriptor? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private val physicalNetworks = ConcurrentHashMap<Long, NetworkCapabilities>()
    private val physicalLinkSignatures = ConcurrentHashMap<Long, String>()
    private val physicalLinkCidrs = ConcurrentHashMap<Long, List<String>>()
    @Volatile
    private var preferredPhysicalHandle: Long? = null

    private fun submitVpnTask(block: () -> Unit) {
        try {
            vpnExecutor.execute(block)
        } catch (_: RejectedExecutionException) {
            Log.d(TAG, "ignored VPN task after executor shutdown")
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val action = intent?.action ?: ACTION_START
        Log.i(TAG, "XpVpnService.onStartCommand action=$action")
        if (intent == null && VpnService.prepare(this) != null) {
            stopSelf()
            return START_NOT_STICKY
        }
        if (action == ACTION_STOP) {
            sessionGen.incrementAndGet()
            NativeBridge.nativeSetConnecting(false)
            stopForeground(STOP_FOREGROUND_REMOVE)
            XpTileService.requestSync(this)
            stopSelf()
            submitVpnTask {
                closeTunnelOnly()
                XpTileService.requestSync(this)
            }
            return START_NOT_STICKY
        }
        val notif = buildNotification("正在连接…")
        val fgsOk = runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
            } else {
                startForeground(NOTIF_ID, notif)
            }
        }.onFailure { err ->
            Log.w(TAG, "startForeground rejected: ${err.message}")
        }.isSuccess
        if (!fgsOk) {
            NativeBridge.nativeSetConnecting(false)
            stopSelf()
            return START_NOT_STICKY
        }
        // Idempotent: ensures engine exists if started from TileService or Always-on VPN.
        NativeBridge.nativeInit(File(filesDir, "config.json").absolutePath, false)
        // Mark connecting before notifying TileService so the tile never snaps back to idle.
        NativeBridge.nativeSetConnecting(true)
        XpTileService.requestSync(this)
        val gen = sessionGen.incrementAndGet()
        val isReload = action == ACTION_RELOAD
        submitVpnTask {
            if (sessionGen.get() != gen) return@submitVpnTask
            if (isReload || tunInterface != null) {
                closeTunnelOnly()
            }
            val started = establishTunnel(gen)
            if (sessionGen.get() != gen) {
                if (started) {
                    closeTunnelOnly()
                }
                return@submitVpnTask
            }
            if (!started) {
                NativeBridge.nativeSetConnecting(false)
                mainHandler.post {
                    if (sessionGen.get() == gen) {
                        stopForeground(STOP_FOREGROUND_REMOVE)
                        XpTileService.requestSync(this)
                        stopSelf()
                    }
                }
                return@submitVpnTask
            }
            registerNetworkCallback(gen)
            mainHandler.post {
                if (sessionGen.get() == gen) {
                    updateNotification("已连接")
                    XpTileService.requestSync(this)
                }
            }
        }
        return START_NOT_STICKY
    }

    override fun onRevoke() {
        sessionGen.incrementAndGet()
        NativeBridge.nativeMarkRevoked()
        stopForeground(STOP_FOREGROUND_REMOVE)
        XpTileService.requestSync(this)
        stopSelf()
        submitVpnTask {
            closeTunnelOnly()
            XpTileService.requestSync(this)
        }
        super.onRevoke()
    }

    override fun onDestroy() {
        sessionGen.incrementAndGet()
        NativeBridge.nativeSetConnecting(false)
        submitVpnTask {
            closeTunnelOnly()
            XpTileService.requestSync(this)
        }
        vpnExecutor.shutdown()
        super.onDestroy()
    }

    private fun establishTunnel(gen: Long): Boolean {
        val status = runCatching { JSONObject(NativeBridge.nativeStatusJson()) }.getOrNull()
        val mtu = status?.optInt("mtu", 1420)?.takeIf { it in 576..9000 } ?: 1420
        val excluded = status?.optJSONArray("disallowed_apps")
        val vlanV6Routes = status?.optJSONArray("vlan_ipv6_routes")
        val builder = Builder()
            .setSession("XP")
            .setMtu(mtu)
            .addAddress(TUN_LOCAL_ADDR, 30)
            .addRoute("0.0.0.0", 0)
            .addDnsServer(TUN_DNS_ADDR)
            .addDisallowedApplication(packageName)

        if (vlanV6Routes != null && vlanV6Routes.length() > 0) {
            builder.addAddress(TUN_LOCAL_ADDR_V6, 126)
            for (i in 0 until vlanV6Routes.length()) {
                val cidr = vlanV6Routes.optString(i)
                val slash = cidr.indexOf('/')
                if (slash > 0) {
                    val addr = cidr.substring(0, slash)
                    val prefix = cidr.substring(slash + 1).toIntOrNull()
                    if (prefix != null && prefix in 1..128) {
                        runCatching { builder.addRoute(addr, prefix) }
                    }
                }
            }
        }

        if (excluded != null) {
            for (i in 0 until excluded.length()) {
                val pkg = excluded.optString(i)
                if (pkg.isNotBlank() && pkg != packageName) {
                    runCatching { builder.addDisallowedApplication(pkg) }
                }
            }
        }

        var reservedProxy = false
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            val proxyPort = NativeBridge.nativeReserveLocalProxyPort()
            if (proxyPort !in 1..65535) {
                Log.e(TAG, "failed to reserve VPN local proxy port")
                NativeBridge.nativeOnVpnPermissionDenied("无法绑定本地代理端口")
                return false
            }
            reservedProxy = true
            builder.setHttpProxy(
                ProxyInfo.buildDirectProxy(
                    "127.0.0.1",
                    proxyPort,
                    listOf("localhost", "127.0.0.1", "::1"),
                ),
            )
            Log.i(TAG, "configured VPN HTTP proxy 127.0.0.1:$proxyPort")
        }

        val pfd = builder.establish()
        if (pfd == null) {
            Log.e(TAG, "VpnService.Builder.establish() returned null")
            if (reservedProxy) NativeBridge.nativeReleaseReservedProxyPort()
            return false
        }
        if (sessionGen.get() != gen) {
            runCatching { pfd.close() }
            if (reservedProxy) NativeBridge.nativeReleaseReservedProxyPort()
            return false
        }
        // Hand ownership of a duped descriptor to Rust while keeping pfd open for lifecycle.
        val dupFd = runCatching {
            ParcelFileDescriptor.dup(pfd.fileDescriptor).detachFd()
        }.getOrElse { err ->
            Log.e(TAG, "ParcelFileDescriptor.dup failed: ${err.message}")
            runCatching { pfd.close() }
            if (reservedProxy) NativeBridge.nativeReleaseReservedProxyPort()
            return false
        }
        val ok = NativeBridge.nativeStartVpn(this, dupFd)
        Log.i(TAG, "nativeStartVpn result=$ok mtu=$mtu")
        if (!ok || sessionGen.get() != gen) {
            if (ok) {
                NativeBridge.nativeStopVpn()
            }
            if (reservedProxy) NativeBridge.nativeReleaseReservedProxyPort()
            runCatching { pfd.close() }
            return false
        }
        tunInterface = pfd
        return true
    }

    private fun linkSignature(lp: LinkProperties): String {
        val addrs = lp.linkAddresses.map { it.toString() }.sorted().joinToString(",")
        val routes = lp.routes.map { "${it.destination}->${it.gateway}" }.sorted().joinToString(",")
        return "${lp.interfaceName.orEmpty()}|$addrs|$routes"
    }

    private fun extractLinkCidrs(lp: LinkProperties): List<String> {
        return lp.linkAddresses.mapNotNull { la ->
            val host = la.address.hostAddress?.substringBefore('%') ?: return@mapNotNull null
            if (host.isBlank() || la.prefixLength <= 0) null else "$host/${la.prefixLength}"
        }
    }

    private fun pushPhysicalSubnets(gen: Long) {
        val merged = physicalLinkCidrs.values.flatten().distinct().sorted()
        val json = JSONArray(merged).toString()
        submitVpnTask {
            if (sessionGen.get() == gen) {
                NativeBridge.nativeOnPhysicalSubnetsChanged(json)
            }
        }
    }

    private fun registerNetworkCallback(gen: Long) {
        unregisterNetworkCallback()
        physicalNetworks.clear()
        physicalLinkSignatures.clear()
        physicalLinkCidrs.clear()
        val cm = getSystemService(ConnectivityManager::class.java) ?: return
        cm.activeNetwork?.let { active ->
            val caps = cm.getNetworkCapabilities(active)
            if (caps != null && isPhysicalInternet(caps)) {
                physicalNetworks[active.networkHandle] = caps
                cm.getLinkProperties(active)?.let { lp ->
                    physicalLinkSignatures[active.networkHandle] = linkSignature(lp)
                    physicalLinkCidrs[active.networkHandle] = extractLinkCidrs(lp)
                }
            }
        }
        preferredPhysicalHandle = pickPreferredPhysicalHandle()
        pushPhysicalSubnets(gen)
        Log.i(TAG, "XpVpnService initial physical network handle=$preferredPhysicalHandle")
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                val caps = cm.getNetworkCapabilities(network) ?: return
                if (!isPhysicalInternet(caps)) return
                physicalNetworks[network.networkHandle] = caps
                cm.getLinkProperties(network)?.let { lp ->
                    physicalLinkSignatures[network.networkHandle] = linkSignature(lp)
                    physicalLinkCidrs[network.networkHandle] = extractLinkCidrs(lp)
                }
                pushPhysicalSubnets(gen)
                reconcilePhysicalNetwork(gen, forceRefresh = false)
            }

            override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                if (isPhysicalInternet(caps)) {
                    physicalNetworks[network.networkHandle] = caps
                } else {
                    physicalNetworks.remove(network.networkHandle)
                    physicalLinkSignatures.remove(network.networkHandle)
                    physicalLinkCidrs.remove(network.networkHandle)
                    pushPhysicalSubnets(gen)
                }
                reconcilePhysicalNetwork(gen, forceRefresh = false)
            }

            override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) {
                val handle = network.networkHandle
                if (!physicalNetworks.containsKey(handle)) return
                val sig = linkSignature(linkProperties)
                val prevSig = physicalLinkSignatures.put(handle, sig)
                physicalLinkCidrs[handle] = extractLinkCidrs(linkProperties)
                if (prevSig != null && prevSig != sig) {
                    pushPhysicalSubnets(gen)
                }
                if (prevSig != null && prevSig != sig && preferredPhysicalHandle == handle) {
                    reconcilePhysicalNetwork(gen, forceRefresh = true)
                }
            }

            override fun onLost(network: Network) {
                physicalNetworks.remove(network.networkHandle)
                physicalLinkSignatures.remove(network.networkHandle)
                physicalLinkCidrs.remove(network.networkHandle)
                pushPhysicalSubnets(gen)
                reconcilePhysicalNetwork(gen, forceRefresh = false)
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

    private fun reconcilePhysicalNetwork(gen: Long, forceRefresh: Boolean) {
        val next = pickPreferredPhysicalHandle() ?: return
        val prev = preferredPhysicalHandle
        if (!forceRefresh && next == prev) return
        preferredPhysicalHandle = next
        Log.i(TAG, "XpVpnService physical network refresh prev=$prev next=$next force=$forceRefresh")
        submitVpnTask {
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
