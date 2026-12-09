package me.aap.aaproxy

import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.MacAddress
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiManager
import android.net.wifi.WifiNetworkSpecifier
import android.os.SystemClock
import android.provider.Settings
import android.system.ErrnoException
import android.system.OsConstants
import android.util.Log
import java.io.Closeable
import java.io.IOException
import java.net.InetSocketAddress
import java.net.Socket
import java.net.SocketException
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

class CarWifi(
    private val ctx: Context,
) : Closeable {
    private val cm = ctx.getSystemService(ConnectivityManager::class.java)
    private val wm = ctx.getSystemService(WifiManager::class.java)
    private val wifiLock =
        wm.createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "$TAG:wifi").apply {
            setReferenceCounted(false)
        }
    private val lock = Any()
    private val ready = CountDownLatch(1)
    private val closed = CountDownLatch(1)

    @Volatile private var network: Network? = null
    private var info: CarWifiInfo? = null

    private val callback =
        object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(n: Network) {
                Diag.log { "Car Wi-Fi available: $n" }
                network = n
                ready.countDown()
            }

            override fun onUnavailable() = ready.countDown()

            override fun onLost(n: Network) {
                if (n == network) network = null
                Log.w(TAG, "Car Wi-Fi lost")
            }
        }

    fun connect(
        info: CarWifiInfo,
        timeoutMs: Int = 60_000,
    ): Network {
        this.info = info
        Diag.log { "Car Wi-Fi bssid=**:**:**:**:${info.bssid.takeLast(5)} security=${info.securityMode} key=${info.key.length} chars" }
        val spec =
            WifiNetworkSpecifier
                .Builder()
                .setSsid(info.ssid)
                .apply {
                    try {
                        MacAddress.fromString(info.bssid).takeIf { it.toString() != "00:00:00:00:00:00" }?.let(::setBssid)
                    } catch (_: IllegalArgumentException) {
                    }
                    when {
                        info.securityMode == 1 || info.key.isEmpty() -> {}

                        info.securityMode in WPA_MODES -> {
                            setWpa2Passphrase(info.key)
                        }

                        else -> {
                            throw IOException("unsupported Wi-Fi security mode ${info.securityMode}")
                        }
                    }
                }.build()
        val request =
            NetworkRequest
                .Builder()
                .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
                .removeCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
                .setNetworkSpecifier(spec)
                .build()
        // Apps can't toggle Wi-Fi since Q; ask the user and wait: a request made while Wi-Fi is off fails at once
        // (Android 17: onUnavailable in ~40 ms), which cost a cold start a whole attempt.
        if (!wm.isWifiEnabled) {
            Diag.log { "Wi-Fi off, opening Wi-Fi panel" }
            ctx.startActivity(Intent(Settings.Panel.ACTION_WIFI).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
            val deadline = SystemClock.elapsedRealtime() + timeoutMs
            while (!wm.isWifiEnabled) {
                val left = deadline - SystemClock.elapsedRealtime()
                if (left <= 0) throw IOException("Wi-Fi is off")
                if (closed.await(minOf(250L, left), TimeUnit.MILLISECONDS)) throw IOException("car Wi-Fi closed")
            }
            Diag.log { "Wi-Fi on" }
        }
        synchronized(lock) {
            if (closed.count == 0L) throw IOException("car Wi-Fi closed")
            wifiLock.acquire()
            cm.requestNetwork(request, callback, timeoutMs)
        }
        if (!ready.await(timeoutMs + 5000L, TimeUnit.MILLISECONDS)) throw IOException("car Wi-Fi timeout")
        if (closed.count == 0L) throw IOException("car Wi-Fi closed")
        return network ?: throw IOException("car Wi-Fi unavailable")
    }

    /** The live network if joined with [info]; call on the connect() thread. */
    fun joined(info: CarWifiInfo): Network? = network?.takeIf { this.info == info }

    fun connectTcp(
        network: Network,
        ip: String,
        port: Int,
        timeoutMs: Long = 30_000,
    ): Socket {
        val deadline = SystemClock.elapsedRealtime() + timeoutMs
        while (true) {
            val s =
                try {
                    network.socketFactory.createSocket()
                } catch (e: SocketException) {
                    // Non-bypassable VPN forbids binding to other networks
                    if ((e.cause as? ErrnoException)?.errno != OsConstants.EPERM) throw e
                    throw IOException("VPN blocks car Wi-Fi: exclude this app in VPN settings", e)
                }
            try {
                s.tcpNoDelay = true
                // DSCP AF41 -> WMM AC_VI (Video) so car traffic beats best-effort while keeping A-MPDU
                s.trafficClass = TOS_AF41
                s.connect(InetSocketAddress(ip, port), minOf(5000, timeoutMs).toInt())
                return s
            } catch (e: IOException) {
                s.close()
                if (SystemClock.elapsedRealtime() + 500 >= deadline || closed.await(500, TimeUnit.MILLISECONDS)) throw e
                Diag.log { "HU TCP connect failed, retrying: $e" }
            }
        }
    }

    override fun close() {
        synchronized(lock) {
            if (closed.count == 0L) return
            closed.countDown()
            if (wifiLock.isHeld) wifiLock.release()
            try {
                cm.unregisterNetworkCallback(callback)
            } catch (_: IllegalArgumentException) {
            }
        }
        ready.countDown()
    }

    private companion object {
        const val TOS_AF41 = 0x88
        val WPA_MODES = intArrayOf(0, 4, 8, 12)
    }
}
