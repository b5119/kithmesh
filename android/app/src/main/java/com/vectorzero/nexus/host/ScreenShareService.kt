package com.vectorzero.nexus.host

import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import androidx.core.app.NotificationCompat
import kotlin.concurrent.thread

/**
 * Shows this device's screen to paired laptops (ADR 0019). Captures it with MediaProjection into a
 * hardware H.264 encoder and pushes every buffer to the Rust host, which serves it as
 * `StreamService`. Started only from the "Share screen" button, after Android's own consent
 * prompt, and it keeps a notification with Stop for as long as it runs.
 */
class ScreenShareService : Service() {

    private var projection: MediaProjection? = null
    private var display: VirtualDisplay? = null
    private var encoder: MediaCodec? = null
    private var drain: Thread? = null
    private var pump: Thread? = null
    @Volatile private var running = false

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopSharing()
            return START_NOT_STICKY
        }
        val data = intent?.getParcelableExtra<Intent>(EXTRA_DATA)
        val resultCode = intent?.getIntExtra(EXTRA_RESULT_CODE, Activity.RESULT_CANCELED)
        if (data == null || resultCode != Activity.RESULT_OK) {
            ScreenShareState.set(ScreenShareState.Status.Failed("Screen sharing was not allowed"))
            stopSelf()
            return START_NOT_STICKY
        }
        // Android 14 wants the foreground service up before the projection is used.
        startForeground(NOTIFICATION_ID, notification(), ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)
        try {
            begin(resultCode, data)
        } catch (e: Exception) {
            ScreenShareState.set(ScreenShareState.Status.Failed(e.message ?: e.javaClass.simpleName))
            cleanup()
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
        }
        return START_NOT_STICKY
    }

    private fun begin(resultCode: Int, data: Intent) {
        val metrics = resources.displayMetrics
        val (w, h) = encodedSize(metrics.widthPixels, metrics.heightPixels)

        val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            setInteger(MediaFormat.KEY_BIT_RATE, BIT_RATE)
            setInteger(MediaFormat.KEY_FRAME_RATE, FPS)
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, KEYFRAME_SECONDS)
            setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR)
            // A still screen produces no frames; repeat the last one so a viewer is never starved.
            setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 500_000L)
        }
        val codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        val surface = codec.createInputSurface()
        codec.start()
        encoder = codec

        val manager = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        val mp = manager.getMediaProjection(resultCode, data)
        // Required before createVirtualDisplay on Android 14.
        mp.registerCallback(object : MediaProjection.Callback() {
            override fun onStop() = stopSharing()
        }, Handler(Looper.getMainLooper()))
        projection = mp
        display = mp.createVirtualDisplay(
            "kithmesh-share", w, h, metrics.densityDpi,
            DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, surface, null, null,
        )

        running = true
        NativeHost.setSharing(true)
        ScreenShareState.setControl(false)
        ScreenShareState.controlChanged = { refreshNotification() }
        ScreenShareState.set(ScreenShareState.Status.Sharing(w, h))
        drain = thread(name = "kithmesh-encode") { drainLoop(codec, w, h) }
        pump = thread(name = "kithmesh-input") { inputLoop(w, h) }
    }

    /**
     * Hands a viewer's input to the accessibility service. Rust drops it unless the owner has
     * allowed control, so this loop is idle on a view-only share.
     */
    private fun inputLoop(encW: Int, encH: Int) {
        val interpreter = InputInterpreter()
        while (running) {
            val ev = NativeHost.nextInput(200) ?: continue
            val service = ControlService.instance ?: continue
            val action = interpreter.interpret(ev) ?: continue
            val real = resources.displayMetrics
            service.perform(action, real.widthPixels.toFloat() / encW, real.heightPixels.toFloat() / encH)
        }
    }

    private fun drainLoop(codec: MediaCodec, w: Int, h: Int) {
        val info = MediaCodec.BufferInfo()
        while (running) {
            val index = try {
                codec.dequeueOutputBuffer(info, 100_000L)
            } catch (e: IllegalStateException) {
                return
            }
            if (index < 0) continue
            val buf = codec.getOutputBuffer(index)
            if (buf != null && info.size > 0) {
                buf.position(info.offset)
                buf.limit(info.offset + info.size)
                val bytes = ByteArray(info.size).also { buf.get(it) }
                when {
                    info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0 -> NativeHost.pushConfig(bytes)
                    else -> NativeHost.pushFrame(
                        bytes, info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0,
                        w, h, info.presentationTimeUs / 1000,
                    )
                }
            }
            try {
                codec.releaseOutputBuffer(index, false)
            } catch (e: IllegalStateException) {
                return
            }
        }
    }

    private fun stopSharing() {
        cleanup()
        ScreenShareState.set(ScreenShareState.Status.Stopped)
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    private fun cleanup() {
        running = false
        NativeHost.setSharing(false)
        runCatching { display?.release() }
        runCatching { projection?.stop() }
        runCatching { drain?.join(500) }
        runCatching { pump?.join(500) }
        ScreenShareState.setControl(false)
        runCatching { encoder?.stop() }
        runCatching { encoder?.release() }
        display = null
        projection = null
        encoder = null
        drain = null
        pump = null
    }

    override fun onDestroy() {
        if (running) {
            cleanup()
            ScreenShareState.set(ScreenShareState.Status.Stopped)
        }
        super.onDestroy()
    }

    private fun refreshNotification() =
        getSystemService(NotificationManager::class.java).notify(NOTIFICATION_ID, notification())

    private fun notification(): Notification {
        getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel(CHANNEL, "Screen sharing", NotificationManager.IMPORTANCE_LOW),
        )
        val stop = PendingIntent.getService(
            this, 2, stopIntent(this), PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val open = PendingIntent.getActivity(
            this, 3, Intent(this, HostActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        return NotificationCompat.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_sys_upload)
            .setContentTitle("Kithmesh is showing this screen")
            .setContentText(
                if (ScreenShareState.control) "Paired devices can watch it AND control it. Tap Stop to end."
                else "Paired devices can watch it. Tap Stop to end.",
            )
            .setContentIntent(open)
            .setOngoing(true)
            .addAction(0, "Stop", stop)
            .build()
    }

    companion object {
        private const val CHANNEL = "screen"
        private const val NOTIFICATION_ID = 2
        const val ACTION_STOP = "com.vectorzero.nexus.host.STOP_SCREEN"
        private const val EXTRA_RESULT_CODE = "resultCode"
        private const val EXTRA_DATA = "data"
        const val FPS = 30
        const val KEYFRAME_SECONDS = 2
        const val BIT_RATE = 4_000_000
        private const val MAX_EDGE = 1280

        fun startIntent(context: Context, resultCode: Int, data: Intent) =
            Intent(context, ScreenShareService::class.java)
                .putExtra(EXTRA_RESULT_CODE, resultCode)
                .putExtra(EXTRA_DATA, data)

        fun stopIntent(context: Context) =
            Intent(context, ScreenShareService::class.java).setAction(ACTION_STOP)

        /**
         * The encoded size: the screen scaled so its longer edge is at most [MAX_EDGE], both sides
         * even (H.264 needs it) and at least 2.
         */
        fun encodedSize(width: Int, height: Int): Pair<Int, Int> {
            val scale = minOf(1.0, MAX_EDGE.toDouble() / maxOf(width, height, 1))
            fun even(v: Int) = maxOf(2, (v * scale).toInt() / 2 * 2)
            return even(width) to even(height)
        }
    }
}

/** What the screen share is doing, for the Share screen button. */
object ScreenShareState {
    sealed class Status {
        object Stopped : Status()
        data class Sharing(val width: Int, val height: Int) : Status()
        data class Failed(val message: String) : Status()
    }

    @Volatile var status: Status = Status.Stopped
        private set

    @Volatile var listener: ((Status) -> Unit)? = null

    /** Whether the owner has allowed viewers to control the device. Off at the start of every share. */
    @Volatile var control: Boolean = false
        private set

    @Volatile var controlChanged: (() -> Unit)? = null

    fun setControl(allowed: Boolean) {
        if (control == allowed) return
        control = allowed
        NativeHost.setControl(allowed)
        controlChanged?.invoke()
    }

    fun set(s: Status) {
        status = s
        listener?.invoke(s)
    }
}
