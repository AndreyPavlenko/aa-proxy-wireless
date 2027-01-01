package me.aap.aaproxy

import android.Manifest
import android.annotation.SuppressLint
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.bluetooth.BluetoothManager
import android.bluetooth.BluetoothProfile
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.Build.VERSION.SDK_INT
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.os.PowerManager
import android.os.Process
import android.os.SystemClock
import android.util.Log
import androidx.annotation.RequiresPermission
import java.io.Closeable
import java.io.IOException
import java.net.ConnectException
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow

class ProxyService : Service() {
	companion object {
		private const val ATTEMPTS = 3

		// A cold-start HU link flaps; defer stopping so a quick reconnect keeps the session's retry alive.
		private const val ABSENT_GRACE_MS = 8_000L

		// A session ending this fast on the phone side is usually a Gearhead :projection crash at startup
		private const val EARLY_DROP_MS = 5_000L

		// Refused connections, 1 s apart, before the server counts as not running: after a crash it is back in 1-2 s
		private const val HUS_RETRIES = 3
		private const val ACTION_ABSENT = "me.aap.aaproxy.ABSENT"

		// Serves the car that appeared during the previous session
		private const val ACTION_NEXT = "me.aap.aaproxy.NEXT"

		// Address of the car that appeared or disappeared
		private const val EXTRA_CAR = "car"

		// One session against a test head unit at host:port (EXTRA_TARGET), skipping Bluetooth and Wi-Fi
		private const val ACTION_TEST = "me.aap.aaproxy.TEST"
		private const val EXTRA_TARGET = "target"

		// 1 is the foreground notification; 2 is Updater.NOTIFICATION
		private const val HUS_NOTIFICATION = 3
		private val _status = MutableStateFlow("Stopped")
		private val _running = MutableStateFlow(false)
		private val _husDown = MutableStateFlow(false)
		val husDown: StateFlow<Boolean> = _husDown
		private var session: Thread? = null
		private val links = CarLinks()
		val car = links.car
		val status: StateFlow<String> = _status
		val running: StateFlow<Boolean> = _running

		// A used-up server accepts but never answers
		internal fun isStalePhoneError(err: String?): Boolean = err != null && (
			err.startsWith("phone: no data") || err.startsWith("phone: no answer") ||
				err == "phone disconnected during handshake" ||
				err.endsWith("phone sent no version response")
			)

		internal fun parseTestTarget(target: String): Pair<String, Int> {
			val host = target.substringBeforeLast(':', "").ifEmpty { "127.0.0.1" }
			val port = target.substringAfterLast(':').toIntOrNull() ?: throw IOException("test head unit must be host:port")
			return host to port
		}

		internal fun shouldRetryEarlyDrop(
			restartRequested: Boolean,
			hasEndpoint: Boolean,
			ranMs: Long,
			err: String?
		): Boolean = !restartRequested && hasEndpoint &&
			ranMs < EARLY_DROP_MS && (err == null || err.startsWith("phone:"))

		fun aaSettings() = Intent("com.google.android.projection.gearhead.SETTINGS")
			.setPackage("com.google.android.projection.gearhead")

		/** Starts with the car that appeared, or searches for an available one if null. */
		fun start(ctx: Context, mac: String? = null) {
			ctx.startForegroundService(Intent(ctx, ProxyService::class.java).putExtra(EXTRA_CAR, mac))
		}

		/** A test session, e.g. with the Desktop Head Unit reached through `adb reverse` (see README). */
		fun startTest(ctx: Context, target: String) {
			ctx.startForegroundService(
				Intent(ctx, ProxyService::class.java).setAction(ACTION_TEST).putExtra(EXTRA_TARGET, target)
			)
		}

		// Car went away: debounced stop (see ACTION_ABSENT in onStartCommand), not an immediate teardown.
		fun carAbsent(ctx: Context, mac: String) {
			ctx.startForegroundService(
				Intent(ctx, ProxyService::class.java).setAction(ACTION_ABSENT).putExtra(EXTRA_CAR, mac)
			)
		}

		fun stop(ctx: Context) {
			links.clear()
			ctx.stopService(Intent(ctx, ProxyService::class.java))
		}
	}

