package me.aap.aaproxy

import java.nio.ByteBuffer

object Native {
    const val FLAG_NO_TAP_RESTRICTION = 1
    const val FLAG_VIDEO_IN_MOTION = 2
    const val FLAG_DEVELOPER_MODE = 4
    const val FLAG_LEAVE_TO_MAP = 8
    const val FLAG_KEEP_SCREEN = 16
    const val FLAG_PHONE_MIC = 32
    const val OUT_KEY = 1
    const val OUT_CONFIG = 2
    const val OUT_FAILED = 4

    init {
        System.loadLibrary("aaproxy")
    }

    /** Blocks until the session ends. Takes ownership of both fds. Returns null on clean end, else error text.
     *  diag != 0 enables verbose logging (metadata only) to logcat `AaProxyCore`. */
    @JvmStatic
    external fun run(
        phoneFd: Int,
        carFd: Int,
        certDir: String,
        dpi: Int,
        flags: Int,
        diag: Int,
    ): String?

    /** Starts (true) or stops (false) on-demand transcoding in the current and future sessions. */
    @JvmStatic
    external fun overlay(on: Boolean)

    /** One encoder output buffer for the session. buf: direct, bytes [off, off+len). flags: OUT_KEY=1, OUT_CONFIG=2 (SPS/PPS),
     *  OUT_FAILED=4 (buf may be null). gen: from Overlay.start. Call in output order. */
    @JvmStatic
    external fun overlayOutput(
        gen: Int,
        buf: ByteBuffer?,
        off: Int,
        len: Int,
        ptsUs: Long,
        flags: Int,
    )

    /** Pushes one 16-bit LE PCM chunk from PhoneMic's direct buffer into the native ring buffer. */
    @JvmStatic
    external fun micPcm(
        buf: ByteBuffer,
        len: Int,
    )
}
