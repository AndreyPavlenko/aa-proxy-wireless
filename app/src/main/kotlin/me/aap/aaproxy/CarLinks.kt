package me.aap.aaproxy

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow

// On a cold start the HU drops its first ACL ~0.5 s in and re-pages. An L2CAP channel pending at
// that drop makes the phone re-page too; the pages collide (CONTROLLER_BUSY) and the next link
// carries no L2CAP at all until Bluetooth is restarted. So RFCOMM waits for a link this old.
internal const val SETTLE_MS = 3_000L

/** Cars with a live Bluetooth link, and the car of the current session. Lock: the instance itself. */
internal class CarLinks {
	// Address to elapsedRealtime when the link came up
	private val up = LinkedHashMap<String, Long>()

	// While searching: no car is paged sooner than SETTLE_MS after this
	private var since = 0L
	private val _car = MutableStateFlow<String?>(null)

	// null: no session, a test session, or a manual start still searching
	val car: StateFlow<String?> = _car

	/** The session has a car and its link is down. */
	@get:Synchronized
	val gone get() = _car.value.let { it != null && it !in up }

	/** The linked car to start next. Forgets unchecked cars: their disappearance is not reported. */
	@Synchronized
	fun waiting(checked: Set<String>): String? {
		up.keys.retainAll(checked)
		return up.keys.firstOrNull()
	}

	/** Starts a session with this car, or a search if null. */
	@Synchronized
	fun begin(mac: String?, now: Long) {
		_car.value = mac
		since = now
	}

	@Synchronized
	fun appeared(mac: String, now: Long) {
		up[mac] = now
	}

	@Synchronized
	fun disappeared(mac: String, now: Long) {
		up -= mac
		since = now
	}

	/** Whether RFCOMM to this car may be attempted now. */
	@Synchronized
	fun ready(mac: String, now: Long): Boolean {
		val car = _car.value
		if (car != null && car != mac) return false
		val t = up[mac] ?: if (car == null) since else return false
		return now - t >= SETTLE_MS
	}

	/** The car refused RFCOMM during the search: its appearance is used up. */
	@Synchronized
	fun refused(mac: String) {
		// Its link may be younger than SETTLE_MS
		if (_car.value == null) up.remove(mac)?.let { since = maxOf(since, it) }
	}

	/** The search found a car. */
	@Synchronized
	fun claim(mac: String, now: Long) {
		if (_car.value != null) return
		_car.value = mac
		up.putIfAbsent(mac, now)
	}

	/** The attempt with the found car failed: its appearance is used up, the search goes on. */
	@Synchronized
	fun abandon(now: Long) {
		up -= _car.value ?: return
		begin(null, now)
	}

	/** The session is over: its car is served. Cars that appeared and were not tried keep waiting. */
	@Synchronized
	fun end() {
		_car.value?.let { up -= it }
		_car.value = null
	}

	@Synchronized
	fun clear() = up.clear()
}
