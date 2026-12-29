package me.aap.aaproxy

import com.google.protobuf.ByteString
import java.util.ArrayDeque
import java.util.concurrent.Executor
import java.util.concurrent.Executors
import me.aap.aaproxy.proto.NavEvents.NavigationCurrentPosition
import me.aap.aaproxy.proto.NavEvents.NavigationDestinationDistance
import me.aap.aaproxy.proto.NavEvents.NavigationLane
import me.aap.aaproxy.proto.NavEvents.NavigationManeuver
import me.aap.aaproxy.proto.NavEvents.NavigationManeuver.NavigationType
import me.aap.aaproxy.proto.NavEvents.NavigationNextTurnDistanceEvent
import me.aap.aaproxy.proto.NavEvents.NavigationNextTurnEvent
import me.aap.aaproxy.proto.NavEvents.NavigationNextTurnEvent.NextTurnEnum
import me.aap.aaproxy.proto.NavEvents.NavigationNextTurnEvent.TurnSide
import me.aap.aaproxy.proto.NavEvents.NavigationState
import me.aap.aaproxy.proto.NavEvents.NavigationStatus
import me.aap.aaproxy.proto.NavEvents.NavigationStatus.NavigationStatusEnum
import me.aap.aaproxy.proto.NavEvents.NavigationStatusMessageId
import me.aap.aaproxy.proto.NavEvents.NavigationStep
import me.aap.aaproxy.proto.NavEvents.NavigationStepDistance

/** The next maneuver, from either API: replaced as a unit, never merged with an earlier one. */
sealed class Turn {
	/** A [NavigationType] number, kept also when this build does not name it (androidx.car.app numbering); 0 if unknown. */
	abstract val maneuver: Int

	/** Roundabout exit number; null if none. */
	abstract val exit: Int?

	/** Roundabout exit angle in degrees; null if none. */
	abstract val angle: Int?

	/** The maneuver's road: a street name, never logged. */
	abstract val road: String?

	/** The phone's cue ("Toward ..."), never logged: the newer API only. */
	abstract val cue: String?

	/** The turn image (PNG) the phone rendered: the deprecated API only. */
	abstract val image: ByteString?

	/** Lanes, left to right: the newer API only. */
	abstract val lanes: List<NavigationLane>

	/** The maneuver after this one: the newer API only. */
	abstract val then: NavigationManeuver?

	/** The deprecated turn event. */
	class Legacy(val event: NavigationNextTurnEvent) : Turn() {
		override val maneuver = legacyManeuver(event)
		override val exit get() = if (event.hasTurnNumber()) event.turnNumber else null
		override val angle get() = if (event.hasTurnAngle()) event.turnAngle else null
		override val road get() = if (event.hasRoad()) event.road else null
		override val cue: String? get() = null
		override val image get() = if (event.hasImage()) event.image else null
		override val lanes: List<NavigationLane> get() = emptyList()
		override val then: NavigationManeuver? get() = null
	}

	/** The first step of a [NavigationState], and the second as [then]. */
	class Modern(val step: NavigationStep, val next: NavigationStep?) : Turn() {
		private val m = step.maneuver
		override val maneuver get() = m.type
		override val exit get() = if (m.hasRoundaboutExitNumber()) m.roundaboutExitNumber else null
		override val angle get() = if (m.hasRoundaboutExitAngle()) m.roundaboutExitAngle else null
		override val road get() = step.road.name.ifEmpty { null }
		override val cue get() = step.cue.alternateTextList.firstOrNull()
		override val image: ByteString? get() = null
		override val lanes: List<NavigationLane> get() = step.lanesList
		override val then get() = next?.takeIf { it.hasManeuver() }?.maneuver
	}
}

/** Progress to the next maneuver, from either API. */
sealed class Progress {
	/** Meters to the maneuver; null if unknown. */
	abstract val meters: Int?

	/** Seconds to the maneuver; null if unknown (not 0). */
	abstract val seconds: Long?

