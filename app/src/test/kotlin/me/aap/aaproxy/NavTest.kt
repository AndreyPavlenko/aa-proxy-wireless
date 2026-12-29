package me.aap.aaproxy

import com.google.protobuf.InvalidProtocolBufferException
import java.util.ArrayDeque
import java.util.concurrent.Executor
import java.util.concurrent.RejectedExecutionException
import me.aap.aaproxy.proto.NavEvents.NavigationManeuver.NavigationType
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

// Message ids (NavigationStatusMessageId)
private const val START = 0x8001
private const val STOP = 0x8002
private const val STATUS = 0x8003
private const val TURN = 0x8004
private const val DISTANCE = 0x8005
private const val STATE = 0x8006
private const val POSITION = 0x8007
private const val ENERGY = 0x8008

// Wire fixtures (nav_events.proto), as the phone sends them
// road "Str. Test", turn_side LEFT, event TURN, a 4-byte image
private const val LEGACY_TURN = "0a095374722e205465737410011804220489504e47"

// road "Str. Test", event TURN, no side
private const val LEGACY_TURN_NO_SIDE = "0a095374722e20546573741804"

// event U_TURN, no side
private const val LEGACY_U_TURN_NO_SIDE = "1806"

// event ROUNDABOUT_ENTER_AND_EXIT, turn_number 2, no side
private const val LEGACY_ROUNDABOUT_NO_SIDE = "180d2802"

// turn_side RIGHT, event ROUNDABOUT_ENTER_AND_EXIT, turn_number 2
private const val LEGACY_ROUNDABOUT = "1002180d2802"

// 1234 m, 60 s, display 1.200 KILOMETERS_P1
private const val LEGACY_DISTANCE = "08d209103c18b0092003"

// 900 m, 45 s, display 900 METERS
private const val LEGACY_DISTANCE_2 = "088407102d1884072001"

// Step 1: ROUNDABOUT_ENTER_AND_EXIT_CCW exit 2 at 90°, road "Bd. Test", lanes [NORMAL_LEFT] [STRAIGHT (highlighted),
// SLIGHT_RIGHT], cue "Toward X"; step 2: TURN_NORMAL_LEFT
internal const val MODERN_STATE =
	"0a320a0608221002185a120a0a0842642e20546573741a040a0208041a0a0a04080110010a020803220a0a08546f7761726420580a040a020807"

// One step: maneuver 12345 (unnamed) exit 2, an unknown field 50 in the step; unknown fields 99 and 100 at the top
private const val MODERN_STATE_UNKNOWN = "0a0a0a0508b9601002900305980601a206027a7a"

// Step distance 40 m, "40" METERS, 16 s; arrival "20:57" in 838 s
internal const val POSITION_FULL = "0a0c0a0808281202343018011010120a120532303a353718c606"

// Step distance 5 m, 0 s
private const val POSITION_ZERO_TIME = "0a060a0208051000"

// Step distance 5 m, time unknown
private const val POSITION_NO_TIME = "0a040a020805"

// Arrival in 800 s only
private const val ARRIVAL_ONLY = "120318a006"

// One step with a road but no maneuver
private const val STATE_NO_MANEUVER = "0a0512030a0158"

// A step distance with nothing in it
private const val POSITION_EMPTY_STEP = "0a00"

internal fun hex(s: String) = ByteArray(s.length / 2) { s.substring(2 * it, 2 * it + 2).toInt(16).toByte() }

class NavTrackerTest {
	private val t = NavTracker()

	private fun send(id: Int, body: String) = t.update(id, hex(body))

	private val g get() = t.view()!!

	@Test
	fun legacyOnly() {
		assertTrue(send(TURN, LEGACY_TURN))
		assertTrue(send(DISTANCE, LEGACY_DISTANCE))
		val turn = g.turn!!
		assertEquals(NavigationType.TURN_NORMAL_LEFT_VALUE, turn.maneuver)
		assertEquals("Str. Test", turn.road)
		assertEquals(4, turn.image!!.size())
		assertNull(turn.exit)
		assertNull(turn.then)
		val p = g.progress!!
		assertEquals(1234, p.meters)
		assertEquals(60L, p.seconds)
		assertEquals("1.2", p.display)
		assertFalse(g.rerouting)
	}

