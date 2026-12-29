package me.aap.aaproxy

import me.aap.aaproxy.proto.NavEvents.NavigationCurrentPosition
import me.aap.aaproxy.proto.NavEvents.NavigationDistance
import me.aap.aaproxy.proto.NavEvents.NavigationManeuver.NavigationType
import me.aap.aaproxy.proto.NavEvents.NavigationNextTurnDistanceEvent
import me.aap.aaproxy.proto.NavEvents.NavigationNextTurnEvent
import me.aap.aaproxy.proto.NavEvents.NavigationState
import me.aap.aaproxy.proto.NavEvents.NavigationStepDistance
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Test

class NavShareTest {
	private fun share(g: Guidance) = extras(g, 7) { v, unit -> "$v/$unit" }

	private fun legacy(meters: Int) =
		Progress.Legacy(NavigationNextTurnDistanceEvent.newBuilder().setDistanceMeters(meters).build())

	@Test
	fun everything() {
		val state = NavigationState.parseFrom(hex(MODERN_STATE))
		val position = NavigationCurrentPosition.parseFrom(hex(POSITION_FULL))
		val e =
			share(
				Guidance(
					false,
					Turn.Modern(state.getSteps(0), state.getSteps(1)),
					Progress.Modern(position.stepDistance),
					position.getDestinationDistances(0)
				)
			)
		// NORMAL_LEFT; STRAIGHT to take, SLIGHT_RIGHT
		assertArrayEquals(intArrayOf(1 shl 4, (1 shl 1) or (1 shl 17) or (1 shl 3)), e["lanes"] as IntArray)
		assertEquals(
			mapOf(
				"active" to true,
				"age" to 7L,
				"rerouting" to false,
				"maneuver" to NavigationType.ROUNDABOUT_ENTER_AND_EXIT_CCW_VALUE,
				"exit" to 2,
				"angle" to 90,
				"road" to "Bd. Test",
				"cue" to "Toward X",
				"then" to NavigationType.TURN_NORMAL_LEFT_VALUE,
				"meters" to 40,
				"seconds" to 16,
				"distance" to "40.0/1",
				"arrival" to "20:57",
				"arrival_seconds" to 838
			),
			e - "lanes"
		)
	}

	/** What is unknown is absent, not a zero or an empty string. */
	@Test
	fun unknown() {
		assertEquals(
			mapOf("active" to true, "age" to 7L, "rerouting" to true),
			share(Guidance(true, null, null, null))
		)
		val step = NavigationState.parseFrom(hex(MODERN_STATE)).getSteps(0)
		val empty =
			step
				.toBuilder()
				.setRoad(step.road.toBuilder().setName(""))
				.setCue(step.cue.toBuilder().setAlternateText(0, ""))
				.build()
		val e = share(Guidance(false, Turn.Modern(empty, null), null, null))
		assertEquals(emptySet<String>(), e.keys intersect setOf("road", "cue"))
	}

	/** Google Maps leaves out the meters when they are 0. */
	@Test
	fun atTheManeuver() {
		assertEquals(0, shown("0", 1)["meters"])
		assertEquals(null, shown("300", 1)["meters"])
	}

	/** The start of a route as Google Maps sends it with protocol 1.5. */
	@Test
	fun legacyZeros() {
		val turn =
			NavigationNextTurnEvent
				.newBuilder()
				.setRoad("Str. Test")
				.setEvent(NavigationNextTurnEvent.NextTurnEnum.DEPART_VALUE)
				.setTurnNumber(0)
				.setTurnAngle(0)
				.build()
		assertEquals(
			mapOf("active" to true, "age" to 7L, "rerouting" to false, "maneuver" to 1, "road" to "Str. Test"),
			share(Guidance(false, Turn.Legacy(turn), null, null))
		)
	}

	/** Google Maps often sends the same text as the road and the cue. */
	@Test
	fun sameCue() {
		val step = NavigationState.parseFrom(hex(MODERN_STATE)).getSteps(0)
		val road = step.road.toBuilder().setName("Toward X")
		val e = share(Guidance(false, Turn.Modern(step.toBuilder().setRoad(road).build(), null), null, null))
		assertEquals("Toward X", e["road"])
		assertEquals(null, e["cue"])
	}

	private fun shown(value: String, unit: Int) = share(
		Guidance(
			false,
			null,
			Progress.Modern(
				NavigationStepDistance
					.newBuilder()
					.setDistance(NavigationDistance.newBuilder().setDisplayValue(value).setDisplayUnits(unit))
					.build()
			),
			null
		)
	)

	/** As displayed, else from the meters. */
	@Test
	fun distance() {
		assertEquals("1.8/3", shown("1,8", 3)["distance"])
		assertEquals("1000.0/6", shown("1,000", 6)["distance"])
		assertEquals(null, shown("", 1)["distance"])
		assertEquals("999.0/1", share(Guidance(false, null, legacy(999), null))["distance"])
		assertEquals("1.8/3", share(Guidance(false, null, legacy(1800), null))["distance"])
	}
}