	/** The distance as the phone displays it, without the unit ("300", "1.2"); null if none. */
	abstract val display: String?

	/** Unit of [display]: a `DistanceUnits` number. */
	abstract val unit: Int

	/** The deprecated distance event. */
	class Legacy(val event: NavigationNextTurnDistanceEvent) : Progress() {
		override val meters get() = if (event.hasDistanceMeters()) event.distanceMeters else null
		override val seconds get() = if (event.hasTimeToTurnSeconds()) event.timeToTurnSeconds.toLong() else null
		override val display get() = if (event.hasDisplayDistanceE3()) legacyDisplay(event.displayDistanceE3, unit) else null
		override val unit get() = event.displayDistanceUnit
	}

	class Modern(val step: NavigationStepDistance) : Progress() {
		override val meters get() = if (step.distance.hasMeters()) step.distance.meters else null
		override val seconds get() = if (step.hasTimeToStepSeconds()) step.timeToStepSeconds else null
		override val display get() = if (step.distance.hasDisplayValue()) step.distance.displayValue else null
		override val unit get() = step.distance.displayUnits
	}
}

/** The navigation state as published; immutable. */
class Guidance(
	/** The route is being recalculated: no instructions until the new route's. */
	val rerouting: Boolean,
	val turn: Turn?,
	val progress: Progress?,
	/** To the first destination. */
	val arrival: NavigationDestinationDistance?
) {
	/** Numbers and counts only: no road, cue, image or address. */
	fun summary() = "rerouting=$rerouting maneuver=${turn?.maneuver} exit=${turn?.exit} angle=${turn?.angle} " +
		"then=${turn?.then?.type} lanes=${turn?.lanes?.size} imageBytes=${turn?.image?.size()} " +
		"meters=${progress?.meters} seconds=${progress?.seconds} unit=${progress?.unit} " +
		"arrival=${arrival?.takeIf { it.hasTimeToArrivalSeconds() }?.let { "${it.timeToArrivalSeconds}s" }}"
}

/** Deprecated turn event -> [NavigationType] number. A turn whose side is absent or unspecified is UNKNOWN (a generic
 * hint), never LEFT or straight on. */