	/** A turn without a side is unknown, never LEFT or straight on; a roundabout stays one. */
	@Test
	fun absentLegacySide() {
		send(TURN, LEGACY_TURN_NO_SIDE)
		assertEquals(NavigationType.UNKNOWN_VALUE, g.turn!!.maneuver)
		send(TURN, LEGACY_U_TURN_NO_SIDE)
		assertEquals(NavigationType.UNKNOWN_VALUE, g.turn!!.maneuver)
		send(TURN, LEGACY_ROUNDABOUT_NO_SIDE)
		assertEquals(NavigationType.ROUNDABOUT_ENTER_VALUE, g.turn!!.maneuver)
		assertEquals(2, g.turn!!.exit)
	}

	/** Newer-API data without a maneuver or a distance is not usable: the deprecated events stay in use. */
	@Test
	fun unusableModernData() {
		send(TURN, LEGACY_TURN)
		send(DISTANCE, LEGACY_DISTANCE)
		assertFalse(send(STATE, STATE_NO_MANEUVER))
		assertFalse(send(POSITION, POSITION_EMPTY_STEP))
		assertTrue(send(DISTANCE, LEGACY_DISTANCE_2))
		assertTrue(send(TURN, LEGACY_ROUNDABOUT))
		assertTrue(g.turn is Turn.Legacy)
		assertEquals(900, g.progress!!.meters)
	}

	/** The roundabout's side is the traffic side: RIGHT is counterclockwise. */
	@Test
	fun legacyRoundabout() {
		send(TURN, LEGACY_ROUNDABOUT)
		assertEquals(NavigationType.ROUNDABOUT_ENTER_AND_EXIT_CCW_VALUE, g.turn!!.maneuver)
		assertEquals(2, g.turn!!.exit)
	}

	@Test
	fun modernOnly() {
		assertTrue(send(STATE, MODERN_STATE))
		assertTrue(send(POSITION, POSITION_FULL))
		val turn = g.turn!!
		assertEquals(NavigationType.ROUNDABOUT_ENTER_AND_EXIT_CCW_VALUE, turn.maneuver)
		assertEquals(2, turn.exit)
		assertEquals(90, turn.angle)
		assertEquals("Bd. Test", turn.road)
		assertEquals("Toward X", turn.cue)
		assertNull(turn.image)
		assertEquals(listOf(1, 2), turn.lanes.map { it.laneDirectionsCount })
		assertTrue(turn.lanes[1].getLaneDirections(0).isHighlighted)
		assertEquals(NavigationType.TURN_NORMAL_LEFT_VALUE, turn.then!!.type)
		val p = g.progress!!
		assertEquals(40, p.meters)
		assertEquals(16L, p.seconds)
		assertEquals("40", p.display)
		assertEquals(838L, g.arrival!!.timeToArrivalSeconds)
		assertEquals("20:57", g.arrival!!.estimatedTimeAtArrival)
	}

	/** An unknown time is not zero. */
	@Test
	fun unknownTime() {
		send(POSITION, POSITION_NO_TIME)
		assertNull(g.progress!!.seconds)
		send(POSITION, POSITION_ZERO_TIME)
		assertEquals(0L, g.progress!!.seconds)
	}

	/** Each component prefers the newer API once this route sent it; a new route chooses again. */
	@Test
	fun interleaved() {
		send(TURN, LEGACY_TURN)
		send(DISTANCE, LEGACY_DISTANCE)
		// An arrival alone does not replace the deprecated distance
		assertTrue(send(POSITION, ARRIVAL_ONLY))
		assertTrue(send(DISTANCE, LEGACY_DISTANCE_2))
		assertEquals(900, g.progress!!.meters)
		// A modern turn replaces the deprecated one as a whole: no image carried over
		assertTrue(send(STATE, MODERN_STATE))
		assertTrue(g.turn is Turn.Modern)
		assertNull(g.turn!!.image)
		assertFalse(send(TURN, LEGACY_TURN))
		assertTrue(g.turn is Turn.Modern)
		// The deprecated distance still counts until a step distance arrives
		assertTrue(send(DISTANCE, LEGACY_DISTANCE))
		assertTrue(send(POSITION, POSITION_FULL))
		assertFalse(send(DISTANCE, LEGACY_DISTANCE_2))
		assertEquals(40, g.progress!!.meters)
		// Rerouting: the old instructions go, and so do the source choices
		assertTrue(send(STATUS, "0803"))
		assertTrue(g.rerouting)
		assertNull(g.turn)
		assertNull(g.progress)
		assertNull(g.arrival)
		assertTrue(send(TURN, LEGACY_TURN))
		assertTrue(g.turn is Turn.Legacy)
	}

