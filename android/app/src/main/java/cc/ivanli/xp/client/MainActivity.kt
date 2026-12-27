package cc.ivanli.xp.client

import android.app.Activity
import android.app.NativeActivity
import android.content.Intent
import android.net.VpnService
import android.os.Bundle
import java.io.File

/** Same-process NativeActivity hosting Slint UI alongside XpVpnService (ADR 0056). */
class MainActivity : NativeActivity() {
    companion object {
        private const val REQ_VPN_CONSENT = 4102
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        val cfg = File(filesDir, "config.json").absolutePath
        NativeBridge.nativeInit(cfg, false)
        super.onCreate(savedInstanceState)
    }

    fun requestStartVpn() {
        val consent = VpnService.prepare(this)
        if (consent != null) {
            startActivityForResult(consent, REQ_VPN_CONSENT)
        } else {
            launchVpnService()
        }
    }

    @Deprecated("Required for NativeActivity VPN consent result")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == REQ_VPN_CONSENT && resultCode == Activity.RESULT_OK) {
            launchVpnService()
        }
    }

    private fun launchVpnService() {
        val intent = Intent(this, XpVpnService::class.java).apply {
            action = XpVpnService.ACTION_START
        }
        startForegroundService(intent)
    }
}
