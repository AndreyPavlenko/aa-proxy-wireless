package me.aap.aaproxy

object Native {
    const val FLAG_NO_TAP_RESTRICTION = 1
    const val FLAG_VIDEO_IN_MOTION = 2
    const val FLAG_DEVELOPER_MODE = 4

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
}
