package cc.ivanli.xp.client

import android.system.Os
import android.util.Log
import java.io.File

/** Thin JNI facade onto the process-wide Rust engine (`libxp_client_android.so`). */
object NativeBridge {
    private const val TAG = "XPClient"
    private val LATIN_FONT_CANDIDATES = listOf(
        "Roboto-Regular.ttf",
        "RobotoFlex-Regular.ttf",
        "RobotoStatic-Regular.ttf",
        "DroidSans.ttf",
    )
    private val CJK_HANS_FONT_CANDIDATES = listOf(
        "SysSans-Hans-Regular.ttf",
        "MiSansVF.ttf",
        "MiSans-Regular.ttf",
        "HarmonyOS_Sans_SC_Regular.ttf",
        "NotoSansCJK-Regular.ttc",
        "NotoSansSC-Regular.otf",
        "DroidSansFallback.ttf",
    )

    init {
        configureSlintFontPath()
        System.loadLibrary("xp_client_android")
    }

    /**
     * Points Slint's fontique fallback chain at a Simplified-Chinese / Pan-CJK system font
     * before loading Rust: fontique 0.12 maps `Hani` solely to `zh-Hant`, which on ColorOS
     * resolves to the Traditional-only `SysSans-Hant-Regular.ttf` subset missing SC glyphs.
     */
    private fun configureSlintFontPath() {
        if (!System.getenv("SLINT_FONT_PATH").isNullOrEmpty()) {
            return
        }
        val fontsDir = File("/system/fonts")
        val latin = LATIN_FONT_CANDIDATES
            .map { File(fontsDir, it) }
            .firstOrNull { it.isFile && it.canRead() }
            ?.absolutePath
        val cjk = CJK_HANS_FONT_CANDIDATES
            .map { File(fontsDir, it) }
            .firstOrNull { it.isFile && it.canRead() }
            ?.absolutePath
            ?: return
        val paths = listOfNotNull(latin, cjk).joinToString(":")
        runCatching { Os.setenv("SLINT_FONT_PATH", paths, false) }
            .onSuccess { Log.i(TAG, "configured SLINT_FONT_PATH=$paths") }
            .onFailure { Log.w(TAG, "failed to set SLINT_FONT_PATH: ${it.message}") }
    }

    external fun nativeInit(configPath: String, hardProfile: Boolean)

    external fun nativeAttachActivity(activity: MainActivity)

    external fun nativeDetachActivity(activity: MainActivity)

    external fun nativeOnVpnPermissionDenied(message: String)

    external fun nativeReserveLocalProxyPort(): Int

    external fun nativeReleaseReservedProxyPort()

    external fun nativeSetConnecting(connecting: Boolean)

    external fun nativeMarkRevoked()

    external fun nativeStartVpn(service: XpVpnService, tunFd: Int): Boolean

    external fun nativeStopVpn()

    external fun nativeOnRevoke()

    external fun nativeOnNetworkChanged()

    external fun nativeOnPhysicalSubnetsChanged(cidrsJson: String)

    external fun nativeStatusJson(): String
}
