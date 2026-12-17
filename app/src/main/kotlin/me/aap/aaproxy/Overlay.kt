package me.aap.aaproxy

import android.app.Application
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.os.Handler
import android.os.Looper
import android.util.Log
import java.nio.ByteBuffer

/** Bitmap overlay over the car's video: the public broadcast API and the transcoder upcalls of libaaproxy. */
object Overlay {
    const val ACTION = "me.aap.aaproxy.action.OVERLAY"
    const val PERMISSION = "me.aap.aaproxy.permission.OVERLAY"

    // Encoded image (PNG, WebP, JPEG): a raw Bitmap exceeds the broadcast Binder limit and gets the receiver killed
    const val EXTRA_IMAGE = "image"
    const val EXTRA_X = "x"
    const val EXTRA_Y = "y"
    const val EXTRA_TIMEOUT = "timeout"

    // Sent with PERMISSION: the car's video geometry is known (again on change), in video pixels
    const val ACTION_STARTED = "me.aap.aaproxy.action.STARTED"
    const val EXTRA_WIDTH = "width"
    const val EXTRA_HEIGHT = "height"
    const val EXTRA_VIEW_X = "view_x"
    const val EXTRA_VIEW_Y = "view_y"
    const val EXTRA_VIEW_WIDTH = "view_width"
    const val EXTRA_VIEW_HEIGHT = "view_height"
    const val EXTRA_DPI = "dpi"

    // Sent with PERMISSION when the proxy stops
    const val ACTION_STOPPED = "me.aap.aaproxy.action.STOPPED"

    @Volatile
    internal var app: Application? = null

    // Hide an image that was not composited in time
    private const val DRAW_WAIT_MS = 5_000L
    private const val MAX_SIDE = 4096

    internal class Image(
        val bitmap: Bitmap,
        val x: Float,
        val y: Float,
        val timeout: Long,
    )

    internal data class Cursor(
        val x: Float,
        val y: Float,
        val pressed: Boolean,
    )

    internal const val CURSOR_HOTSPOT_X = 12f / 64f
    internal const val CURSOR_HOTSPOT_Y = 12f / 64f

    @Volatile
    internal var image: Image? = null
        private set

    @Volatile
    internal var cursor: Cursor? = null
        private set

    internal val cursorNormal: Bitmap by lazy { createCursorBitmap(false) }
    internal val cursorPressed: Bitmap by lazy { createCursorBitmap(true) }

    private fun updateWant() {
        Native.overlay(image != null)
    }

    private fun createCursorBitmap(pressed: Boolean): Bitmap {
        val size = 64
        val bmp = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888)
        val canvas = Canvas(bmp)
        val tipX = 12f
        val tipY = 12f

        if (pressed) {
            val ringFill =
                Paint(Paint.ANTI_ALIAS_FLAG).apply {
                    style = Paint.Style.FILL
                    color = Color.argb(95, 0, 210, 255)
                }
            val ringStroke =
                Paint(Paint.ANTI_ALIAS_FLAG).apply {
                    style = Paint.Style.STROKE
                    strokeWidth = 3f
                    color = Color.argb(230, 0, 225, 255)
                }
            canvas.drawCircle(tipX, tipY, 10f, ringFill)
            canvas.drawCircle(tipX, tipY, 10f, ringStroke)
        }

        val arrow =
            Path().apply {
                moveTo(tipX, tipY)
                lineTo(tipX, tipY + 38f)
                lineTo(tipX + 10f, tipY + 29f)
                lineTo(tipX + 16f, tipY + 42f)
                lineTo(tipX + 22f, tipY + 39f)
                lineTo(tipX + 16f, tipY + 26f)
                lineTo(tipX + 28f, tipY + 26f)
                close()
            }

        val shadow =
            Paint(Paint.ANTI_ALIAS_FLAG).apply {
                style = Paint.Style.FILL_AND_STROKE
                strokeWidth = 6f
                strokeJoin = Paint.Join.ROUND
                color = Color.argb(110, 0, 0, 0)
            }
        canvas.save()
        canvas.translate(2f, 2.5f)
        canvas.drawPath(arrow, shadow)
        canvas.restore()

