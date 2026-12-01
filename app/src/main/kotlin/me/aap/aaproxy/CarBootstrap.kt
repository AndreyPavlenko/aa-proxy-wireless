package me.aap.aaproxy

import android.Manifest
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothSocket
import android.net.InetAddresses
import android.os.SystemClock
import android.util.Log
import androidx.annotation.RequiresPermission
import java.io.ByteArrayOutputStream
import java.io.Closeable
import java.io.DataInputStream
import java.io.IOException
import java.io.OutputStream
import java.net.Inet4Address
import java.nio.ByteBuffer
import java.util.UUID
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

internal const val TAG = "AaProxy"

// Holds the Wi-Fi key: never log an instance
data class CarWifiInfo(
    val ssid: String,
    val key: String,
    val bssid: String,
    val securityMode: Int,
)

class CarEndpoint(
    val ip: String,
    val port: Int,
    val wifi: CarWifiInfo,
)

// ready: the car's link is settled; no RFCOMM (paging, L2CAP) is attempted before that
class CarBootstrap(
    private val device: BluetoothDevice,
    private val ready: () -> Boolean,
) : Closeable {
    private class Frame(
        val id: Int,
        val data: ByteArray,
    )

    private val queue = LinkedBlockingQueue<Frame>()
    private val lock = Any()

    @Volatile private var socket: BluetoothSocket? = null

    @Volatile private var out: OutputStream? = null
    private val closed = CountDownLatch(1)

    @Volatile private var done = false

    @RequiresPermission(Manifest.permission.BLUETOOTH_CONNECT)
    fun start(): CarEndpoint {
        val s = connect()
        val input = DataInputStream(s.inputStream)
        out = s.outputStream
        thread(isDaemon = true, name = "CarBootstrapReader") { read(input) }
        return endpoint()
    }

    // The car re-sent WifiStartRequest after start(): it wants a new session on this link
    val restartRequested get() = queue.peek()?.id == START_REQ

    /** Handshake on the open link; after a restart request it answers the queued WifiStartRequest at once. */
    fun endpoint(): CarEndpoint {
        done = false
        try {
            return bootstrap()
        } finally {
            done = true
        }
    }

    fun sendConnectStatus() = send(CONNECT_STATUS, encode(listOf(1 to 0L)))

    override fun close() {
        closed.countDown()
        try {
            socket?.close()
        } catch (e: IOException) {
            Diag.log { "RFCOMM close failed: $e" }
        }
    }

    @RequiresPermission(Manifest.permission.BLUETOOTH_CONNECT)
    private fun connect(): BluetoothSocket {
        val deadline = SystemClock.elapsedRealtime() + CONNECT_WINDOW_MS
        var err: IOException? = null
        while (SystemClock.elapsedRealtime() < deadline) {
            if (ready()) {
                val s = device.createRfcommSocketToServiceRecord(AAW_UUID)
                socket = s
                // close() may have run before the assignment
                if (closed.count == 0L) {
                    s.close()
                    break
                }
                try {
                    Diag.log { "RFCOMM connecting" }
                    s.connect()
                    Diag.log { "RFCOMM connected" }
                    return s
                } catch (e: IOException) {
                    Diag.log { "RFCOMM connect failed: $e" }
                    s.close()
                    err = e
                }
            }
            if (closed.await(RETRY_POLL_MS, TimeUnit.MILLISECONDS)) break
        }
        throw err ?: IOException("car link not ready within ${CONNECT_WINDOW_MS}ms")
    }

    private fun read(input: DataInputStream) {
        try {
            while (true) {
                val len = input.readUnsignedShort()
                val id = input.readUnsignedShort()
                val data = ByteArray(len).also(input::readFully)
                // WifiInfoResponse payload carries the car's Wi-Fi key
                if (id != PING_REQ &&
                    id != PING_RSP
                ) {
                    Diag.log { "RFCOMM rx $id: ${if (id == WIFI_INFO_RSP) "$len bytes" else data.toHexString()}" }
                }
                when {
                    id == PING_REQ -> {
                        send(PING_RSP, data)
                    }

                    id == PING_RSP -> {}

                    // Unanswered, the car re-sends it only after 25 s
                    done && id != START_REQ -> {
                        Diag.log { "Dropping car frame $id" }
                    }

                    else -> {
                        queue.put(Frame(id, data))
                    }
                }
            }
        } catch (e: IOException) {
            Diag.log { "RFCOMM reader stopped: $e" }
            queue.put(EOF)
        }
    }

    private fun send(
        id: Int,
        data: ByteArray = ByteArray(0),
    ) {
        if (id != PING_RSP) Diag.log { "RFCOMM tx $id: ${data.toHexString()}" }
        val frame =
            ByteBuffer
                .allocate(4 + data.size)
                .putShort(data.size.toShort())
                .putShort(id.toShort())
                .put(data)
                .array()
        synchronized(lock) {
            val o = out ?: throw IOException("RFCOMM not connected")
            o.write(frame)
            o.flush()
        }
    }

    private fun bootstrap(): CarEndpoint {
        // The car sent WifiStartRequest ~15 s after our VersionResponse (gearhead: 0.5 s); 20 s was too tight
        val deadline = SystemClock.elapsedRealtime() + 60_000

        fun left() = deadline - SystemClock.elapsedRealtime()

        fun poll(ms: Long) =
            queue.poll(ms.coerceAtLeast(0), TimeUnit.MILLISECONDS)?.also {
                if (it === EOF) throw IOException("car closed RFCOMM")
            }

        fun timeout() = IOException("car bootstrap timeout")

        fun startRequest(): Pair<String, Int> {
            var projection: Pair<String, Int>? = null
            var n = 0
            while (true) {
                val f =
                    poll(if (projection == null) left() else minOf(3000, left()))
                        ?: return projection ?: throw timeout()
                if (++n > 32) throw IOException("too many car frames before WifiStartRequest")
                val m = decode(f.data)
                when (f.id) {
                    VERSION_REQ -> {
                        Log.i(TAG, "Car VersionRequest ${m[1]}.${m[2]}")
                        // Car HU reboots without serial (3) and device info (6); stable per-car ids like gearhead's
                        val id = { tag: String -> UUID.nameUUIDFromBytes("${device.address}/$tag".encodeToByteArray()).toString() }
                        val devId = id("device")
                        send(
                            VERSION_RSP,
                            encode(
                                listOfNotNull(
                                    m.long(1)?.let { 1 to it },
                                    m.long(2)?.let { 2 to it },
                                    3 to devId.take(8),
                                    4 to 0L,
                                    6 to encode(listOf(1 to devId, 2 to id("lifetime"))),
                                ),
                            ),
                        )
                        projection = (m[5] as? ByteArray)?.let(::projection) ?: projection
                    }

                    START_REQ -> {
                        val ip = m.str(1)
                        val port = m.long(2)
                        if (ip.isNullOrEmpty() || port == null || port !in 1..65535) throw IOException("invalid WifiStartRequest $ip:$port")
                        return ip to port.toInt()
                    }

                    else -> {
                        Diag.log { "Ignoring car frame ${f.id}" }
                    }
                }
            }
        }

        val (ip, port) = startRequest()
        Log.i(TAG, "Car endpoint $ip:$port")

        send(WIFI_INFO_REQ)
        send(START_RSP, encode(listOf(3 to 0L)))
        repeat(8) {
            val f = poll(left()) ?: throw timeout()
            if (f.id == WIFI_INFO_RSP) {
                val m = decode(f.data)
                return CarEndpoint(
                    ip,
                    port,
                    CarWifiInfo(m.str(1).orEmpty(), m.str(2).orEmpty(), m.str(3).orEmpty(), m.long(4)?.toInt() ?: 0),
                )
            }
            Diag.log { "Ignoring car frame ${f.id}" }
        }
        throw IOException("no WifiInfoResponse from car")
    }

    private fun projection(data: ByteArray): Pair<String, Int>? {
        val m = decode(data)
        val ip = m.str(1)?.takeIf { InetAddresses.isNumericAddress(it) && InetAddresses.parseNumericAddress(it) is Inet4Address }
        val port = m.long(2)?.takeIf { it in 1..65535 }?.toInt()
        return if (ip != null && port != null) ip to port else null
    }

    private companion object {
        val AAW_UUID: UUID = UUID.fromString("4de17a00-52cb-11e6-bdf4-0800200c9a66")

        // Covers the HU's cold-start link flapping and boot
        const val CONNECT_WINDOW_MS = 120_000L
        const val RETRY_POLL_MS = 1_500L
        val EOF = Frame(-1, ByteArray(0))
        const val START_REQ = 1
        const val WIFI_INFO_REQ = 2
        const val WIFI_INFO_RSP = 3
        const val VERSION_REQ = 4
        const val VERSION_RSP = 5
        const val CONNECT_STATUS = 6
        const val START_RSP = 7
        const val PING_REQ = 8
        const val PING_RSP = 9

        /** Decodes top-level protobuf fields: varint as Long, length-delimited as ByteArray; last value wins. */
        fun decode(b: ByteArray): Map<Int, Any> {
            val m = HashMap<Int, Any>()
            var i = 0

            fun varint(): Long? {
                var v = 0L
                var shift = 0
                while (i < b.size && shift < 64) {
                    val x = b[i++].toInt()
                    v = v or ((x and 0x7f).toLong() shl shift)
                    if (x and 0x80 == 0) return v
                    shift += 7
                }
                return null
            }
            while (i < b.size) {
                val key = varint() ?: break
                val f = (key ushr 3).toInt()
                when ((key and 7).toInt()) {
                    0 -> {
                        m[f] = varint() ?: break
                    }

                    1 -> {
                        i += 8
                    }

                    2 -> {
                        val n = varint() ?: break
                        if (n < 0 || n > b.size - i) break
                        m[f] = b.copyOfRange(i, i + n.toInt())
                        i += n.toInt()
                    }

                    5 -> {
                        i += 4
                    }

                    else -> {
                        break
                    }
                }
            }
            return m
        }

        fun Map<Int, Any>.long(f: Int) = this[f] as? Long

        fun Map<Int, Any>.str(f: Int) = (this[f] as? ByteArray)?.decodeToString()

        /** Encodes Long as varint, String/ByteArray as length-delimited. */
        fun encode(fields: List<Pair<Int, Any>>): ByteArray =
            ByteArrayOutputStream()
                .apply {
                    fun varint(v: Long) {
                        var x = v
                        while (x and 0x7fL.inv() != 0L) {
                            write(((x and 0x7f) or 0x80).toInt())
                            x = x ushr 7
                        }
                        write(x.toInt())
                    }
                    fields.forEach { (f, v) ->
                        if (v is Long) {
                            varint(f.toLong() shl 3)
                            varint(v)
                        } else {
                            val b = v as? ByteArray ?: (v as String).encodeToByteArray()
                            varint((f.toLong() shl 3) or 2)
                            varint(b.size.toLong())
                            write(b)
                        }
                    }
                }.toByteArray()
    }
}
