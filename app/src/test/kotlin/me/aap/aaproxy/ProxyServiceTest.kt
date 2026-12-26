package me.aap.aaproxy

import java.io.IOException
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class ProxyServiceTest {
	@Test
	fun staleErrors() = listOf(
		"phone: no data for 15 s",
		"phone: no answer",
		"phone disconnected during handshake",
		"handshake: phone sent no version response"
	).forEach { assertTrue(it, ProxyService.isStalePhoneError(it)) }

	@Test
	fun otherErrorsAreNotStale() = listOf(
		null,
		"",
		"car: no data",
		"phone: broken pipe",
		"car: phone disconnected during handshake"
	).forEach { assertFalse("$it", ProxyService.isStalePhoneError(it)) }

	@Test
	fun validTestTargets() = mapOf(
		"192.168.1.10:5277" to ("192.168.1.10" to 5277),
		"localhost:5000" to ("localhost" to 5000),
		":5000" to ("127.0.0.1" to 5000),
		"5000" to ("127.0.0.1" to 5000)
	).forEach { (target, expected) -> assertEquals(target, expected, ProxyService.parseTestTarget(target)) }

	@Test
	fun invalidTestTargets() = listOf("", "localhost", "192.168.1.10", "localhost:", "localhost:port").forEach {
		val e = assertThrows(it, IOException::class.java) { ProxyService.parseTestTarget(it) }
		assertEquals("test head unit must be host:port", e.message)
	}

	@Test
	fun earlyDropRetry() {
		val errors = mapOf(null to true, "phone: broken pipe" to true, "car: broken pipe" to false)
		val times = mapOf(0L to true, 4_999L to true, 5_000L to false, 60_000L to false)
		listOf(false, true).forEach { restart ->
			listOf(false, true).forEach { endpoint ->
				times.forEach { (ranMs, early) ->
					errors.forEach { (err, retriable) ->
						assertEquals(
							"restart=$restart endpoint=$endpoint ranMs=$ranMs err=$err",
							!restart && endpoint && early && retriable,
							ProxyService.shouldRetryEarlyDrop(restart, endpoint, ranMs, err)
						)
					}
				}
			}
		}
	}
}
