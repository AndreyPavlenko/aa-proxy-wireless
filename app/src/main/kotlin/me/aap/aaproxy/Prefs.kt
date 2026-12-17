package me.aap.aaproxy

import android.companion.AssociationInfo
import android.companion.CompanionDeviceManager
import android.content.Context
import androidx.core.content.edit
import java.io.File
import kotlin.properties.ReadWriteProperty
import kotlin.reflect.KProperty

/** Copies the certificates bundled in `assets/certs` into `filesDir/certs`; the core reads them from disk. */
fun Context.installCerts(): File =
    File(filesDir, "certs").apply {
        deleteRecursively()
        mkdirs()
        assets.list("certs")?.forEach { n ->
            assets.open("certs/$n").use { i -> File(this, n).outputStream().use { i.copyTo(it) } }
        }
    }

fun Context.carAssociation(mac: String): AssociationInfo? =
    getSystemService(CompanionDeviceManager::class.java)
        .myAssociations
        .find { mac.equals(it.deviceMacAddress?.toString(), true) }

class Prefs(
    ctx: Context,
) {
    private val sp = ctx.getSharedPreferences("aaproxy", Context.MODE_PRIVATE)

    var carAddress: String?
        get() = sp.getString("carAddress", null)
        set(v) = sp.edit { putString("carAddress", v) }

    // host:port of the test head unit (Diagnostics); used only by "Start test session"
    var testHeadUnit: String
        get() = sp.getString("testHeadUnit", null) ?: "127.0.0.1:5000"
        set(v) = sp.edit { putString("testHeadUnit", v) }
    var dpi: Int
        get() = sp.getInt("dpi", 0)
        set(v) = sp.edit { putInt("dpi", v) }
    var noTapRestriction by flag()
    var videoInMotion by flag()
    var developerMode by flag(true)
    // While the car shows its own screen (reverse camera), keep it from the phone: a full-screen app (Fermata) plays on
    var keepScreen by flag()
    var leaveToMap by flag(true)
    var touchpadMouse by flag()
    var dpadMouse by flag()
    var diag by flag()
    var autoUpdate by flag()

    val flags: Int
        get() =
            (if (noTapRestriction) Native.FLAG_NO_TAP_RESTRICTION else 0) or
                (if (videoInMotion) Native.FLAG_VIDEO_IN_MOTION else 0) or
                (if (developerMode) Native.FLAG_DEVELOPER_MODE else 0) or
                (if (keepScreen) Native.FLAG_KEEP_SCREEN else 0) or
                (if (leaveToMap) Native.FLAG_LEAVE_TO_MAP else 0) or
                (if (touchpadMouse) Native.FLAG_TOUCHPAD_MOUSE else 0) or
                (if (dpadMouse) Native.FLAG_DPAD_MOUSE else 0)

    private fun flag(default: Boolean = false) =
        object : ReadWriteProperty<Any?, Boolean> {
            override fun getValue(
                thisRef: Any?,
                property: KProperty<*>,
            ) = sp.getBoolean(property.name, default)

            override fun setValue(
                thisRef: Any?,
                property: KProperty<*>,
                value: Boolean,
            ) = sp.edit { putBoolean(property.name, value) }
        }
}