	@Test
	fun duplicatesAreNoChange() {
		assertTrue(send(DISTANCE, LEGACY_DISTANCE))
		assertFalse(send(DISTANCE, LEGACY_DISTANCE))
		assertTrue(send(STATE, MODERN_STATE))
		assertFalse(send(STATE, MODERN_STATE))
		assertTrue(send(POSITION, POSITION_FULL))
		assertFalse(send(POSITION, POSITION_FULL))
	}

	/** A distance update leaves the turn, its image included, as it was. */
	@Test
	fun distanceKeepsTheTurn() {
		send(TURN, LEGACY_TURN)
		val turn = g.turn
		send(DISTANCE, LEGACY_DISTANCE)
		send(DISTANCE, LEGACY_DISTANCE_2)
		assertSame(turn, g.turn)
	}

	@Test
	fun lifecycle() {
		// Data shows guidance before any ACTIVE
		send(TURN, LEGACY_TURN)
		assertNotNull(t.view())
		// An unknown or missing status changes nothing; ACTIVE outside rerouting neither
		assertFalse(send(STATUS, "0809"))
		assertFalse(send(STATUS, ""))
		assertFalse(send(STATUS, "0801"))
		assertNotNull(t.view())
		for (end in listOf("0802", "0800")) {
			send(TURN, LEGACY_TURN)
			assertTrue(send(STATUS, end))
			assertNull(t.view())
		}
		send(TURN, LEGACY_TURN)
		assertTrue(send(STOP, ""))
		assertNull(t.view())
		// Rerouting, then the route is back: nothing to show until its data
		assertTrue(send(STATUS, "0803"))
		assertFalse(send(STATUS, "0803"))
		assertTrue(send(STATUS, "0801"))
		assertNull(t.view())
	}

	@Test
	fun emptyStepsClearTheTurn() {
		send(STATE, MODERN_STATE)
		send(POSITION, POSITION_FULL)
		assertTrue(send(STATE, ""))
		assertNull(g.turn)
		assertNotNull(g.progress)
	}

	/** Unknown fields and maneuver numbers keep the known data; the next update is processed as usual. */
	@Test
	fun unknownFieldsAndManeuvers() {
		assertTrue(send(STATE, MODERN_STATE_UNKNOWN))
		assertEquals(12345, g.turn!!.maneuver)
		assertEquals(2, g.turn!!.exit)
		assertTrue(send(STATE, MODERN_STATE))
		assertEquals(NavigationType.ROUNDABOUT_ENTER_AND_EXIT_CCW_VALUE, g.turn!!.maneuver)
	}

	@Test
	fun malformedLeavesTheState() {
		send(TURN, LEGACY_TURN)
		assertThrows(InvalidProtocolBufferException::class.java) { send(STATE, "ffffff") }
		assertTrue(g.turn is Turn.Legacy)
		assertTrue(send(POSITION, POSITION_FULL))
	}

	@Test
	fun otherIdsIgnored() {
		assertFalse(send(START, ""))
		assertFalse(send(ENERGY, "0801"))
		assertNull(t.view())
	}
}

class NavReceiverTest {
	private val tasks = ArrayDeque<Runnable>()
	private val logs = ArrayList<String>()

	// Runs when a line is logged, in the middle of the worker's round
	private var onLog: (String) -> Unit = {}
	private var changes = 0
	private val r =
		NavReceiver(
			{
				logs.add(it)
				onLog(it)
			},
			Executor { tasks.add(it) },
			{ changes++ }
		)

	private fun offer(id: Int, body: String) = r.offer(id, hex(body))

	private fun work() {
		while (tasks.isNotEmpty()) tasks.poll()!!.run()
	}

	@Test
	fun publishesOnTheWorker() {
		offer(TURN, LEGACY_TURN)
		assertNull(r.guidance)
		work()
		assertEquals(NavigationType.TURN_NORMAL_LEFT_VALUE, r.guidance!!.turn!!.maneuver)
		// No change, no task
		offer(TURN, LEGACY_TURN)
		work()
		assertEquals(1, logs.count { it.startsWith("nav: rerouting=") })
		assertEquals(1, changes)
	}