internal fun legacyManeuver(e: NavigationNextTurnEvent): Int {
	val side = if (e.hasTurnSide()) e.turnSide else 0

	fun sided(left: NavigationType, right: NavigationType, none: NavigationType) = when (side) {
		TurnSide.LEFT_VALUE -> left
		TurnSide.RIGHT_VALUE -> right
		else -> none
	}.number
	return when (e.event) {
		NextTurnEnum.DEPART_VALUE -> NavigationType.DEPART_VALUE

		NextTurnEnum.NAME_CHANGE_VALUE -> NavigationType.NAME_CHANGE_VALUE

		NextTurnEnum.SLIGHT_TURN_VALUE ->
			sided(NavigationType.TURN_SLIGHT_LEFT, NavigationType.TURN_SLIGHT_RIGHT, NavigationType.UNKNOWN)

		NextTurnEnum.TURN_VALUE ->
			sided(NavigationType.TURN_NORMAL_LEFT, NavigationType.TURN_NORMAL_RIGHT, NavigationType.UNKNOWN)

		NextTurnEnum.SHARP_TURN_VALUE ->
			sided(NavigationType.TURN_SHARP_LEFT, NavigationType.TURN_SHARP_RIGHT, NavigationType.UNKNOWN)

		NextTurnEnum.U_TURN_VALUE ->
			sided(NavigationType.U_TURN_LEFT, NavigationType.U_TURN_RIGHT, NavigationType.UNKNOWN)

		NextTurnEnum.ON_RAMP_VALUE ->
			sided(NavigationType.ON_RAMP_NORMAL_LEFT, NavigationType.ON_RAMP_NORMAL_RIGHT, NavigationType.UNKNOWN)

		NextTurnEnum.OFF_RAMP_VALUE ->
			sided(NavigationType.OFF_RAMP_NORMAL_LEFT, NavigationType.OFF_RAMP_NORMAL_RIGHT, NavigationType.UNKNOWN)

		NextTurnEnum.FORK_VALUE -> sided(NavigationType.FORK_LEFT, NavigationType.FORK_RIGHT, NavigationType.UNKNOWN)

		NextTurnEnum.MERGE_VALUE ->
			sided(NavigationType.MERGE_LEFT, NavigationType.MERGE_RIGHT, NavigationType.MERGE_SIDE_UNSPECIFIED)

		NextTurnEnum.ROUNDABOUT_ENTER_VALUE -> NavigationType.ROUNDABOUT_ENTER_VALUE

		NextTurnEnum.ROUNDABOUT_EXIT_VALUE -> NavigationType.ROUNDABOUT_EXIT_VALUE

		// The side is the traffic side here: RIGHT for right-hand traffic (counterclockwise), whatever the exit, as Google
		// Maps sent it on a drive in right-hand traffic; LEFT for left-hand traffic (clockwise). Without a side, the direction
		// is unknown: a roundabout all the same
		NextTurnEnum.ROUNDABOUT_ENTER_AND_EXIT_VALUE ->
			sided(
				NavigationType.ROUNDABOUT_ENTER_AND_EXIT_CW,
				NavigationType.ROUNDABOUT_ENTER_AND_EXIT_CCW,
				NavigationType.ROUNDABOUT_ENTER
			)

		NextTurnEnum.STRAIGHT_VALUE -> NavigationType.STRAIGHT_VALUE

		NextTurnEnum.FERRY_BOAT_VALUE -> NavigationType.FERRY_BOAT_VALUE

		NextTurnEnum.FERRY_TRAIN_VALUE -> NavigationType.FERRY_TRAIN_VALUE

		NextTurnEnum.DESTINATION_VALUE ->
			sided(NavigationType.DESTINATION_LEFT, NavigationType.DESTINATION_RIGHT, NavigationType.DESTINATION)

		else -> NavigationType.UNKNOWN_VALUE
	}
}

/** Deprecated distance in thousandths, as displayed: tenths for the *_P1 units. */
internal fun legacyDisplay(e3: Int, unit: Int): String {
	val tenths = unit == NavigationNextTurnDistanceEvent.DistanceUnits.KILOMETERS_P1_VALUE ||
		unit == NavigationNextTurnDistanceEvent.DistanceUnits.MILES_P1_VALUE
	return if (tenths) {
		val t = Math.round(e3 / 100.0)
		"${t / 10}.${Math.abs(t % 10)}"
	} else {
		Math.round(e3 / 1000.0).toString()
	}
}

/**
 * The navigation state of one route, built from the channel's messages; not thread-safe. Each source of a component is
 * kept as received (immutable messages), and only the component a message affects is compared.
 */
internal class NavTracker {
	private var rerouting = false
	private var turn: Turn? = null
	private var progress: Progress? = null
	private var arrival: NavigationDestinationDistance? = null

	// This route sent a usable turn / step distance of the newer API: the deprecated ones are ignored until the route resets
	private var modernTurn = false
	private var modernProgress = false

