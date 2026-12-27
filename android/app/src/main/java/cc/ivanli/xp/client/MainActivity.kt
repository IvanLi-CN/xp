package cc.ivanli.xp.client

import android.app.Activity
import android.app.NativeActivity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.net.VpnService
import android.os.Bundle
import android.util.Log
import java.io.File

/** Same-process NativeActivity hosting Slint UI alongside XpVpnService (ADR 0056). */
class MainActivity : NativeActivity() {
    companion object {
        private const val TAG = "XPClient"
        private const val REQ_VPN_CONSENT = 4102
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        val cfg = File(filesDir, "config.json").absolutePath
        Log.i(TAG, "MainActivity.onCreate cfg=$cfg")
        NativeBridge.nativeInit(cfg, false)
        NativeBridge.nativeAttachActivity(this)
        super.onCreate(savedInstanceState)
    }

    override fun onDestroy() {
        Log.i(TAG, "MainActivity.onDestroy")
        NativeBridge.nativeDetachActivity(this)
        super.onDestroy()
    }

    fun requestStartVpn() {
        val consent = VpnService.prepare(this)
        Log.i(TAG, "requestStartVpn needsConsent=${consent != null}")
        if (consent != null) {
            startActivityForResult(consent, REQ_VPN_CONSENT)
        } else {
            launchVpnService(XpVpnService.ACTION_START)
        }
    }

    fun requestStartVpnFromUi() {
        Log.i(TAG, "requestStartVpnFromUi")
        runOnUiThread { requestStartVpn() }
    }

    fun requestStopVpnFromUi() {
        Log.i(TAG, "requestStopVpnFromUi")
        runOnUiThread {
            val intent = Intent(this, XpVpnService::class.java).apply {
                action = XpVpnService.ACTION_STOP
            }
            startService(intent)
        }
    }

    fun requestReloadVpnFromUi() {
        Log.i(TAG, "requestReloadVpnFromUi")
        runOnUiThread {
            val consent = VpnService.prepare(this)
            if (consent != null) {
                startActivityForResult(consent, REQ_VPN_CONSENT)
            } else {
                launchVpnService(XpVpnService.ACTION_RELOAD)
            }
        }
    }

    fun copyTextToClipboard(text: String) {
        runOnUiThread {
            val mgr = getSystemService(ClipboardManager::class.java) ?: return@runOnUiThread
            mgr.setPrimaryClip(ClipData.newPlainText("XP", text))
        }
    }

    @Deprecated("Required for NativeActivity VPN consent result")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == REQ_VPN_CONSENT) {
            Log.i(TAG, "onActivityResult VPN consent resultCode=$resultCode")
            if (resultCode == Activity.RESULT_OK) {
                launchVpnService(XpVpnService.ACTION_START)
            } else {
                NativeBridge.nativeOnVpnPermissionDenied("未授予 VPN 权限")
            }
        }
    }

    private fun launchVpnService(actionName: String) {
        val intent = Intent(this, XpVpnService::class.java).apply {
            action = actionName
        }
        startForegroundService(intent)
    }
}
