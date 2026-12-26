package me.aap.aaproxy

import me.aap.aaproxy.CarBootstrap.Companion.decode
import me.aap.aaproxy.CarBootstrap.Companion.encode
import me.aap.aaproxy.CarBootstrap.Companion.long
import me.aap.aaproxy.CarBootstrap.Companion.str
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class CarBootstrapTest {
	private fun bytes(vararg b: Int) = ByteArray(b.size) { b[it].toByte() }

	@Test
	fun wireFormat() {
		assertArrayEquals(bytes(0x08, 0x00), encode(listOf(1 to 0L)))
		assertArrayEquals(bytes(0x08, 0x7f), encode(listOf(1 to 127L)))
		assertArrayEquals(bytes(0x08, 0x80, 0x01), encode(listOf(1 to 128L)))
		assertArrayEquals(bytes(0x12, 0x02, 0x68, 0x69), encode(listOf(2 to "hi")))
		// Field numbers above 15 take a two-byte tag
		assertArrayEquals(bytes(0x80, 0x01, 0x05), encode(listOf(16 to 5L)))
		assertArrayEquals(bytes(), encode(emptyList()))
	}

	@Test
	fun varintRoundTrip() = listOf(0L, 1L, 127L, 128L, 16_383L, 16_384L, 1L shl 32, Long.MAX_VALUE, Long.MIN_VALUE, -1L)
		.forEach { assertEquals(mapOf(1 to it), decode(encode(listOf(1 to it)))) }

	@Test
	fun multipleFieldsRoundTrip() {
		val data = ByteArray(300) { it.toByte() }
		val m = decode(encode(listOf(1 to "Wi-Fi ключ", 2 to 5277L, 3 to data, 4 to "", 100 to 8L)))
		assertEquals(setOf(1, 2, 3, 4, 100), m.keys)
		assertEquals("Wi-Fi ключ", m.str(1))
		assertEquals(5277L, m.long(2))
		assertArrayEquals(data, m[3] as ByteArray)
		assertEquals("", m.str(4))
		assertEquals(8L, m.long(100))
	}

	@Test
	fun accessorsRejectMissingFieldsAndOtherTypes() {
		val m = decode(encode(listOf(1 to "text", 2 to 1L)))
		assertNull(m.long(1))
		assertNull(m.str(2))
		assertNull(m.long(3))
		assertNull(m.str(3))
	}

	@Test
	fun lastValueWins() {
		assertEquals(mapOf(1 to 2L), decode(encode(listOf(1 to 1L, 1 to 2L))))
		assertEquals("b", decode(encode(listOf(1 to "a", 1 to "b"))).str(1))
	}

	@Test
	fun fixedWidthFieldsAreSkipped() {
		val next = encode(listOf(2 to 7L))
		assertEquals(mapOf(2 to 7L), decode(bytes(0x09, 1, 2, 3, 4, 5, 6, 7, 8) + next))
		assertEquals(mapOf(2 to 7L), decode(bytes(0x0d, 1, 2, 3, 4) + next))
	}

	@Test
	fun malformedTailKeepsEarlierFields() {
		val head = encode(listOf(2 to 7L))
		mapOf(
			"truncated tag" to bytes(0x80),
			"truncated varint" to bytes(0x08, 0x80),
			"varint over 64 bits" to bytes(0x08) + ByteArray(10) { 0x80.toByte() } + bytes(0x01),
			"missing length" to bytes(0x0a),
			"length past the end" to bytes(0x0a, 0x05, 0x61),
			"negative length" to bytes(0x0a) + ByteArray(9) { 0xff.toByte() } + bytes(0x01),
			"truncated fixed64" to bytes(0x09, 1),
			"truncated fixed32" to bytes(0x0d, 1),
			// The valid field after it is not reached
			"unknown wire type" to bytes(0x0b) + encode(listOf(3 to 1L))
		).forEach { (name, tail) -> assertEquals(name, mapOf(2 to 7L), decode(head + tail)) }
	}

	@Test
	fun emptyInput() = assertEquals(emptyMap<Int, Any>(), decode(bytes()))
}