	/** A reset drops what is pending and what was published at once. */
	@Test
	fun reset() {
		offer(TURN, LEGACY_TURN)
		work()
		offer(DISTANCE, LEGACY_DISTANCE)
		r.offer(STOP, null)
		assertNull(r.guidance)
		assertEquals(2, changes)
		work()
		assertNull(r.guidance)
	}

	/** Behind by more than the bound: the backlog goes, the message that found it full is kept. */
	@Test
	fun overflowKeepsTheTriggeringMessage() {
		offer(TURN, LEGACY_TURN)
		work()
		repeat(NavReceiver.MAX_PENDING) { offer(DISTANCE, LEGACY_DISTANCE) }
		offer(STATE, MODERN_STATE)
		assertNull(r.guidance)
		work()
		val g = r.guidance!!
		assertTrue(g.turn is Turn.Modern)
		assertNull(g.progress)
		assertTrue(logs.any { it.startsWith("nav: behind") })
	}

	@Test
	fun overflowByBytes() {
		val big = ByteArray(NavReceiver.MAX_PENDING_BYTES / 2)
		r.offer(ENERGY, big)
		r.offer(ENERGY, big)
		work()
		r.offer(ENERGY, big)
		r.offer(ENERGY, big)
		r.offer(ENERGY, byteArrayOf(1))
		// Logged by the worker, not by the session thread
		assertFalse(logs.any { it.startsWith("nav: behind") })
		work()
		assertTrue(logs.any { it.startsWith("nav: behind") })
	}

	/** After a reset the route starts over: the newer API's turn no longer shadows the deprecated one. */
	@Test
	fun newGenerationStartsOver() {
		offer(STATE, MODERN_STATE)
		work()
		r.offer(STOP, null)
		offer(TURN, LEGACY_TURN)
		work()
		assertTrue(r.guidance!!.turn is Turn.Legacy)
	}

	@Test
	fun closed() {
		offer(TURN, LEGACY_TURN)
		work()
		offer(DISTANCE, LEGACY_DISTANCE)
		r.close()
		assertEquals(2, changes)
		work()
		assertNull(r.guidance)
		offer(TURN, LEGACY_TURN)
		work()
		assertNull(r.guidance)
		assertTrue(tasks.isEmpty())
	}

	/** A reset landing while the worker holds a message of the previous generation: that message is not published. */
	@Test
	fun noStalePublication() {
		offer(TURN, LEGACY_TURN)
		work()
		r.offer(STOP, null)
		offer(DISTANCE, LEGACY_DISTANCE)
		// The worker takes the distance, then logs the reset; another reset comes in meanwhile
		onLog = { if (it == "nav: none") r.offer(STOP, null) }
		work()
		assertNull(r.guidance)
		assertFalse(logs.any { it.startsWith("nav: rerouting=") && "meters=1234" in it })
	}

	/** A failure on the session thread closes the receiver: nothing stays published, nothing more is taken. */
	@Test
	fun failedDelivery() {
		var reject = false
		val failing =
			NavReceiver(
				{},
				Executor {
					if (reject) throw RejectedExecutionException()
					tasks.add(it)
				}
			)
		assertNull(failing.deliver(TURN, hex(LEGACY_TURN)))
		work()
		assertNotNull(failing.guidance)
		reject = true
		assertTrue(failing.deliver(DISTANCE, hex(LEGACY_DISTANCE)) is RejectedExecutionException)
		assertNull(failing.guidance)
		// Closed: nothing taken, nothing failing
		assertNull(failing.deliver(DISTANCE, hex(LEGACY_DISTANCE)))
		assertTrue(tasks.isEmpty())
	}

	/** A malformed message is reported once per id, without its content, and processing goes on. */
	@Test
	fun malformed() {
		offer(STATE, "ffffff")
		offer(STATE, "ffffff")
		offer(TURN, LEGACY_TURN)
		work()
		assertEquals(listOf("nav: message 0x8006 not parsed: InvalidProtocolBufferException"), logs.filter { "parsed" in it })
		assertNotNull(r.guidance)
	}
}
