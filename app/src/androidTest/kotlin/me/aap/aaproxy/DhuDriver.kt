package me.aap.aaproxy

import android.app.Activity
import android.app.Instrumentation
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.graphics.Bitmap
import android.graphics.Color
import android.os.Bundle
import java.io.ByteArrayOutputStream
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.selects.select
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONArray

/**
 * Commands of the host-driven DHU suite (tools/dhu_test), one per `am instrument` run.
 * Needs `--no-restart`: otherwise the app, and the session with it, is killed before and after each command.
 */
class DhuDriver : Instrumentation() {
	private lateinit var args: Bundle

	override fun onCreate(arguments: Bundle) {
		super.onCreate(arguments)
		args = arguments
		start()
	}

	// Runs on the instrumentation's own thread, not on the main one
	override fun onStart() {
		val out = Bundle()
		val code =
			try {
				when (val cmd = args.getString("cmd")) {
					"start" -> startTest()
					"stop" -> stop()
					"status" -> Unit
					"diag" -> diag(requireNotNull(args.getString("enable")) { "enable is missing" })
					"overlay" -> overlay()
					"watch" -> watch(out)
					else -> throw IllegalArgumentException("Unknown cmd: $cmd")
				}
				Activity.RESULT_OK
			} catch (e: Exception) {
				out.putString("error", e.toString())
				Activity.RESULT_CANCELED
			}
		out.putString("status", ProxyService.status.value)
		out.putBoolean("running", ProxyService.running.value)
		out.putBoolean("husDown", ProxyService.husDown.value)
		finish(code, out)
	}

	private fun int(key: String, def: Int) = args.getString(key)?.toInt() ?: def

	private fun long(key: String, def: Long) = args.getString(key)?.toLong() ?: def

	private fun startTest() {
		args.getString("diag")?.let(::diag)
		ProxyService.startTest(targetContext, args.getString("target") ?: "127.0.0.1:5000")
		// The service starts asynchronously
		runBlocking { withTimeoutOrNull(3_000) { ProxyService.running.first { it } } }
	}

	private fun stop() {
		ProxyService.stop(targetContext)
		runBlocking { withTimeoutOrNull(long("timeout_ms", 3_000)) { ProxyService.running.first { !it } } }
	}

	private fun diag(enable: String) {
		Prefs(targetContext).diag = enable.toBooleanStrict()
		Diag.update(targetContext)
	}

	/** x and y are percents of the free space: the overlay API takes fractions. */
	private fun overlay() {
		val png = ByteArrayOutputStream()
		Bitmap.createBitmap(int("w", 160), int("h", 60), Bitmap.Config.ARGB_8888).run {
			eraseColor(Color.argb(192, 255, 0, 0))
			compress(Bitmap.CompressFormat.PNG, 100, png)
			recycle()
		}
		targetContext.sendBroadcast(
			Intent(Overlay.ACTION)
				.setPackage(targetContext.packageName)
				.putExtra(Overlay.EXTRA_IMAGE, png.toByteArray())
				.putExtra(Overlay.EXTRA_X, int("x", 20) / 100f)
				.putExtra(Overlay.EXTRA_Y, int("y", 20) / 100f)
				.putExtra(Overlay.EXTRA_TIMEOUT, long("timeout", 3_000)),
			Overlay.PERMISSION
		)
	}

	/** Returns once the video has started (with stop_after_started_ms: the proxy has stopped) or the session failed. */
	private fun watch(out: Bundle) {
		val stopAfter = long("stop_after_started_ms", 0)
		val started = CompletableDeferred<Intent>()
		val stopped = CompletableDeferred<Unit>()
		val statuses = ArrayList<String>()
		val receiver =
			object : BroadcastReceiver() {
				override fun onReceive(ctx: Context, intent: Intent) {
					if (intent.action == Overlay.ACTION_STARTED) started.complete(intent) else stopped.complete(Unit)
				}
			}
		targetContext.registerReceiver(
			receiver,
			IntentFilter(Overlay.ACTION_STARTED).apply { addAction(Overlay.ACTION_STOPPED) },
			Overlay.PERMISSION,
			null,
			Context.RECEIVER_EXPORTED
		)
		try {
			runBlocking {
				// Without the current value: it may be the previous session's error
				val collector =
					launch(start = CoroutineStart.UNDISPATCHED) {
						ProxyService.status.drop(1).collect { statuses += it }
					}
				withTimeoutOrNull(long("timeout_ms", 15_000)) {
					args.getString("start_target")?.let { ProxyService.startTest(targetContext, it) }
					select {
						started.onAwait {}
						stopped.onAwait {}
					}
					if (!stopped.isCompleted && stopAfter > 0) {
						delay(stopAfter)
						ProxyService.stop(targetContext)
						stopped.await()
					}
					if (stopped.isCompleted) ProxyService.running.first { !it }
				}
				collector.cancel()
			}
		} finally {
			targetContext.unregisterReceiver(receiver)
		}
		out.putBoolean("started", started.isCompleted)
		out.putBoolean("stopped", stopped.isCompleted)
		if (started.isCompleted) {
			val geometry = runBlocking { started.await() }
			listOf(
				Overlay.EXTRA_WIDTH,
				Overlay.EXTRA_HEIGHT,
				Overlay.EXTRA_VIEW_X,
				Overlay.EXTRA_VIEW_Y,
				Overlay.EXTRA_VIEW_WIDTH,
				Overlay.EXTRA_VIEW_HEIGHT,
				Overlay.EXTRA_DPI
			).forEach { out.putInt(it, geometry.getIntExtra(it, 0)) }
		}
		out.putString("statuses", JSONArray(statuses).toString())
		out.putString("final_status", ProxyService.status.value)
	}
}