	/** True if [body] of message [id] changed the state. A malformed body throws and leaves the state unchanged. */
	fun update(id: Int, body: ByteArray): Boolean = when (id) {
		NavigationStatusMessageId.INSTRUMENT_CLUSTER_STOP_VALUE -> reset()

		NavigationStatusMessageId.INSTRUMENT_CLUSTER_NAVIGATION_STATUS_VALUE -> status(NavigationStatus.parseFrom(body))

		// Once the newer API took over, the deprecated events are not even parsed
		NavigationStatusMessageId.INSTRUMENT_CLUSTER_NAVIGATION_TURN_EVENT_VALUE -> !modernTurn && run {
			val e = NavigationNextTurnEvent.parseFrom(body)
			setTurn(Turn.Legacy(e)) { (it as? Turn.Legacy)?.event == e }
		}

		NavigationStatusMessageId.INSTRUMENT_CLUSTER_NAVIGATION_DISTANCE_EVENT_VALUE -> !modernProgress && run {
			val e = NavigationNextTurnDistanceEvent.parseFrom(body)
			setProgress(Progress.Legacy(e)) { (it as? Progress.Legacy)?.event == e }
		}

		NavigationStatusMessageId.INSTRUMENT_CLUSTER_NAVIGATION_STATE_VALUE -> state(NavigationState.parseFrom(body))

		NavigationStatusMessageId.INSTRUMENT_CLUSTER_NAVIGATION_CURRENT_POSITION_VALUE ->
			position(NavigationCurrentPosition.parseFrom(body))

		else -> false
	}

	/** The state to publish; null when there is none. */
	fun view(): Guidance? = if (rerouting || turn != null || progress != null || arrival != null) {
		Guidance(rerouting, turn, progress, arrival)
	} else {
		null
	}

	private fun status(m: NavigationStatus): Boolean {
		// An unknown status changes nothing
		if (!m.hasStatus()) return false
		return when (m.status) {
			NavigationStatusEnum.ACTIVE_VALUE -> rerouting.also { rerouting = false }

			NavigationStatusEnum.REROUTING_VALUE -> {
				// The old route's instructions are stale
				val changed = !rerouting || turn != null || progress != null || arrival != null
				reset()
				rerouting = true
				changed
			}

			NavigationStatusEnum.INACTIVE_VALUE, NavigationStatusEnum.UNAVAILABLE_VALUE -> reset()

			else -> false
		}
	}

	private fun state(m: NavigationState): Boolean {
		// No steps: no turn to show
		if (m.stepsCount == 0) return (turn != null).also { turn = null }
		val step = m.getSteps(0)
		// A step without a maneuver is no usable turn: ignored, and the deprecated turn stays in use
		if (!step.hasManeuver()) return false
		modernTurn = true
		val next = if (m.stepsCount > 1) m.getSteps(1) else null
		return setTurn(Turn.Modern(step, next)) { it is Turn.Modern && it.step == step && it.next == next }
	}

	private fun position(m: NavigationCurrentPosition): Boolean {
		var changed = false
		val d = m.stepDistance
		// Only a usable step distance takes over from the deprecated distance event, not an arrival-only update
		if (m.hasStepDistance() && (d.distance.hasMeters() || d.distance.hasDisplayValue())) {
			modernProgress = true
			changed = setProgress(Progress.Modern(d)) { (it as? Progress.Modern)?.step == d }
		}
		if (m.destinationDistancesCount > 0) {
			val a = m.getDestinationDistances(0)
			if (a != arrival) {
				arrival = a
				changed = true
			}
		}
		return changed
	}

	private inline fun setTurn(t: Turn, same: (Turn?) -> Boolean): Boolean {
		if (same(turn)) return false
		turn = t
		return true
	}

	private inline fun setProgress(p: Progress, same: (Progress?) -> Boolean): Boolean {
		if (same(progress)) return false
		progress = p
		return true
	}

	/** Everything, the source choices included; true if there was anything. */
	private fun reset(): Boolean {
		val had = view() != null
		rerouting = false
		turn = null
		progress = null
		arrival = null
		modernTurn = false
		modernProgress = false
		return had
	}
}

/**
 * Receives the navigation channel's messages for one session on the session thread and processes them on one worker:
 * the session thread never parses, logs or waits for capacity. Pending messages are bounded; on overflow or a reset,
 * everything pending and published is dropped at once (a new generation).
 */
