package me.aap.aaproxy

import java.io.IOException
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class CarWifiTest {
	private val loopback = InetAddress.getLoopbackAddress()
	private val ip = loopback.hostAddress!!
	private val closed = CountDownLatch(1)
	private val sockets = mutableListOf<Socket>()

	private fun nowMs() = TimeUnit.NANOSECONDS.toMillis(System.nanoTime())

	private fun newSocket() = Socket().also(sockets::add)

	// Bound but not listening: connections are refused, and nothing else can take the port
	private fun refusingPort() = Socket().apply { bind(InetSocketAddress(loopback, 0)) }

	@Test
	fun connectsAtOnce() {
		ServerSocket(0, 1, loopback).use { server ->
			CarWifi.connectTcpLoop(ip, server.localPort, 5_000, closed, ::nowMs, ::newSocket).use {
				assertTrue(it.isConnected)
				assertTrue(it.tcpNoDelay)
				assertEquals(server.localPort, it.port)
			}
		}
		assertEquals(1, sockets.size)
	}

	@Test
	fun retriesUntilServerListens() {
		val holder = refusingPort()
		val port = holder.localPort
		var server: ServerSocket? = null
		try {
			CarWifi.connectTcpLoop(ip, port, 10_000, closed, ::nowMs, {
				if (sockets.size == 1) {
					holder.close()
					server = ServerSocket(port, 1, loopback)
				}
				newSocket()
			}, 20L).use { assertTrue(it.isConnected) }
		} finally {
			holder.close()
			server?.close()
		}
		assertEquals(2, sockets.size)
		assertTrue(sockets[0].isClosed)
	}

	@Test
	fun closeAbortsRetryWait() {
		var calls = 0
		val started = nowMs()
		refusingPort().use { holder ->
			assertThrows(IOException::class.java) {
				CarWifi.connectTcpLoop(ip, holder.localPort, 120_000, closed, {
					// The second reading directly precedes the wait
					if (++calls == 2) {
						thread {
							Thread.sleep(50)
							closed.countDown()
						}
					}
					nowMs()
				}, ::newSocket, 30_000L)
			}
		}
		assertTrue(nowMs() - started < 15_000)
		assertEquals(1, sockets.size)
		assertTrue(sockets[0].isClosed)
	}

	@Test
	fun failsAtDeadline() {
		var now = 0L
		refusingPort().use { holder ->
			assertThrows(IOException::class.java) {
				CarWifi.connectTcpLoop(ip, holder.localPort, 1_000, closed, { now }, {
					now += 400
					newSocket()
				}, 20L)
			}
		}
		// Attempts at 400, 800 and 1200 ms: the last one is past the deadline
		assertEquals(3, sockets.size)
		assertTrue(sockets.all { it.isClosed })
	}
}
