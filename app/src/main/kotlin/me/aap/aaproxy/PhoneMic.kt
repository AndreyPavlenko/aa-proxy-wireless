package me.aap.aaproxy

import android.Manifest
import android.annotation.SuppressLint
import android.app.Application
import android.content.pm.PackageManager
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaRecorder
import android.util.Log
import java.nio.ByteBuffer

/**
 * Pull-based phone microphone capture for Android Auto voice commands.
 *
 * AudioRecord is backed by AudioFlinger's own ring buffer, so Rust pulls PCM non-blockingly into
 * each car->phone microphone frame via [read] without needing a background capture thread.
 */
object PhoneMic {
	@Volatile
	internal var app: Application? = null

	private val lock = Any()
	private var recorder: AudioRecord? = null

	@Suppress("unused") // JNI upcall (session thread)
	@SuppressLint("MissingPermission")
	@JvmStatic
	fun start(sampleRate: Int, channels: Int): Boolean {
		val ctx = app ?: return false
		if (ctx.checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
			Log.w(TAG, "PhoneMic: RECORD_AUDIO permission not granted")
			return false
		}
		val rate = sampleRate.coerceIn(8_000, 48_000)
		val chMask = if (channels >= 2) AudioFormat.CHANNEL_IN_STEREO else AudioFormat.CHANNEL_IN_MONO
		val minBuf = AudioRecord.getMinBufferSize(rate, chMask, AudioFormat.ENCODING_PCM_16BIT)
		if (minBuf <= 0) {
			Log.w(TAG, "PhoneMic: invalid AudioRecord buffer size $minBuf for ${rate}Hz ch=$channels")
			return false
		}
		// ~500 ms buffer so AudioFlinger absorbs jitter between car microphone frames.
		val bufBytes = maxOf(minBuf * 2, rate * channels.coerceIn(1, 2) * 2 / 2)
		val rec =
			createRecorder(MediaRecorder.AudioSource.VOICE_RECOGNITION, rate, chMask, bufBytes)
				?: createRecorder(MediaRecorder.AudioSource.MIC, rate, chMask, bufBytes)
				?: return false
		return synchronized(lock) {
			releaseLocked()
			try {
				rec.startRecording()
				if (rec.recordingState != AudioRecord.RECORDSTATE_RECORDING) {
					Log.w(TAG, "PhoneMic: AudioRecord failed to enter RECORDING state")
					try {
						rec.release()
					} catch (_: Throwable) {
					}
					false
				} else {
					recorder = rec
					Log.i(TAG, "PhoneMic: started ${rate}Hz ch=$channels buf=${bufBytes}B")
					true
				}
			} catch (e: Throwable) {
				Log.w(TAG, "PhoneMic: startRecording failed", e)
				try {
					rec.release()
				} catch (_: Throwable) {
				}
				false
			}
		}
	}

	/** Session thread: non-blocking pull into Rust's direct ByteBuffer; returns bytes written (0..remaining). */
	@Suppress("unused") // JNI upcall
	@JvmStatic
	fun read(buf: ByteBuffer): Int {
		val len = buf.remaining()
		if (len <= 0) return 0
		return synchronized(lock) {
			val rec = recorder ?: return@synchronized 0
			try {
				val n = rec.read(buf, len, AudioRecord.READ_NON_BLOCKING)
				if (n > 0) n.coerceAtMost(len) else 0
			} catch (e: Throwable) {
				Log.w(TAG, "PhoneMic: read failed", e)
				0
			}
		}
	}

	@Suppress("unused") // JNI upcall (session thread) + ProxyService teardown
	@JvmStatic
	fun stop() {
		synchronized(lock) { releaseLocked() }
	}

	private fun releaseLocked() {
		val rec = recorder ?: return
		recorder = null
		try {
			rec.stop()
		} catch (_: Throwable) {
		}
		try {
			rec.release()
		} catch (_: Throwable) {
		}
	}

	@SuppressLint("MissingPermission")
	private fun createRecorder(source: Int, rate: Int, chMask: Int, bufBytes: Int): AudioRecord? = try {
		val r =
			AudioRecord
				.Builder()
				.setAudioSource(source)
				.setAudioFormat(
					AudioFormat
						.Builder()
						.setEncoding(AudioFormat.ENCODING_PCM_16BIT)
						.setSampleRate(rate)
						.setChannelMask(chMask)
						.build()
				).setBufferSizeInBytes(bufBytes)
				.build()
		if (r.state == AudioRecord.STATE_INITIALIZED) {
			r
		} else {
			r.release()
			null
		}
	} catch (e: Throwable) {
		Log.w(TAG, "PhoneMic: AudioRecord init failed (source=$source)", e)
		null
	}
}