	// Main thread only: an instance runs one session, so nothing of one car's session reaches another's
	private var own: Thread? = null

	// Guarded by links
	private var ended = false

	// Session thread only: the bootstrap kept open across a car-requested restart
	private var boot: CarBootstrap? = null

	// Session thread only: the car Wi-Fi kept joined along with boot
	private var wifi: CarWifi? = null

	// Session thread only: endpoint of the active bootstrap, kept for one TCP-only retry after an early drop
	private var endpoint: CarEndpoint? = null

	// Session thread only: elapsedRealtime of the last attempt by car address
	private val tried = HashMap<String, Long>()

	// host:port of a test head unit for this instance's session; null for the car
	@Volatile private var test: String? = null

	@Volatile private var active = false
	private val stop = CountDownLatch(1)
	private val stopped get() = stop.count == 0L

	// Closeables of the current attempt; guarded by itself, also serializes against stop
	private val open = ArrayList<Closeable>()
	private val prefs by lazy { Prefs(this) }
	private val nm by lazy { getSystemService(NotificationManager::class.java) }
	private val handler = Handler(Looper.getMainLooper())
	private val stopSoon =
		Runnable {
			if (!active && (own == null || links.gone)) {
				Log.i(TAG, "Car absent; grace elapsed, stopping")
				stopSelf()
			}
		}

	override fun onBind(intent: Intent?) = null

	override fun onCreate() {
		super.onCreate()
		Diag.update(this)
		Overlay.app = application
		registerReceiver(
			Overlay.receiver,
			IntentFilter(Overlay.ACTION),
			Overlay.PERMISSION,
			null,
			RECEIVER_EXPORTED
		)
	}

	override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
		nm.createNotificationChannel(NotificationChannel("proxy", "Proxy", NotificationManager.IMPORTANCE_LOW))
		startForeground(1, notification(_status.value), ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
		val action = intent?.action
		// Resolved here, not when sent: the waiting car may have disappeared in between
		val mac = if (action == ACTION_NEXT) links.waiting(cars().keys) else intent?.getStringExtra(EXTRA_CAR)
		val now = SystemClock.elapsedRealtime()
		if (action == ACTION_ABSENT) mac?.let { links.disappeared(it, now) }
		if (action == ACTION_ABSENT || (action == ACTION_NEXT && mac == null)) {
			// Another car's absence does not concern the session; a test session has no car
			if (own == null || (mac != null && mac == links.car.value)) handler.postDelayed(stopSoon, ABSENT_GRACE_MS)
			return START_NOT_STICKY
		}
		if (action != ACTION_NEXT) mac?.let { links.appeared(it, now) }
		if (own == null) {
			handler.removeCallbacks(stopSoon)
			test = if (action == ACTION_TEST) intent.getStringExtra(EXTRA_TARGET) else null
			links.begin(mac, now)
			synchronized(ProxyService) {
				val prev = session
				_running.value = true
				// Sessions never overlap: wait for the previous instance's session to finish
				own =
					Thread({
						prev?.join()
						run()
					}, "aaproxy-session").also {
						session = it
						it.start()
					}
			}
		} else if (mac != null && mac == links.car.value) {
			handler.removeCallbacks(stopSoon)
		}
		return START_NOT_STICKY
	}

	override fun onDestroy() {
		handler.removeCallbacks(stopSoon)
		unregisterReceiver(Overlay.receiver)
		Overlay.hide()
		Overlay.broadcast(this, Intent(Overlay.ACTION_STOPPED))
		synchronized(open) { stop.countDown() }
		_husDown.value = false
		nm.cancel(HUS_NOTIFICATION)
		closeAll()
		super.onDestroy()
		end()
		// Nothing may be started without a checked car: the app has no association, a background start would throw
		if (links.waiting(cars().keys) != null) {
			startForegroundService(Intent(this, ProxyService::class.java).setAction(ACTION_NEXT))
		}
	}

	// The first caller uses up the session's car: an appearance recorded after that is left for onDestroy
	private fun end() = synchronized(links) {
		if (!ended) {
			ended = true
			links.end()
		}
	}

