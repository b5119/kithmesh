package com.vectorzero.nexus.host

import android.Manifest
import android.content.Intent
import android.app.Activity
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.os.Bundle
import android.widget.Button
import android.provider.Settings
import android.widget.CompoundButton
import android.widget.LinearLayout
import android.widget.Switch
import android.widget.TextView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat

/**
 * "Share this device": pick one folder, start or stop sharing it. Everything
 * else (TLS, pairing, conflicts) happens in the Rust host.
 */
class HostActivity : AppCompatActivity() {

    private lateinit var folder: TextView
    private lateinit var state: TextView
    private lateinit var toggle: Button
    private lateinit var screen: Button
    private lateinit var screenState: TextView
    private lateinit var control: Switch
    private lateinit var accessibility: TextView
    private lateinit var openAccessibility: Button
    private var rendering = false

    private val pickFolder = registerForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        if (uri != null) {
            // Without this the grant ends when the app does and the host can't reopen the folder.
            contentResolver.takePersistableUriPermission(
                uri, Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION,
            )
            HostPrefs.setTree(this, uri)
            render(HostState.status)
        }
    }

    // Android's own "start recording" prompt. Each share needs a fresh answer.
    private val askCapture = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { r ->
        val data = r.data
        if (r.resultCode == Activity.RESULT_OK && data != null) {
            ContextCompat.startForegroundService(this, ScreenShareService.startIntent(this, r.resultCode, data))
        }
    }

    private val askNotifications = registerForActivityResult(ActivityResultContracts.RequestPermission()) { }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        title = "Share this device"
        val pad = (16 * resources.displayMetrics.density).toInt()
        folder = TextView(this).apply { textSize = 16f }
        state = TextView(this).apply { textSize = 14f; setPadding(0, pad, 0, pad) }
        val choose = Button(this).apply {
            text = "Choose folder"
            setOnClickListener { pickFolder.launch(HostPrefs.tree(this@HostActivity)) }
        }
        toggle = Button(this).apply { setOnClickListener { onToggle() } }
        screenState = TextView(this).apply { textSize = 14f; setPadding(0, pad, 0, pad / 2) }
        screen = Button(this).apply { setOnClickListener { onScreenToggle() } }
        control = Switch(this).apply {
            text = "Allow viewers to control this device"
            setOnCheckedChangeListener { _: CompoundButton, on: Boolean ->
                if (!rendering) ScreenShareState.setControl(on)
            }
        }
        accessibility = TextView(this).apply { textSize = 13f; setPadding(0, pad / 2, 0, pad / 2) }
        openAccessibility = Button(this).apply {
            text = "Open accessibility settings"
            setOnClickListener { startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)) }
        }
        setContentView(
            LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                setPadding(pad, pad, pad, pad)
                addView(TextView(context).apply {
                    text = "Other devices can read and change this one folder once you approve them. Nothing outside it is shared."
                    setPadding(0, 0, 0, pad)
                })
                addView(folder)
                addView(choose)
                addView(state)
                addView(toggle)
                addView(screenState)
                addView(screen)
                addView(control)
                addView(accessibility)
                addView(openAccessibility)
            },
        )
        if (!PairingPrompt.canNotify(this)) askNotifications.launch(Manifest.permission.POST_NOTIFICATIONS)
    }

    override fun onStart() {
        super.onStart()
        HostState.listener = { s -> runOnUiThread { render(s) } }
        ScreenShareState.listener = { runOnUiThread { render(HostState.status) } }
        render(HostState.status)
    }

    override fun onStop() {
        HostState.listener = null
        ScreenShareState.listener = null
        super.onStop()
    }

    private fun onToggle() {
        when (HostState.status) {
            is HostState.Status.Running, HostState.Status.Starting ->
                startService(HostService.stopIntent(this))
            else -> {
                if (HostPrefs.tree(this) == null) return
                ContextCompat.startForegroundService(this, HostService.startIntent(this))
            }
        }
    }

    private fun onScreenToggle() {
        when (ScreenShareState.status) {
            is ScreenShareState.Status.Sharing -> startService(ScreenShareService.stopIntent(this))
            else -> {
                val manager = getSystemService(MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
                askCapture.launch(manager.createScreenCaptureIntent())
            }
        }
    }

    override fun onResume() {
        super.onResume()
        // The person may have just enabled the service in system settings.
        render(HostState.status)
    }

    private fun render(status: HostState.Status) {
        rendering = true
        try {
            renderInner(status)
        } finally {
            rendering = false
        }
    }

    private fun renderInner(status: HostState.Status) {
        val tree: Uri? = HostPrefs.tree(this)
        folder.text = tree?.let { "Folder: ${it.lastPathSegment}" } ?: "No folder chosen"
        state.text = when (status) {
            HostState.Status.Stopped -> "Not sharing."
            HostState.Status.Starting -> "Starting…"
            is HostState.Status.Running ->
                "Sharing on port ${status.port}.\nDevice id ${status.deviceId.take(8)}"
            is HostState.Status.Failed -> "Could not start: ${status.message}"
        }
        toggle.text = when (status) {
            is HostState.Status.Running, HostState.Status.Starting -> "Stop sharing"
            else -> "Start sharing"
        }
        toggle.isEnabled = tree != null || status is HostState.Status.Running

        // The screen is served by the same host, so it can only be shared while the host runs.
        val sharing = ScreenShareState.status
        screenState.text = when (sharing) {
            is ScreenShareState.Status.Sharing ->
                "Showing this screen (${sharing.width}x${sharing.height}) to paired devices."
            is ScreenShareState.Status.Failed -> "Screen sharing failed: ${sharing.message}"
            ScreenShareState.Status.Stopped ->
                if (status is HostState.Status.Running) "Screen not shared." else "Start sharing first to show the screen."
        }
        screen.text = if (sharing is ScreenShareState.Status.Sharing) "Stop showing screen" else "Show this screen"
        screen.isEnabled = sharing is ScreenShareState.Status.Sharing || status is HostState.Status.Running

        // Control needs both this switch and the accessibility service (ADR 0020).
        val isSharing = sharing is ScreenShareState.Status.Sharing
        control.isEnabled = isSharing
        control.isChecked = isSharing && ScreenShareState.control
        val serviceOn = ControlService.instance != null
        accessibility.text = when {
            serviceOn -> "Accessibility service: on. Control works while the switch above is on."
            else -> "Accessibility service: off. Turn on \"Nexus\" in Accessibility settings to let a paired computer tap and type. Android requires you to do this yourself."
        }
        openAccessibility.isEnabled = !serviceOn
    }
}
