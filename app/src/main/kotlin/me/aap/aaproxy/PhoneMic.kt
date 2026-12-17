package me.aap.aaproxy

import android.Manifest
import android.annotation.SuppressLint
import android.app.Application
import android.content.pm.PackageManager
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaRecorder
import android.os.Process
import android.util.Log
import java.nio.ByteBuffer

/**
 * Captures 16-bit signed LE PCM from the phone's microphone during Android Auto voice sessions and
 * feeds it into the Rust proxy's mic ring buffer via [Native.micPcm].
 */
object PhoneMic {
    @Volatile
    var app: Application? = null

    @Volatile
    private var running = false
    private var recorder: AudioRecord? = null
    private var thread: Thread? = null

    @SuppressLint("MissingPermission")
    @JvmStatic
    fun start(
        sampleRate: Int,
        channels: Int,
    ): Boolean {
        stop()
        val ctx = app
        if (ctx == null ||
            ctx.checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED
        ) {
            Log.w(TAG, "PhoneMic: RECORD_AUDIO not granted")
            return false
        }
        val rate = sampleRate.coerceIn(8_000, 48_000)
        val chCount = if (channels >= 2) 2 else 1
        val chMask = if (chCount == 2) AudioFormat.CHANNEL_IN_STEREO else AudioFormat.CHANNEL_IN_MONO
        val minBuf = AudioRecord.getMinBufferSize(rate, chMask, AudioFormat.ENCODING_PCM_16BIT)
        if (minBuf <= 0) {
            Log.w(TAG, "PhoneMic: invalid minBuf=$minBuf for ${rate}Hz ${chCount}ch")
            return false
        }
        val chunkBytes = ((rate * chCount * 2) / 50).coerceAtLeast(320)
        val bufferSize = maxOf(minBuf * 2, chunkBytes * 4)

        val rec =
            try {
                AudioRecord(
                    MediaRecorder.AudioSource.VOICE_RECOGNITION,
                    rate,
                    chMask,
                    AudioFormat.ENCODING_PCM_16BIT,
                    bufferSize,
                )
            } catch (e: Throwable) {
                Log.w(TAG, "PhoneMic: AudioRecord creation failed", e)
                return false
            }

        if (rec.state != AudioRecord.STATE_INITIALIZED) {
            Log.w(TAG, "PhoneMic: AudioRecord not initialized (state=${rec.state})")
            runCatching { rec.release() }
            return false
        }

        try {
            rec.startRecording()
        } catch (e: Throwable) {
            Log.w(TAG, "PhoneMic: startRecording failed", e)
            runCatching { rec.release() }
            return false
        }

        synchronized(this) {
            running = true
            recorder = rec
            thread =
                Thread({
                    Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
                    val buf = ByteBuffer.allocateDirect(chunkBytes)
                    try {
                        while (running && recorder === rec) {
                            buf.clear()
                            val n = rec.read(buf, chunkBytes, AudioRecord.READ_BLOCKING)
                            if (n > 0) {
                                Native.micPcm(buf, n)
                            } else if (n < 0) {
                                Log.w(TAG, "PhoneMic: read error $n")
                                break
                            }
                        }
                    } catch (e: Throwable) {
                        if (running) Log.w(TAG, "PhoneMic: capture thread failed", e)
                    }
                }, "aaproxy-mic").apply {
                    isDaemon = true
                    start()
                }
        }
        Log.i(TAG, "PhoneMic: capturing ${rate}Hz ${chCount}ch (chunk=${chunkBytes}B buf=${bufferSize}B)")
        return true
    }

    @JvmStatic
    fun stop() {
        val rec: AudioRecord?
        val t: Thread?
        synchronized(this) {
            running = false
            rec = recorder
            t = thread
            recorder = null
            thread = null
        }
        if (rec != null) {
            runCatching { rec.stop() }
            runCatching { t?.join(300) }
            runCatching { rec.release() }
        }
    }
}
