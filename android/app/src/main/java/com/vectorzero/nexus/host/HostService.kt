package com.vectorzero.nexus.host

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.IBinder
import androidx.core.app.NotificationCompat
import com.vectorzero.nexus.MainActivity
import java.io.File
import kotlin.concurrent.thread

/**
 * Keeps the Rust host alive while the app is in the background. A foreground
 * service (type dataSync) so Android doesn't stop it, with a notification that
 * says it is sharing and offers Stop.
 */
class HostService : Service() {

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopHost()
            return START_NOT_STICKY
        }
        val tree = HostPrefs.tree(this)
        if (tree == null) {
            HostState.status = HostState.Status.Failed("No folder chosen")
            stopSelf()
            return START_NOT_STICKY
        }
        startForeground(NOTIFICATION_ID, notification("Starting…"), ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        HostState.status = HostState.Status.Starting
        // start() waits for the server to come up, so keep it off the main thread.
        thread(name = "kithmesh-start") {
            val bridge = SafIoBridge(AndroidDocTree(this, tree))
            val config = File(filesDir, "host").apply { mkdirs() }.absolutePath
            val result = NativeHost.start(
                bridge, PairingPrompt(this), config, cacheDir.absolutePath,
                android.os.Build.MODEL ?: "Android", HostPrefs.PORT,
            )
            if (result.startsWith("ok ")) {
                val deviceId = result.split(' ').getOrElse(1) { "" }
                // So the viewer's list of nearby computers can leave this device out.
                getSharedPreferences("nexus_prefs", MODE_PRIVATE).edit()
                    .putString(com.vectorzero.nexus.NearbyHosts.OWN_HOST_ID, deviceId).apply()
                HostState.status = HostState.Status.Running(deviceId, HostPrefs.PORT)
                notifyOngoing("Sharing a folder on port ${HostPrefs.PORT}")
            } else {
                HostState.status = HostState.Status.Failed(result.removePrefix("error ").ifBlank { "failed to start" })
                stopStatusForeground()
                stopSelf()
            }
        }
        return START_NOT_STICKY
    }

    private fun stopHost() {
        thread(name = "kithmesh-stop") {
            NativeHost.stop()
            HostState.status = HostState.Status.Stopped
            stopStatusForeground()
            stopSelf()
        }
    }

    override fun onDestroy() {
        // Android is tearing the service down (or the app was swiped away): don't leave a host
        // serving with no notification to tell the person it is.
        if (HostState.status is HostState.Status.Running) {
            NativeHost.stop()
            HostState.status = HostState.Status.Stopped
        }
        super.onDestroy()
    }

    private fun stopStatusForeground() = stopForeground(STOP_FOREGROUND_REMOVE)

    private fun notifyOngoing(text: String) =
        getSystemService(NotificationManager::class.java).notify(NOTIFICATION_ID, notification(text))

    private fun notification(text: String): Notification {
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL, "Sharing", NotificationManager.IMPORTANCE_LOW),
        )
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, HostActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val stop = PendingIntent.getService(
            this, 1, stopIntent(this), PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        return NotificationCompat.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_sys_upload)
            .setContentTitle("Kithmesh is sharing this device")
            .setContentText(text)
            .setContentIntent(open)
            .setOngoing(true)
            .addAction(0, "Stop", stop)
            .build()
    }

    companion object {
        private const val CHANNEL = "host"
        private const val NOTIFICATION_ID = 1
        const val ACTION_STOP = "com.vectorzero.nexus.host.STOP"

        fun startIntent(context: Context) = Intent(context, HostService::class.java)
        fun stopIntent(context: Context) = Intent(context, HostService::class.java).setAction(ACTION_STOP)
    }
}