        val outline =
            Paint(Paint.ANTI_ALIAS_FLAG).apply {
                style = Paint.Style.STROKE
                strokeWidth = 4.5f
                strokeJoin = Paint.Join.ROUND
                strokeCap = Paint.Cap.ROUND
                color = Color.BLACK
            }
        val fill =
            Paint(Paint.ANTI_ALIAS_FLAG).apply {
                style = Paint.Style.FILL
                color = if (pressed) Color.rgb(215, 245, 255) else Color.WHITE
            }
        canvas.drawPath(arrow, outline)
        canvas.drawPath(arrow, fill)
        return bmp
    }

    private val main = Handler(Looper.getMainLooper())
    private val timer = Runnable(::hide)

    // Main thread: the image whose countdown runs
    private var shown: Image? = null

    // Set on the session thread
    @Volatile
    private var tc: Transcoder? = null

    val receiver =
        object : BroadcastReceiver() {
            override fun onReceive(
                ctx: Context,
                intent: Intent,
            ) {
                try {
                    val data = intent.getByteArrayExtra(EXTRA_IMAGE) ?: return hide()
                    val opts = BitmapFactory.Options().apply { inJustDecodeBounds = true }
                    BitmapFactory.decodeByteArray(data, 0, data.size, opts)
                    // Bounds a decompression bomb; larger images are scaled down to the visible area anyway
                    if (opts.outWidth !in 1..MAX_SIDE || opts.outHeight !in 1..MAX_SIDE) {
                        Log.e(TAG, "Overlay image rejected: ${opts.outWidth}x${opts.outHeight}")
                        return
                    }
                    opts.inJustDecodeBounds = false
                    opts.inPreferredConfig = Bitmap.Config.ARGB_8888
                    val b =
                        BitmapFactory.decodeByteArray(data, 0, data.size, opts)?.let {
                            if (it.config == Bitmap.Config.ARGB_8888) {
                                it
                            } else {
                                it.copy(
                                    Bitmap.Config.ARGB_8888,
                                    false,
                                )
                            }
                        }
                    if (b == null) {
                        Log.e(TAG, "Overlay image not decoded")
                        return
                    }

                    fun pos(
                        key: String,
                        def: Float,
                    ) = intent.getFloatExtra(key, def).let { if (it.isNaN()) def else it.coerceIn(0f, 1f) }
                    image =
                        Image(
                            b,
                            pos(EXTRA_X, 0.5f),
                            pos(EXTRA_Y, 0f),
                            intent.getLongExtra(EXTRA_TIMEOUT, 5_000L).coerceIn(100L, 60_000L),
                        )
                    main.removeCallbacks(timer)
                    main.postDelayed(timer, DRAW_WAIT_MS)
                    tc?.redraw()
                    updateWant()
                } catch (e: Exception) {
                    Log.e(TAG, "Overlay intent rejected", e)
                }
            }
        }

    /** Main thread. */
    fun hide() {
        image = null
        shown = null
        main.removeCallbacks(timer)
        tc?.redraw()
        updateWant()
    }

    /** Clears the virtual mouse cursor when a proxy session stops. */
    fun resetCursor() {
        if (cursor != null) {
            cursor = null
            tc?.redraw()
        }
    }

    @Suppress("unused") // JNI upcall
    @JvmStatic
    fun cursor(
        visible: Boolean,
        x: Float,
        y: Float,
        pressed: Boolean,
    ) {
        cursor =
            if (visible) {
                Cursor(
                    x.let { if (it.isNaN()) 0.5f else it.coerceIn(0f, 1f) },
                    y.let { if (it.isNaN()) 0.5f else it.coerceIn(0f, 1f) },
                    pressed,
                )
            } else {
                null
            }
        tc?.redraw()
    }

    /** Overlay thread: [img] has been composited into a frame, so its countdown starts. */
    internal fun drawn(img: Image) {
        main.post {
            if (img === image && img !== shown) {
                shown = img
                main.removeCallbacks(timer)
                main.postDelayed(timer, img.timeout)
            }
        }
    }

    @JvmStatic
    fun start(
        gen: Int,
        cfg: ByteArray,
        width: Int,
        height: Int,
        fps: Int,
        bitrate: Int,
        vx: Int,
        vy: Int,
        vw: Int,
        vh: Int,
    ): Boolean =
        try {
            stop()
            tc = Transcoder(gen, cfg, width, height, fps, bitrate, vx, vy, vw, vh)
            true
        } catch (e: Throwable) {
            Log.e(TAG, "Overlay start failed", e)
            false
        }

    @Suppress("unused") // JNI upcall
    @JvmStatic
    fun input(
        buf: ByteBuffer,
        ptsUs: Long,
        key: Boolean,
    ) {
        tc?.input(buf, ptsUs, key)
    }

    @Suppress("unused") // JNI upcall
    @JvmStatic
    fun screen(
        width: Int,
        height: Int,
        vx: Int,
        vy: Int,
        vw: Int,
        vh: Int,
        dpi: Int,
    ) {
        Log.i(TAG, "Screen ${width}x$height, view $vx,$vy ${vw}x$vh, dpi $dpi")
        app?.let {
            broadcast(
                it,
                Intent(ACTION_STARTED)
                    .putExtra(EXTRA_WIDTH, width)
                    .putExtra(EXTRA_HEIGHT, height)
                    .putExtra(EXTRA_VIEW_X, vx)
                    .putExtra(EXTRA_VIEW_Y, vy)
                    .putExtra(EXTRA_VIEW_WIDTH, vw)
                    .putExtra(EXTRA_VIEW_HEIGHT, vh)
                    .putExtra(EXTRA_DPI, dpi),
            )
        }
    }

    /** Implicit for runtime receivers, explicit per package for manifest ones: Android 8+ skips them on implicit. */
    internal fun broadcast(
        ctx: Context,
        intent: Intent,
    ) {
        ctx.sendBroadcast(intent, PERMISSION)
        @Suppress("DEPRECATION")
        ctx.packageManager
            .queryBroadcastReceivers(intent, 0)
            .mapTo(HashSet()) { it.activityInfo.packageName }
            .forEach {
                ctx.sendBroadcast(Intent(intent).setPackage(it), PERMISSION)
            }
    }

    @JvmStatic
    fun stop() {
        tc?.stop()
        tc = null
    }
}