class NavReceiver(
	private val log: (String) -> Unit,
	private val worker: Executor = WORKER,
	/** [guidance] changed; called on the session thread or the worker, must not block. */
	private val onChange: () -> Unit = {}
) {
	private class Msg(val gen: Int, val id: Int, val body: ByteArray)

	private val lock = Any()
	private val queue = ArrayDeque<Msg>()
	private var bytes = 0
	private var gen = 0
	private var draining = false
	private var closed = false

	// What the session thread did, for the worker to log
	private var dropped = 0
	private var cleared = false

	// Worker only
	private var tracker = NavTracker()
	private var trackerGen = 0
	private val unparsed = HashSet<Int>()

	/** The current navigation state; null if none. */
	@Volatile
	var guidance: Guidance? = null
		private set

	@Volatile
	private var heard = System.nanoTime()

	/** Time since the phone's last message, changed state or not. */
	val silentMs get() = (System.nanoTime() - heard) / 1_000_000

	/** Session thread: one message (its body without the id), or with a null body an immediate reset. */
	fun offer(id: Int, body: ByteArray?) {
		val start =
			synchronized(lock) {
				if (closed) return
				if (body == null) {
					clear()
				} else {
					heard = System.nanoTime()
					if (queue.size >= MAX_PENDING || bytes + body.size > MAX_PENDING_BYTES) {
						// Behind: drop the backlog and what was shown, and go on from this message
						dropped += queue.size
						clear()
					}
					queue.add(Msg(gen, id, body))
					bytes += body.size
				}
				!draining.also { draining = true }
			}
		if (start) worker.execute(::drain)
	}

	/** Session thread: [offer]; on a failure, closes this receiver and returns the failure. */
	fun deliver(id: Int, body: ByteArray?): Throwable? = try {
		offer(id, body)
		null
	} catch (e: Throwable) {
		runCatching { close() }
		e
	}

	/** Session end: nothing more is taken or published. */
	fun close() {
		synchronized(lock) {
			closed = true
			clear()
		}
	}

	// Holding lock
	private fun clear() {
		gen++
		queue.clear()
		bytes = 0
		if (guidance != null) {
			guidance = null
			cleared = true
			onChange()
		}
	}

	// Holding lock: what to log for the session thread's drops
	private fun notes(): String? {
		val n =
			when {
				dropped > 0 -> "nav: behind, $dropped pending messages dropped"
				cleared -> "nav: none"
				else -> null
			}
		dropped = 0
		cleared = false
		return n
	}

	private fun drain() {
		try {
			while (true) {
				var notes: String? = null
				val m =
					synchronized(lock) {
						notes = notes()
						queue.pollFirst()?.also { bytes -= it.body.size } ?: run {
							draining = false
							null
						}
					}
				notes?.let(log)
				process(m ?: return)
			}
		} catch (e: Throwable) {
			// Not stuck: the next message starts the worker again
			synchronized(lock) { draining = false }
			throw e
		}
	}

	private fun process(m: Msg) {
		// A new generation starts from nothing, the source choices included
		if (m.gen != trackerGen) {
			tracker = NavTracker()
			trackerGen = m.gen
		}
		val changed =
			try {
				tracker.update(m.id, m.body)
			} catch (e: Exception) {
				// Once per message id; no exception text: it may carry navigation data
				if (unparsed.add(m.id)) log("nav: message 0x${m.id.toString(16)} not parsed: ${e.javaClass.simpleName}")
				false
			}
		if (!changed) return
		val g = tracker.view()
		val published = synchronized(lock) { (!closed && gen == m.gen).also { if (it) guidance = g } }
		// Outside the lock: the session thread never waits for the log
		if (published) {
			onChange()
			log("nav: ${g?.summary() ?: "none"}")
		}
	}

	companion object {
		const val MAX_PENDING = 64
		const val MAX_PENDING_BYTES = 2 shl 20

		private val WORKER: Executor by lazy {
			Executors.newSingleThreadExecutor { r -> Thread(r, "AaProxyNav").apply { isDaemon = true } }
		}
	}
}