	private fun notification(text: String) = Notification
		.Builder(this, "proxy")
		.setSmallIcon(R.drawable.ic_notification)
		.setContentTitle("AA Proxy")
		.setContentText(text)
		.setOngoing(true)
		.setContentIntent(
			PendingIntent.getActivity(
				this,
				0,
				Intent(this, MainActivity::class.java),
				PendingIntent.FLAG_IMMUTABLE
			)
		).build()

	private fun status(s: String) {
		Log.i(TAG, "Status: $s")
		_status.value = s
		synchronized(open) { if (!stopped) nm.notify(1, notification(s)) }
	}

	// Session thread only: whether the "head unit server is not running" alert is shown
	// Android kills the idle server's process; without the alert the session waits silently until the car gives up
	// Only the user can start the server, so its settings are opened too; the notification remains if Android blocks that
	private fun husAlert(down: Boolean) {
		synchronized(open) {
			if (stopped || down == _husDown.value) return
			_husDown.value = down
			if (!down) return nm.cancel(HUS_NOTIFICATION)
		}
		nm.createNotificationChannel(
			NotificationChannel("hus", getString(R.string.hus_channel), NotificationManager.IMPORTANCE_HIGH)
		)
		val action = getString(R.string.hus_down_action)
		val n =
			Notification
				.Builder(this, "hus")
				.setSmallIcon(R.drawable.ic_notification)
				.setContentTitle(getString(R.string.hus_down))
				.setContentText(action)
				.setStyle(Notification.BigTextStyle().bigText(action))
				.setAutoCancel(true)
				.setContentIntent(
					PendingIntent.getActivity(this, 1, aaSettings(), PendingIntent.FLAG_IMMUTABLE)
				).build()
		synchronized(open) { if (!stopped) nm.notify(HUS_NOTIFICATION, n) }
		// Allowed from the background for an app with an associated companion device
		runCatching { startActivity(aaSettings().addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) }
			.onFailure { Log.w(TAG, "Android Auto settings not opened", it) }
	}

	private fun <T : Closeable> track(c: T): T {
		synchronized(open) { if (!stopped) return c.also(open::add) }
		release(c)
		throw IOException("Stopped")
	}

	private fun closeAll(vararg keep: Closeable?) = synchronized(open) {
		open.filter { c -> keep.none { it === c } }.also(open::removeAll)
	}.forEach(::release)

	// Native holds dups of the socket fds; only shutdown unblocks it
	private fun release(c: Closeable) {
		if (c is Socket) {
			runCatching { c.shutdownInput() }
			runCatching { c.shutdownOutput() }
		}
		runCatching { c.close() }
	}

	private fun run() {
		try {
			session()
		} catch (e: Throwable) {
			Log.e(TAG, "Session failed", e)
			status("Error: ${e.message}")
		} finally {
			end()
			if (stopped) _status.value = "Stopped" else stopSelf()
			synchronized(ProxyService) { if (session === Thread.currentThread()) _running.value = false }
		}
	}

