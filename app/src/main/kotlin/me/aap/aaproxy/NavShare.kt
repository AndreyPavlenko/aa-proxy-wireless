package me.aap.aaproxy

import android.content.Intent
import android.icu.text.MeasureFormat
import android.icu.text.NumberFormat
import android.icu.util.Measure
import android.icu.util.MeasureUnit
import android.os.Handler
import android.os.Looper
import androidx.core.os.bundleOf
import java.util.Locale
import java.util.concurrent.atomic.AtomicBoolean
import me.aap.aaproxy.proto.NavEvents.NavigationDistance.DistanceUnits
import me.aap.aaproxy.proto.NavEvents.NavigationLane

/**
 * Broadcasts the session's navigation state to apps that show it in their own UI on the car screen: the public API is
 * described in the README. The video is not touched.
 */
internal object NavShare {
	const val ACTION = "me.aap.aaproxy.action.NAV"

	// An app that starts in the middle of a route learns the state, and one that hears nothing knows that the proxy is gone
	private const val REPEAT_MS = 5_000L

	// The turn and the distance to it come as separate messages: not a new turn with the old distance
	private const val SETTLE_MS = 100L

	// A route must not keep starting other apps' processes, and an app that was away needs only the latest state
	private const val FLAGS = Intent.FLAG_RECEIVER_REGISTERED_ONLY or Intent.FLAG_RECEIVER_REPLACE_PENDING

	private val main = Handler(Looper.getMainLooper())
	private val refresh = Runnable(::send)

	// Not restarted by further changes: a cluster may take them more often than SETTLE_MS
	private val settling = AtomicBoolean()

	// Main thread
	private var active = false

	/** Any thread: the state may have changed. */
	fun changed() {
		if (settling.getAndSet(true)) return
		main.removeCallbacks(refresh)
		main.postDelayed(refresh, SETTLE_MS)
	}

	private fun send() {
		// In this order: a post of changed() must not be removed with settling left set
		main.removeCallbacks(refresh)
		settling.set(false)
		val nav = Overlay.nav
		val g = nav?.guidance
		if (g == null && !active) return
		active = g != null
		val extras = g?.let { extras(it, nav.silentMs, ::text) } ?: mapOf("active" to false)
		Overlay.app?.sendBroadcast(
			Intent(ACTION).addFlags(FLAGS).putExtras(bundleOf(*extras.toList().toTypedArray())),
			Overlay.PERMISSION
		)
		if (active) main.postDelayed(refresh, REPEAT_MS)
	}

	private fun text(value: Double, units: Int): String {
		val unit =
			when (units) {
				DistanceUnits.KILOMETERS_VALUE, DistanceUnits.KILOMETERS_P1_VALUE -> MeasureUnit.KILOMETER
				DistanceUnits.MILES_VALUE, DistanceUnits.MILES_P1_VALUE -> MeasureUnit.MILE
				DistanceUnits.FEET_VALUE -> MeasureUnit.FOOT
				DistanceUnits.YARDS_VALUE -> MeasureUnit.YARD
				else -> MeasureUnit.METER
			}
		val number = NumberFormat.getInstance().apply { maximumFractionDigits = 1 }
		return MeasureFormat
			.getInstance(Locale.getDefault(), MeasureFormat.FormatWidth.SHORT, number)
			.format(Measure(value, unit))
	}
}

/** The extras for [g]; what is unknown is absent. [text] formats a distance in `DistanceUnits`. */
internal fun extras(g: Guidance, ageMs: Long, text: (Double, Int) -> String): Map<String, Any> {
	val t = g.turn
	val p = g.progress
	val road = t?.road?.ifEmpty { null }
	return listOf(
		"active" to true,
		"age" to ageMs,
		"rerouting" to g.rerouting,
		"maneuver" to t?.maneuver,
		// The deprecated event has zeros when there is no roundabout
		"exit" to t?.exit?.takeIf { it > 0 },
		"angle" to t?.angle?.takeIf { it > 0 },
		"road" to road,
		"cue" to t?.cue?.takeIf { it.isNotEmpty() && it != road },
		"lanes" to t?.lanes?.takeIf { it.isNotEmpty() }?.map(::lane)?.toIntArray(),
		"then" to t?.then?.type,
		// Protocol 1.7 leaves out 0 m, at the maneuver itself
		"meters" to (p?.meters ?: 0.takeIf { p?.shown == 0.0 }),
		"seconds" to p?.seconds?.toInt(),
		"distance" to p?.let { distance(it, text) },
		"arrival" to g.arrival?.estimatedTimeAtArrival?.ifEmpty { null },
		"arrival_seconds" to g.arrival?.takeIf { it.hasTimeToArrivalSeconds() }?.timeToArrivalSeconds?.toInt()
	).mapNotNull { (k, v) -> v?.let { k to it } }.toMap()
}

/** The distance as the navigation app rounds it, in [Progress.unit]; "1,2" is a fraction, "1,000" is not. */
private val Progress.shown: Double?
	get() = display
		?.takeIf { unit != DistanceUnits.UNKNOWN_DISTANCE_UNIT_VALUE }
		?.replace(Regex("[.,](?=\\d{3}$)"), "")
		?.replace(',', '.')
		?.toDoubleOrNull()

/** [shown], else from the meters. */
private fun distance(p: Progress, text: (Double, Int) -> String): String? {
	val shown = p.shown
	val m = p.meters
	return when {
		shown != null -> text(shown, p.unit)
		m == null -> null
		m < 1000 -> text(m.toDouble(), DistanceUnits.METERS_VALUE)
		else -> text(m / 1000.0, DistanceUnits.KILOMETERS_P1_VALUE)
	}
}

/** A bit `1 << Shape` for each direction of the lane, and the same shifted by 16 for those to take. */
private fun lane(l: NavigationLane): Int = l.laneDirectionsList.fold(0) { bits, d ->
	if (d.shape !in 0..15) return@fold bits
	val b = 1 shl d.shape
	bits or b or if (d.isHighlighted) b shl 16 else 0
}
