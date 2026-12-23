package com.vectorzero.nexus.host

import android.Manifest
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit

/**
 * Asks the person, with a Pair / Deny notification, whether a device may pair.
 * [approve] blocks the calling (native) thread until they answer or [TIMEOUT_SECONDS]
 * pass; no answer is a denial. Without the notification permission nothing can be
 * shown, so it denies at once rather than let a pairing wait on a prompt nobody sees.
 */
class PairingPrompt(private val context: Context) : HostApprover {

    override fun approve(deviceName: String, code: String): Boolean {
        if (!canNotify(context)) return false
        val id = nextId++
        val answer = CompletableFuture<Boolean>()
        pending[id] = answer
        val manager = context.getSystemService(NotificationManager::class.java)
        ensureChannel(manager)
        manager.notify(NOTIFICATION_BASE + id, notification(id, deviceName, code))
        return try {
            answer.get(TIMEOUT_SECONDS, TimeUnit.SECONDS)
        } catch (_: Exception) {
            false
        } finally {
            pending.remove(id)
            manager.cancel(NOTIFICATION_BASE + id)
        }
    }

    private fun notification(id: Int, deviceName: String, code: String) =
        NotificationCompat.Builder(context, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_notify_sync)
            .setContentTitle("Pair with $deviceName?")
            .setContentText("Code $code. Only pair if you started this on $deviceName.")
            .setPriority(NotificationCompat.PRIORITY_HIGH)
            .setCategory(NotificationCompat.CATEGORY_CALL)
            .setTimeoutAfter(TIMEOUT_SECONDS * 1000)
            .setOngoing(true)
            .addAction(0, "Deny", reply(id, false))
            .addAction(0, "Pair", reply(id, true))
            .build()

    private fun reply(id: Int, yes: Boolean): PendingIntent {
        val intent = Intent(context, Receiver::class.java)
            .putExtra(EXTRA_ID, id)
            .putExtra(EXTRA_ANSWER, yes)
        // A distinct request code per (id, answer), or the two actions collapse into one.
        return PendingIntent.getBroadcast(
            context, id * 2 + (if (yes) 1 else 0), intent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
    }

    /** Receives the tap on Pair or Deny. */
    class Receiver : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            val id = intent.getIntExtra(EXTRA_ID, -1)
            val yes = intent.getBooleanExtra(EXTRA_ANSWER, false)
            // Logged so a host log can show that a person (not a bug) answered.
            Log.i(TAG, "pairing request $id answered ${if (yes) "Pair" else "Deny"} from the notification")
            pending[id]?.complete(yes)
        }
    }

    companion object {
        private const val TAG = "KithmeshPairing"
        const val TIMEOUT_SECONDS = 60L
        private const val CHANNEL = "pairing"
        private const val NOTIFICATION_BASE = 1000
        private const val EXTRA_ID = "id"
        private const val EXTRA_ANSWER = "answer"
        private val pending = java.util.concurrent.ConcurrentHashMap<Int, CompletableFuture<Boolean>>()

        @Volatile private var nextId = 1

        fun canNotify(context: Context): Boolean =
            android.os.Build.VERSION.SDK_INT < 33 ||
                ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS) ==
                PackageManager.PERMISSION_GRANTED

        fun ensureChannel(manager: NotificationManager) {
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL, "Pairing requests", NotificationManager.IMPORTANCE_HIGH),
            )
        }
    }
}
