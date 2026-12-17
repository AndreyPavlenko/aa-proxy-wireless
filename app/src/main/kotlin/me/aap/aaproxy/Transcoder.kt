package me.aap.aaproxy

import android.graphics.Bitmap
import android.graphics.SurfaceTexture
import android.media.MediaCodec
import android.media.MediaCodecInfo.CodecCapabilities
import android.media.MediaCodecInfo.CodecProfileLevel
import android.media.MediaCodecInfo.EncoderCapabilities
import android.media.MediaFormat
import android.opengl.EGL14
import android.opengl.EGLConfig
import android.opengl.EGLExt
import android.opengl.GLES11Ext
import android.opengl.GLES20
import android.opengl.GLUtils
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.view.Surface
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicBoolean

private const val MIME = MediaFormat.MIMETYPE_VIDEO_AVC
private const val MAX_PENDING = 64
private const val VS = """
uniform mat4 uTex;
uniform vec4 uRect;
attribute vec2 aPos;
varying vec2 vTex;
void main() {
    gl_Position = vec4(mix(uRect.xy, uRect.zw, aPos), 0.0, 1.0);
    vTex = (uTex * vec4(aPos, 0.0, 1.0)).xy;
}
"""
private val FULL = floatArrayOf(-1f, -1f, 1f, 1f)

// Bitmap rows run top-down, GL texture t runs bottom-up
private val FLIP = floatArrayOf(1f, 0f, 0f, 0f, 0f, -1f, 0f, 0f, 0f, 0f, 1f, 0f, 0f, 1f, 0f, 1f)
private val QUAD =
    ByteBuffer
        .allocateDirect(32)
        .order(ByteOrder.nativeOrder())
        .asFloatBuffer()
        .put(floatArrayOf(0f, 0f, 1f, 0f, 0f, 1f, 1f, 1f))
        .apply { flip() }

private fun fs(sampler: String) =
    "precision mediump float; uniform $sampler uS; varying vec2 vTex; void main() { gl_FragColor = texture2D(uS, vTex); }"