	@SuppressLint("WakelockTimeout")
	private fun session() {
		val target = test
		if (target == null &&
			checkSelfPermission(Manifest.permission.BLUETOOTH_CONNECT) != PackageManager.PERMISSION_GRANTED
		) {
			return status("Error: Bluetooth permission denied")
		}
		if (SDK_INT >= 37 &&
			checkSelfPermission(Manifest.permission.ACCESS_LOCAL_NETWORK) != PackageManager.PERMISSION_GRANTED
		) {
			return status("Error: local network permission denied")
		}
		val certs = installCerts()
		val wake =
			getSystemService(PowerManager::class.java)
				.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "$TAG:session")
				.apply { setReferenceCounted(false) }
		wake.acquire()
		try {
			var attempt = 1
			var searching = target == null && links.car.value == null
			var next: Pair<Socket, Socket>? = null
			while (true) {
				val (phone, car) =
					next?.also { next = null } ?: try {
						(if (target != null) connectTest(target) else connect()).also { searching = false }
					} catch (e: IOException) {
						boot = null
						wifi = null
						endpoint = null
						closeAll()
						if (stopped) return
						Log.w(TAG, "Attempt $attempt failed", e)
						status("Error: ${e.message}")
						// Before abandon: after the last attempt the cars that wait are left for onDestroy
						if (attempt++ == ATTEMPTS) return
						if (searching) {
							synchronized(links) { if (!ended) links.abandon(SystemClock.elapsedRealtime()) }
							// Posted for the abandoned car; it would cut the grace of the next one
							handler.removeCallbacks(stopSoon)
						}
						if (stop.await(5, TimeUnit.SECONDS)) return
						continue
					}
				val started = SystemClock.elapsedRealtime()
				// Once for the whole session: the receiver, the flags and the core's logging agree
				val diag = Diag.on
				val nav = if (prefs.navShare) NavReceiver({ if (diag) Log.i(TAG, it) }, onChange = NavShare::changed) else null
				val err =
					try {
						active = true
						status("Running")
						handler.removeCallbacks(stopSoon)
						Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
						val phoneFd = ParcelFileDescriptor.fromSocket(phone).detachFd()
						val carFd =
							try {
								ParcelFileDescriptor.fromSocket(car).detachFd()
							} catch (e: Throwable) {
								ParcelFileDescriptor.adoptFd(phoneFd).close()
								throw e
							}
						val flags = prefs.flags or if (nav != null) Native.FLAG_NAV_HUD else 0
						Overlay.nav = nav
						Native.run(phoneFd, carFd, certs.path, prefs.dpi, flags, if (diag) 1 else 0)
					} finally {
						Overlay.nav = null
						nav?.close()
						// A grace elapsing between here and run()'s exit would replace the error status with "Stopped"
						handler.removeCallbacks(stopSoon)
						active = false
						closeAll(boot, wifi)
					}
				val ranMs = SystemClock.elapsedRealtime() - started
				val stale = isStalePhoneError(err)
				status(err?.let { "Error: $it" + if (stale) " (restart the head unit server)" else "" } ?: "Stopped")
				// The car ends sessions (reset, ByeBye) but may keep its Bluetooth link, so no presence event would restart it.
				// On power-off the link drops within 1 s; some dongles (AAWireless) also drop Bluetooth after bootstrap, so
				// the link is already gone when the session ends. Gearhead needs ~0.75 s to tear down: connecting to port 5277
				// earlier consumes the server's single session. No wait if already absent: stopSoon could fire in it and
				// replace the error status with "Stopped".
				if (stale || target != null || links.gone || stop.await(2, TimeUnit.SECONDS) || links.gone) return
				// After an early phone drop, retry TCP on the existing car Wi-Fi once before tearing down for RFCOMM
				val ep = endpoint
				// The null check here is for the smart cast
				if (ep != null && shouldRetryEarlyDrop(boot?.restartRequested == true, true, ranMs, err)) {
					endpoint = null
					val w = wifi
					val net = w?.joined(ep.wifi)
					if (w != null && net != null) {
						status("Reconnecting to head unit")
						next =
							try {
								val retryCar = track(w.connectTcp(net, ep.ip, ep.port, 3_000))
								headUnitServer() to retryCar
							} catch (e: IOException) {
								closeAll(boot, wifi)
								if (stopped) return
								Log.w(TAG, "Car TCP retry failed after ${ranMs}ms", e)
								null
							}
						if (next != null) {
							Log.i(TAG, "Reconnected car TCP after ${ranMs}ms")
							attempt = 1
							continue
						}
					}
				}
				// After the wait: WifiStartRequest may arrive shortly after the reset
				boot = boot?.takeIf { it.restartRequested }
				if (boot == null) {
					wifi = null
					endpoint = null
				}
				closeAll(boot, wifi)
				attempt = 1
			}
		} finally {
			if (wake.isHeld) wake.release()
		}
	}

	// Car first: it refused RFCOMM when bootstrap ran after the AA session started; the AA server tolerates idle
	@RequiresPermission(Manifest.permission.BLUETOOTH_CONNECT)
	private fun connect(): Pair<Socket, Socket> {
		val resume = boot != null
		// Before the car bootstrap, so the server can be started while it runs. Bind, not connect: an accepted
		// connection uses up the server's session; the bind fails only while the server listens on *:5277.
		if (!resume) {
			husAlert(
				runCatching { Socket().use { it.bind(InetSocketAddress(InetAddress.getLoopbackAddress(), 5277)) } }
					.isSuccess
			)
		}
		val bootstrap =
			boot ?: getSystemService(BluetoothManager::class.java).adapter.let { adapter ->
				track(
					CarBootstrap(
						next = {
							// Read every time: cars can be checked and unchecked during a search
							val cars = cars()
							val car = links.car.value
							// Never getRemoteDevice(): RFCOMM to an unbonded device can open a pairing dialog
							val found = adapter.bondedDevices.filter { it.address in cars && (car == null || it.address == car) }
							if (found.isEmpty()) throw IOException("no paired car selected or Bluetooth is off")
							val now = SystemClock.elapsedRealtime()
							found
								.filter { links.ready(it.address, now) }
								// Least recently tried; at first the last connected car
								.minByOrNull { tried[it.address] ?: if (it.address == prefs.carAddress) -1L else 0L }
								?.also { tried[it.address] = now }
						},
						refused = { synchronized(links) { if (!ended) links.refused(it.address) } },
						connected = {
							synchronized(links) {
								if (ended) throw IOException("Stopped")
								links.claim(it.address, SystemClock.elapsedRealtime())
							}
							// Unchecked while RFCOMM was connecting. After the claim: a later uncheck finds the session's car
							if (it.address !in cars()) throw IOException("the car is no longer selected")
							prefs.carAddress = it.address
							Diag.log {
								"Car bond=${it.bondState} hfp=${adapter.getProfileConnectionState(BluetoothProfile.HEADSET)} " +
									"a2dp=${adapter.getProfileConnectionState(BluetoothProfile.A2DP)}"
							}
						}
					)
				)
			}
		boot = bootstrap
		status(if (resume) "Car requested a new session" else "Connecting to car")
		val ep = if (resume) bootstrap.endpoint() else bootstrap.start()
		endpoint = ep
		val old = wifi
		val joined = old?.joined(ep.wifi)
		var car: Socket? = null
		if (joined != null) {
			Diag.log { "Reusing car Wi-Fi $joined" }
			bootstrap.sendConnectStatus()
			status("Connecting to head unit")
			try {
				car = old.connectTcp(joined, ep.ip, ep.port, 3_000)
			} catch (e: IOException) {
				Log.w(TAG, "Car Wi-Fi reuse failed", e)
			}
		}
		if (car == null) {
			if (old != null) Diag.log { "Rejoining car Wi-Fi" }
			closeAll(bootstrap)
			val new = track(CarWifi(this))
			wifi = new
			status("Joining ${ep.wifi.ssid}")
			val net = new.connect(ep.wifi)
			if (joined == null) bootstrap.sendConnectStatus()
			status("Connecting to head unit")
			car = new.connectTcp(net, ep.ip, ep.port)
		}
		track(car)
		// Last step: each accepted connection consumes the server's single session
		return headUnitServer() to car
	}

	/** A test head unit at host:port instead of the car: no Bluetooth, no car Wi-Fi. */
	private fun connectTest(target: String): Pair<Socket, Socket> {
		val (host, port) = parseTestTarget(target)
		status("Test: connecting to $host:$port")
		val car = track(Socket().apply { tcpNoDelay = true })
		car.connect(InetSocketAddress(host, port), 5_000)
		return headUnitServer() to car
	}

	/** Connects to Android Auto's head unit server, waiting for it; exactly once per session. */
	private fun headUnitServer(): Socket {
		status("Waiting for Android Auto head unit server")
		var refused = 0
		while (true) {
			try {
				return track(Socket(InetAddress.getLoopbackAddress(), 5277).apply { tcpNoDelay = true })
					.also { husAlert(false) }
			} catch (_: ConnectException) {
				if (++refused >= HUS_RETRIES) husAlert(true)
				if (stop.await(1, TimeUnit.SECONDS)) throw IOException("Stopped")
			}
		}
	}
}
