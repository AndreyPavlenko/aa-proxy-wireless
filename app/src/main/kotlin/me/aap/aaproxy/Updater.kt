package me.aap.aaproxy

import android.annotation.SuppressLint
import android.app.ActivityManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.content.pm.PackageInstaller.SessionParams
import android.util.Log
import androidx.annotation.StringRes
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import org.json.JSONObject
import java.io.IOException
import java.net.URL
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.concurrent.thread

/** Updates the app from the latest GitHub release; the system only accepts an APK signed with the same key. */
object Updater {
    private const val LATEST = "https://api.github.com/repos/AndreyPavlenko/aa-proxy-wireless/releases/latest"
    private const val TIMEOUT = 30_000
    private const val JOB = 1
    private const val NOTIFICATION = 2

    class Release(
        val version: String,
        val url: String,
        val size: Long,
    )

    private val busy = AtomicBoolean()
    private val _status = MutableStateFlow("")
    private val _release = MutableStateFlow<Release?>(null)
    val status: StateFlow<String> = _status
    val release: StateFlow<Release?> = _release

    fun version(ctx: Context): String =
        ctx.packageManager
            .getPackageInfo(ctx.packageName, 0)
            .versionName
            .orEmpty()

    fun schedule(
        ctx: Context,
        on: Boolean,
    ) {
        val js = ctx.getSystemService(JobScheduler::class.java)
        if (!on) return js.cancel(JOB)
        js.schedule(
            JobInfo
                .Builder(JOB, ComponentName(ctx, UpdateJob::class.java))
                .setPeriodic(TimeUnit.DAYS.toMillis(1))
                .setRequiredNetworkType(JobInfo.NETWORK_TYPE_UNMETERED)
                .setPersisted(true)
                .build(),
        )
    }

    /** Blocking: checks for a newer release and installs it if [install]; false on failure. */
    fun run(
        ctx: Context,
        install: Boolean,
    ): Boolean {
        if (!busy.compareAndSet(false, true)) return false
        return try {
            // Self-update kills the process, so never during a session
            if (install && ProxyService.running.value) throw IOException(ctx.getString(R.string.update_proxy_running))
            status(ctx, R.string.update_checking)
            val r = latest(ctx)
            _release.value = r
            when {
                r == null -> status(ctx, R.string.update_latest)
                install -> install(ctx, r)
                else -> status(ctx, R.string.update_available, r.version)
            }
            true
        } catch (e: Exception) {
            Log.w(TAG, "Update failed", e)
            status(ctx, R.string.update_failed, e.message)
            false
        } finally {
            busy.set(false)
        }
    }

    private fun latest(ctx: Context): Release? {
        val json = JSONObject(open(LATEST).bufferedReader().use { it.readText() })
        val version = json.getString("tag_name").removePrefix("v")
        if (!newer(version, version(ctx))) return null
        val assets = json.getJSONArray("assets")
        return (0 until assets.length())
            .map(assets::getJSONObject)
            .firstOrNull { it.getString("name").endsWith(".apk") }
            ?.let { Release(version, it.getString("browser_download_url"), it.getLong("size")) }
    }

    private fun newer(
        a: String,
        b: String,
    ): Boolean {
        val (x, y) = listOf(a, b).map { v -> v.split('.').map { it.takeWhile(Char::isDigit).toIntOrNull() ?: 0 } }
        return ((0 until maxOf(x.size, y.size)).map { x.getOrElse(it) { 0 } - y.getOrElse(it) { 0 } }.firstOrNull { it != 0 } ?: 0) > 0
    }

    private fun open(url: String) =
        URL(url)
            .openConnection()
            .apply {
                connectTimeout = TIMEOUT
                readTimeout = TIMEOUT
            }.getInputStream()

    @SuppressLint("RequestInstallPackagesPolicy")
    private fun install(
        ctx: Context,
        r: Release,
    ) {
        status(ctx, R.string.update_downloading, r.version)
        val pi = ctx.packageManager.packageInstaller
        val params =
            SessionParams(SessionParams.MODE_FULL_INSTALL).apply {
                setAppPackageName(ctx.packageName)
                setSize(r.size)
                setRequireUserAction(SessionParams.USER_ACTION_NOT_REQUIRED)
            }
        pi.openSession(pi.createSession(params)).use { s ->
            try {
                open(r.url).use { i ->
                    s.openWrite("apk", 0, r.size).use { o ->
                        i.copyTo(o)
                        s.fsync(o)
                    }
                }
                if (ProxyService.running.value) throw IOException(ctx.getString(R.string.update_proxy_running))
                // Mutable: the installer adds the result extras
                val cb =
                    PendingIntent.getBroadcast(
                        ctx,
                        0,
                        Intent(ctx, UpdateReceiver::class.java),
                        PendingIntent.FLAG_MUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
                    )
                s.commit(cb.intentSender)
            } catch (e: Exception) {
                s.abandon()
                throw e
            }
        }
        status(ctx, R.string.update_installing)
    }

    internal fun onResult(
        ctx: Context,
        intent: Intent,
    ) {
        when (intent.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE)) {
            PackageInstaller.STATUS_PENDING_USER_ACTION -> {
                val confirm = intent.getParcelableExtra(Intent.EXTRA_INTENT, Intent::class.java) ?: return
                status(ctx, R.string.update_confirm)
                val fg =
                    ActivityManager.RunningAppProcessInfo().also(ActivityManager::getMyMemoryState).importance ==
                        ActivityManager.RunningAppProcessInfo.IMPORTANCE_FOREGROUND
                if (fg) return ctx.startActivity(confirm.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                val nm = ctx.getSystemService(NotificationManager::class.java)
                nm.createNotificationChannel(NotificationChannel("update", "Updates", NotificationManager.IMPORTANCE_DEFAULT))
                nm.notify(
                    NOTIFICATION,
                    Notification
                        .Builder(ctx, "update")
                        .setSmallIcon(R.drawable.ic_notification)
                        .setContentTitle(ctx.getString(R.string.update_notification))
                        .setContentText(_status.value)
                        .setAutoCancel(true)
                        .setContentIntent(
                            PendingIntent.getActivity(
                                ctx,
                                0,
                                confirm,
                                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
                            ),
                        ).build(),
                )
            }

            // A self-update kills the process before it is reported
            PackageInstaller.STATUS_SUCCESS -> {
                Unit
            }

            else -> {
                status(ctx, R.string.update_failed, intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE))
            }
        }
    }

    private fun status(
        ctx: Context,
        @StringRes id: Int,
        vararg args: Any?,
    ) {
        _status.value = ctx.getString(id, *args)
    }
}

/** Receives the installer results; not exported, so only the system can deliver them via the PendingIntent. */
class UpdateReceiver : BroadcastReceiver() {
    override fun onReceive(
        ctx: Context,
        intent: Intent,
    ) = Updater.onResult(ctx, intent)
}

class UpdateJob : JobService() {
    override fun onStartJob(params: JobParameters): Boolean {
        thread(name = "aaproxy-update") { jobFinished(params, !Updater.run(applicationContext, true)) }
        return true
    }

    override fun onStopJob(params: JobParameters) = true
}
