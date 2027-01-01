package me.aap.aaproxy

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class CarLinksTest {
	private val links = CarLinks()
	private val all = setOf(A, B, C)

	@Test
	fun pinnedCarIsReadyOnceItsLinkSettled() {
		links.appeared(A, 1_000)
		links.appeared(B, 0)
		links.begin(A, 1_000)
		assertFalse(links.ready(A, 999 + SETTLE_MS))
		assertTrue(links.ready(A, 1_000 + SETTLE_MS))
		assertFalse(links.ready(B, LATER))
		links.disappeared(A, 5_000)
		assertFalse(links.ready(A, LATER))
	}

	@Test
	fun searchWaitsAfterBeginAndDisappearance() {
		links.begin(null, 1_000)
		assertFalse(links.ready(A, 999 + SETTLE_MS))
		assertTrue(links.ready(A, 1_000 + SETTLE_MS))
		links.disappeared(B, 5_000)
		assertFalse(links.ready(A, 4_999 + SETTLE_MS))
		assertTrue(links.ready(A, 5_000 + SETTLE_MS))
	}

	@Test
	fun onlyClaimSelectsTheCar() {
		links.begin(null, 0)
		links.appeared(A, 1_000)
		assertNull(links.car.value)
		assertTrue(links.ready(B, LATER))
		links.claim(B, 2_000)
		links.claim(A, 3_000)
		assertEquals(B, links.car.value)
		assertFalse(links.ready(A, LATER))
	}

	@Test
	fun carGoneDuringSearchDoesNotWait() {
		links.begin(null, 0)
		links.appeared(B, 1_000)
		links.disappeared(B, 2_000)
		links.claim(A, 6_000)
		links.end()
		assertNull(links.waiting(all))
	}

	@Test
	fun carAppearedDuringSessionWaits() {
		startA()
		links.appeared(B, 1_000)
		links.end()
		assertEquals(B, links.waiting(all))
	}

	@Test
	fun carGoneDuringSessionDoesNotWait() {
		startA()
		links.appeared(B, 1_000)
		links.disappeared(B, 2_000)
		links.end()
		assertNull(links.waiting(all))
	}

	@Test
	fun waitingCarOutlivesTheSessionCar() {
		startA()
		links.appeared(B, 1_000)
		links.disappeared(A, 2_000)
		links.end()
		assertEquals(B, links.waiting(all))
	}

	@Test
	fun claimAfterClearLeavesNothing() {
		links.begin(null, 0)
		links.appeared(B, 1_000)
		links.clear()
		links.claim(A, 2_000)
		links.end()
		assertNull(links.waiting(all))
	}

	@Test
	fun abandonContinuesTheSearch() {
		links.begin(null, 0)
		links.appeared(A, 1_000)
		links.disappeared(A, 2_000)
		links.claim(A, 2_100)
		links.abandon(10_000)
		assertNull(links.car.value)
		assertFalse(links.gone)
		assertFalse(links.ready(B, 9_999 + SETTLE_MS))
		assertTrue(links.ready(B, 10_000 + SETTLE_MS))
		links.claim(B, 14_000)
		links.end()
		assertNull(links.waiting(all))
	}

	@Test
	fun abandonWithoutClaimChangesNothing() {
		links.begin(null, 0)
		links.appeared(B, 1_000)
		links.abandon(10_000)
		assertTrue(links.ready(A, SETTLE_MS))
		assertTrue(links.ready(B, 1_000 + SETTLE_MS))
		assertEquals(B, links.waiting(all))
	}

	@Test
	fun goneOnlyForASessionCarWithoutLink() {
		assertFalse(links.gone)
		links.begin(null, 0)
		links.appeared(A, 1_000)
		links.disappeared(A, 2_000)
		assertFalse(links.gone)
		links.claim(A, 6_000)
		assertFalse(links.gone)
		links.disappeared(B, 7_000)
		assertFalse(links.gone)
		links.disappeared(A, 8_000)
		assertTrue(links.gone)
		links.appeared(A, 9_000)
		assertFalse(links.gone)
	}

	@Test
	fun uncheckedCarIsForgotten() {
		startA()
		links.appeared(B, 1_000)
		links.appeared(C, 2_000)
		links.end()
		assertEquals(C, links.waiting(setOf(A, C)))
		assertEquals(C, links.waiting(all))
	}

	@Test
	fun appearanceAfterEndWaits() {
		startA()
		links.end()
		links.appeared(A, 1_000)
		assertEquals(A, links.waiting(all))
	}

	@Test
	fun refusedCarDoesNotWait() {
		links.begin(null, 0)
		links.appeared(A, 4_000)
		links.refused(A)
		assertFalse(links.ready(A, 3_999 + SETTLE_MS))
		assertTrue(links.ready(A, 4_000 + SETTLE_MS))
		links.end()
		assertNull(links.waiting(all))
	}

	@Test
	fun carAppearedAfterItsProbeWaits() {
		links.begin(null, 0)
		links.refused(B)
		links.appeared(B, 10_000)
		links.end()
		assertEquals(B, links.waiting(all))
	}

	@Test
	fun untriedCarWaitsAfterFailedSearch() {
		links.begin(null, 0)
		links.appeared(A, 1_000)
		links.appeared(B, 2_000)
		links.refused(A)
		links.end()
		assertEquals(B, links.waiting(all))
	}

	@Test
	fun refusalKeepsThePinnedCar() {
		startA()
		links.refused(A)
		assertFalse(links.gone)
		assertTrue(links.ready(A, SETTLE_MS))
	}

	private fun startA() {
		links.appeared(A, 0)
		links.begin(A, 0)
	}

	private companion object {
		const val A = "AA:AA:AA:AA:AA:AA"
		const val B = "BB:BB:BB:BB:BB:BB"
		const val C = "CC:CC:CC:CC:CC:CC"
		const val LATER = 1_000_000L
	}
}
