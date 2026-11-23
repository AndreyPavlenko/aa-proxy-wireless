package me.aap.aaproxy

import android.companion.AssociationInfo
import android.companion.CompanionDeviceManager
import android.companion.CompanionDeviceService
import android.companion.DevicePresenceEvent
import android.os.Build.VERSION.SDK_INT
import androidx.annotation.RequiresApi

class CarPresenceService : CompanionDeviceService() {
    override fun onCreate() {
        super.onCreate()
        Diag.update(this)
    }

    @Suppress("OVERRIDE_DEPRECATION")
    override fun onDeviceAppeared(info: AssociationInfo) {
        if (SDK_INT >= 36 || !isCar(info)) return
        Diag.log { "Car appeared" }
        ProxyService.start(this)
    }

    @Suppress("OVERRIDE_DEPRECATION")
    override fun onDeviceDisappeared(info: AssociationInfo) {
        if (SDK_INT >= 36 || !isCar(info)) return
        Diag.log { "Car disappeared" }
        ProxyService.carAbsent(this)
    }

    @RequiresApi(36)
    override fun onDevicePresenceEvent(event: DevicePresenceEvent) {
        val cdm = getSystemService(CompanionDeviceManager::class.java)
        if (cdm.myAssociations.none { it.id == event.associationId && isCar(it) }) return
        Diag.log { "Car presence event ${event.event}" }
        when (event.event) {
            DevicePresenceEvent.EVENT_BT_CONNECTED, DevicePresenceEvent.EVENT_BLE_APPEARED -> ProxyService.start(this)
            DevicePresenceEvent.EVENT_BT_DISCONNECTED, DevicePresenceEvent.EVENT_BLE_DISAPPEARED -> ProxyService.carAbsent(this)
        }
    }

    private fun isCar(info: AssociationInfo) = Prefs(this).carAddress?.equals(info.deviceMacAddress?.toString(), ignoreCase = true) == true
}
