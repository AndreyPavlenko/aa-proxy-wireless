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
		// Unchecked while the callback was queued: nothing would report that the car left
		if (SDK_INT >= 36 || info.mac !in cars()) return
		Diag.log { "Car ${info.mac.takeLast(5)} appeared" }
		ProxyService.start(this, info.mac)
	}

	@Suppress("OVERRIDE_DEPRECATION")
	override fun onDeviceDisappeared(info: AssociationInfo) {
		if (SDK_INT >= 36 || info.mac !in cars()) return
		Diag.log { "Car ${info.mac.takeLast(5)} disappeared" }
		ProxyService.carAbsent(this, info.mac)
	}

	@RequiresApi(36)
	override fun onDevicePresenceEvent(event: DevicePresenceEvent) {
		val mac =
			getSystemService(CompanionDeviceManager::class.java)
				.myAssociations
				.find { it.id == event.associationId }
				?.mac ?: return
		Diag.log { "Car ${mac.takeLast(5)} presence event ${event.event}" }
		when (event.event) {
			DevicePresenceEvent.EVENT_BT_CONNECTED, DevicePresenceEvent.EVENT_BLE_APPEARED -> ProxyService.start(
				this,
				mac
			)

			DevicePresenceEvent.EVENT_BT_DISCONNECTED, DevicePresenceEvent.EVENT_BLE_DISAPPEARED -> ProxyService.carAbsent(
				this,
				mac
			)
		}
	}
}