/** Decodes H.264 access units, composites [Overlay.image] over each frame and re-encodes them as Baseline H.264. */
internal class Transcoder(
    private val gen: Int,
    cfg: ByteArray,
    private val width: Int,
    private val height: Int,
    fps: Int,
    bitrate: Int,
    private val vx: Int,
    private val vy: Int,
    private val vw: Int,
    private val vh: Int,
) : MediaCodec.Callback(),
    SurfaceTexture.OnFrameAvailableListener {
    private class Au(
        val data: ByteBuffer,
        val pts: Long,
        val flags: Int,
    )

    private class Prog(
        val id: Int,
    ) {
        private val tex = GLES20.glGetUniformLocation(id, "uTex")
        private val rect = GLES20.glGetUniformLocation(id, "uRect")

        fun draw(
            texM: FloatArray,
            r: FloatArray,
        ) {
            GLES20.glUseProgram(id)
            GLES20.glUniformMatrix4fv(tex, 1, false, texM, 0)
            GLES20.glUniform4fv(rect, 1, r, 0)
            GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
        }
    }

    private val thread = HandlerThread("aaproxy-overlay").apply { start() }
    private val handler = Handler(thread.looper)

    // Codec callbacks off the GL thread: eglSwapBuffers may block until encoder output is drained
    private val codecs = HandlerThread("aaproxy-codecs").apply { start() }
    private val cb = Handler(codecs.looper)

    // Set by stop or the first failure: callbacks and input become no-ops
    private val done = AtomicBoolean()

    // Overlay thread: releases of the resources created so far, in creation order
    private val cleanup = ArrayList<() -> Unit>()

    // Guarded by itself: AUs waiting for a decoder input buffer, the SPS/PPS first
    private val pending = ArrayDeque<Au>().apply { add(Au(ByteBuffer.wrap(cfg), 0, MediaCodec.BUFFER_FLAG_CODEC_CONFIG)) }

    // Free decoder input buffers, guarded by pending
    private val free = ArrayDeque<Int>()

    // Held while encoder output is handed to Rust, so release cannot unmap it mid-copy
    private val out = Any()
    private lateinit var dec: MediaCodec

    // Set once the encoder runs: sync frame requests before that are moot, the first frame is an IDR
    @Volatile
    private var enc: MediaCodec? = null
    private var dpy = EGL14.EGL_NO_DISPLAY
    private var surf = EGL14.EGL_NO_SURFACE
    private lateinit var oes: Prog
    private lateinit var tex: Prog
    private var imgTex = 0
    private var curTex = 0
    private val stM = FloatArray(16)
    private val rect = FloatArray(4)
    private val curRect = FloatArray(4)
    private var drawn: Overlay.Image? = null
    private var uploaded: Bitmap? = null
    private var drawnCursor: Overlay.Cursor? = null
    private var uploadedCursor: Bitmap? = null
    private val redrawScheduled = AtomicBoolean()
    private val frameMs: Long = 1000L / fps.coerceIn(15, 60)
    private var lastDrawMs = 0L
    private var lastTs = -1L

    // Last presentation time, ns
    private var pres = 0L

    init {
        handler.post {
            guard {
                dpy = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY)
                val ver = IntArray(2)
                check(EGL14.eglInitialize(dpy, ver, 0, ver, 1)) { "eglInitialize" }
                val egl = arrayOfNulls<EGLConfig>(1)
                val n = IntArray(1)
                EGL14.eglChooseConfig(
                    dpy,
                    intArrayOf(
                        EGL14.EGL_RED_SIZE,
                        8,
                        EGL14.EGL_GREEN_SIZE,
                        8,
                        EGL14.EGL_BLUE_SIZE,
                        8,
                        EGL14.EGL_RENDERABLE_TYPE,
                        EGL14.EGL_OPENGL_ES2_BIT,
                        EGLExt.EGL_RECORDABLE_ANDROID,
                        1,
                        EGL14.EGL_NONE,
                    ),
                    0,
                    egl,
                    0,
                    1,
                    n,
                    0,
                )
                check(n[0] > 0) { "No recordable EGL config" }
                val ctx =
                    EGL14
                        .eglCreateContext(
                            dpy,
                            egl[0],
                            EGL14.EGL_NO_CONTEXT,
                            intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 2, EGL14.EGL_NONE),
                            0,
                        ).onStop { EGL14.eglDestroyContext(dpy, it) }
                check(ctx != EGL14.EGL_NO_CONTEXT) { "eglCreateContext" }

                val enc = MediaCodec.createEncoderByType(MIME).onStop { it.release() }
                val caps = enc.codecInfo.getCapabilitiesForType(MIME)
                enc.setCallback(this, cb)
                enc.configure(
                    MediaFormat.createVideoFormat(MIME, width, height).apply {
                        setInteger(MediaFormat.KEY_COLOR_FORMAT, CodecCapabilities.COLOR_FormatSurface)
                        setInteger(MediaFormat.KEY_BIT_RATE, bitrate)
                        setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                        setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 60)
                        setInteger(
                            MediaFormat.KEY_PROFILE,
                            CodecProfileLevel.AVCProfileConstrainedBaseline
                                .takeIf { p -> caps.profileLevels.any { it.profile == p } } ?: CodecProfileLevel.AVCProfileBaseline,
                        )
                        setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                        setInteger(MediaFormat.KEY_PRIORITY, 0)
                        setInteger(MediaFormat.KEY_LATENCY, 1)
                        setInteger(MediaFormat.KEY_PREPEND_HEADER_TO_SYNC_FRAMES, 1)
                        if (caps.encoderCapabilities?.isBitrateModeSupported(EncoderCapabilities.BITRATE_MODE_CBR) == true) {
                            setInteger(MediaFormat.KEY_BITRATE_MODE, EncoderCapabilities.BITRATE_MODE_CBR)
                        }
                    },
                    null,
                    null,
                    MediaCodec.CONFIGURE_FLAG_ENCODE,
                )
                val encIn = enc.createInputSurface().onStop { it.release() }
                surf =
                    EGL14
                        .eglCreateWindowSurface(
                            dpy,
                            egl[0],
                            encIn,
                            intArrayOf(EGL14.EGL_NONE),
                            0,
                        ).onStop { EGL14.eglDestroySurface(dpy, it) }
                check(surf != EGL14.EGL_NO_SURFACE) { "eglCreateWindowSurface" }
                check(EGL14.eglMakeCurrent(dpy, surf, surf, ctx)) { "eglMakeCurrent" }
                // Also unbinds the context, so it runs before the surface and context are destroyed
                cleanup += { EGL14.eglReleaseThread() }

                fun shader(
                    type: Int,
                    src: String,
                ) = GLES20.glCreateShader(type).also {
                    GLES20.glShaderSource(it, src)
                    GLES20.glCompileShader(it)
                }
                val vs = shader(GLES20.GL_VERTEX_SHADER, VS)

                fun prog(fs: String) =
                    Prog(
                        GLES20.glCreateProgram().also { p ->
                            GLES20.glAttachShader(p, vs)
                            GLES20.glAttachShader(p, shader(GLES20.GL_FRAGMENT_SHADER, fs))
                            GLES20.glBindAttribLocation(p, 0, "aPos")
                            GLES20.glLinkProgram(p)
                            GLES20.glGetProgramiv(p, GLES20.GL_LINK_STATUS, n, 0)
                            check(n[0] != 0) { GLES20.glGetProgramInfoLog(p) }
                        },
                    )
                oes = prog("#extension GL_OES_EGL_image_external : require\n" + fs("samplerExternalOES"))
                tex = prog(fs("sampler2D"))
                val ids = IntArray(3)
                GLES20.glGenTextures(3, ids, 0)
                imgTex = ids[1]
                curTex = ids[2]
                GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, ids[0])
                for (t in intArrayOf(imgTex, curTex)) {
                    GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, t)
                    GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_LINEAR)
                    GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_MAG_FILTER, GLES20.GL_LINEAR)
                    GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_WRAP_S, GLES20.GL_CLAMP_TO_EDGE)
                    GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_WRAP_T, GLES20.GL_CLAMP_TO_EDGE)
                }
                GLES20.glVertexAttribPointer(0, 2, GLES20.GL_FLOAT, false, 0, QUAD)
                GLES20.glEnableVertexAttribArray(0)
                GLES20.glViewport(0, 0, width, height)
                // Decoded video is opaque, so blending can stay on for the video draw too
                GLES20.glEnable(GLES20.GL_BLEND)
                GLES20.glBlendFunc(GLES20.GL_ONE, GLES20.GL_ONE_MINUS_SRC_ALPHA)

                val st = SurfaceTexture(ids[0]).onStop { it.release() }
                st.setDefaultBufferSize(width, height)
                st.setOnFrameAvailableListener(this, handler)
                val out = Surface(st).onStop { it.release() }
                dec = MediaCodec.createDecoderByType(MIME).onStop { it.release() }
                dec.setCallback(this, cb)
                dec.configure(
                    MediaFormat.createVideoFormat(MIME, width, height).apply {
                        // Room for a large IDR, which may exceed the codec's default input size
                        setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, width * height * 3 / 2)
                        if (dec.codecInfo.getCapabilitiesForType(MIME).isFeatureSupported(CodecCapabilities.FEATURE_LowLatency)) {
                            setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                        }
                        setInteger(MediaFormat.KEY_PRIORITY, 0)
                    },
                    out,
                    null,
                    0,
                )
                enc.start()
                dec.start()
                this.enc = enc
            }
        }
    }

    /** Session thread. [buf] is valid only during the call. */
    fun input(
        buf: ByteBuffer,
        pts: Long,
        key: Boolean,
    ) = guard {
        // A phone IDR may follow an HU decoder reset (e.g. a focus change), so the HU gets one too
        if (key) enc?.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) })
        synchronized(pending) {
            val i = if (pending.isEmpty()) free.removeFirstOrNull() else null
            if (i != null) {
                feed(i, buf, pts, 0)
            } else {
                check(pending.size < MAX_PENDING) { "Decoder input overflow" }
                pending.addLast(Au(ByteBuffer.allocate(buf.remaining()).apply { put(buf).flip() }, pts, 0))
            }
        }
    }

    fun stop() {
        done.set(true)
        handler.post {
            // Wait out callbacks still using codec buffers; later ones see done
            synchronized(pending) {}
            synchronized(out) {}
            cleanup.asReversed().forEach { runCatching(it).onFailure { e -> Log.w(TAG, "Overlay release failed", e) } }
            codecs.quitSafely()
            thread.quitSafely()
        }
    }

    override fun onInputBufferAvailable(
        c: MediaCodec,
        i: Int,
    ) = guard {
        synchronized(pending) {
            if (done.get()) return@synchronized
            val au = pending.removeFirstOrNull()
            if (au == null) free.addLast(i) else feed(i, au.data, au.pts, au.flags)
        }
    }

    override fun onOutputBufferAvailable(
        c: MediaCodec,
        i: Int,
        info: MediaCodec.BufferInfo,
    ) = guard {
        if (c === dec) {
            c.releaseOutputBuffer(i, true)
        } else {
            synchronized(out) {
                if (done.get()) return@synchronized
                // OUT_KEY and OUT_CONFIG equal BUFFER_FLAG_KEY_FRAME and BUFFER_FLAG_CODEC_CONFIG
                if (info.size > 0) {
                    Native.overlayOutput(
                        gen,
                        c.getOutputBuffer(i),
                        info.offset,
                        info.size,
                        info.presentationTimeUs,
                        info.flags and (Native.OUT_KEY or Native.OUT_CONFIG),
                    )
                }
                c.releaseOutputBuffer(i, false)
            }
        }
    }

    override fun onError(
        c: MediaCodec,
        e: MediaCodec.CodecException,
    ) = fail(e)

    override fun onOutputFormatChanged(
        c: MediaCodec,
        f: MediaFormat,
    ) = Unit

    override fun onFrameAvailable(st: SurfaceTexture) {
        guard {
            st.updateTexImage()
            val ts = st.timestamp
            // Already latched by an earlier callback: re-encoding it would duplicate a pts
            if (ts == lastTs) return
            lastTs = ts
            st.getTransformMatrix(stM)
            draw(ts)
        }
    }

    /** Any thread: re-encodes the latched frame with the current image/cursor, paced to display fps. */
    fun redraw() {
        if (!redrawScheduled.compareAndSet(false, true)) return
        // pts 1 µs after the last frame; Rust spaces input pts by 1 ms and treats the output as unmatched
        val delay = (frameMs - (android.os.SystemClock.elapsedRealtime() - lastDrawMs)).coerceIn(0L, frameMs)
        handler.postDelayed(
            {
                redrawScheduled.set(false)
                guard {
                    if (lastTs >= 0 && (Overlay.image !== drawn || Overlay.cursor != drawnCursor)) {
                        draw(pres + 1000)
                    }
                }
            },
            delay,
        )
    }

    private fun draw(ts: Long) {
        oes.draw(stM, FULL)
        val img = Overlay.image
        if (img !== drawn) {
            drawn = img
            img?.let {
                val b = it.bitmap
                if (b !== uploaded) {
                    GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, imgTex)
                    GLUtils.texImage2D(GLES20.GL_TEXTURE_2D, 0, b, 0)
                    uploaded = b
                }
                val s = minOf(1f, vw.toFloat() / b.width, vh.toFloat() / b.height)
                val bw = b.width * s
                val bh = b.height * s
                val l = vx + it.x * (vw - bw)
                val t = vy + it.y * (vh - bh)
                // Video y grows downward, NDC y upward
                rect[0] = l / width * 2 - 1
                rect[1] = 1 - (t + bh) / height * 2
                rect[2] = (l + bw) / width * 2 - 1
                rect[3] = 1 - t / height * 2
                Overlay.drawn(it)
            }
        }
        if (img != null) {
            GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, imgTex)
            tex.draw(FLIP, rect)
        }
        val cur = Overlay.cursor
        if (cur != drawnCursor) {
            drawnCursor = cur
            cur?.let {
                val b = if (it.pressed) Overlay.cursorPressed else Overlay.cursorNormal
                if (b !== uploadedCursor) {
                    GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, curTex)
                    GLUtils.texImage2D(GLES20.GL_TEXTURE_2D, 0, b, 0)
                    uploadedCursor = b
                }
                // Scale pointer cleanly for both 480p and 1080p/widescreen displays, anchoring arrow tip at exact touch point.
                val sz = (vh * 0.095f).coerceIn(42f, 76f)
                val tipX = vx + it.x * vw
                val tipY = vy + it.y * vh
                val l = tipX - Overlay.CURSOR_HOTSPOT_X * sz
                val t = tipY - Overlay.CURSOR_HOTSPOT_Y * sz
                curRect[0] = l / width * 2 - 1
                curRect[1] = 1 - (t + sz) / height * 2
                curRect[2] = (l + sz) / width * 2 - 1
                curRect[3] = 1 - t / height * 2
            }
        }
        if (cur != null) {
            GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, curTex)
            tex.draw(FLIP, curRect)
        }
        EGLExt.eglPresentationTimeANDROID(dpy, surf, ts)
        EGL14.eglSwapBuffers(dpy, surf)
        pres = ts
        lastDrawMs = android.os.SystemClock.elapsedRealtime()
    }

    private fun feed(
        i: Int,
        au: ByteBuffer,
        pts: Long,
        flags: Int,
    ) {
        val n = au.remaining()
        dec.getInputBuffer(i)!!.put(au)
        dec.queueInputBuffer(i, 0, n, pts, flags)
    }

    private fun <T> T.onStop(release: (T) -> Unit) = also { cleanup += { release(it) } }

    private inline fun guard(block: () -> Unit) {
        if (done.get()) return
        try {
            block()
        } catch (e: Throwable) {
            fail(e)
        }
    }

    private fun fail(e: Throwable) {
        if (!done.compareAndSet(false, true)) return
        Log.e(TAG, "Overlay transcoder failed", e)
        // Posted to the encoder output thread: outputs stay ordered and never re-enter Rust from inside its own upcall
        cb.post { Native.overlayOutput(gen, null, 0, 0, 0, Native.OUT_FAILED) }
    }
}
