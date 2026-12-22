package com.vectorzero.nexus.host

import android.Manifest
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.widget.Button
import android.widget.LinearLayout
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
            },
        )
        if (!PairingPrompt.canNotify(this)) askNotifications.launch(Manifest.permission.POST_NOTIFICATIONS)
    }

    override fun onStart() {
        super.onStart()
        HostState.listener = { s -> runOnUiThread { render(s) } }
        render(HostState.status)
    }

    override fun onStop() {
        HostState.listener = null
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

    private fun render(status: HostState.Status) {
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
    }
}
