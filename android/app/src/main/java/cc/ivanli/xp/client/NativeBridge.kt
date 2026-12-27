package cc.ivanli.xp.client

/** Thin JNI facade onto the process-wide Rust engine (`libxp_client_android.so`). */
object NativeBridge {
    init {
        System.loadLibrary("xp_client_android")
    }

    external fun nativeInit(configPath: String, hardProfile: Boolean)

    external fun nativeAttachActivity(activity: MainActivity)

    external fun nativeDetachActivity(activity: MainActivity)

    external fun nativeOnVpnPermissionDenied(message: String)

    external fun nativeStartVpn(service: XpVpnService, tunFd: Int): Boolean

    external fun nativeStopVpn()

    external fun nativeOnRevoke()

    external fun nativeOnNetworkChanged()

    external fun nativeStatusJson(): String
}
