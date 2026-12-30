package com.vectorzero.nexus.transfer

import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.provider.OpenableColumns
import android.view.Gravity
import android.view.View
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.lifecycle.lifecycleScope
import com.google.android.material.appbar.MaterialToolbar
import com.google.android.material.progressindicator.LinearProgressIndicator
import com.vectorzero.nexus.HostStore
import com.vectorzero.nexus.NearbyHost
import com.vectorzero.nexus.NearbyHosts
import com.vectorzero.nexus.PairFlow
import com.vectorzero.nexus.PairedHost
import com.vectorzero.nexus.R
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * "Send to a computer": the one-step way in, and the target of Android's Share sheet.
 *
 * Pick (or share) files, tap a computer. If it has never been paired, the computer first asks
 * its owner to approve this phone (a short code is shown on both screens) and nothing moves until
 * they do. Then you choose the folder on the computer (it remembers your last one) and the files go.
 */
class SendActivity : AppCompatActivity() {

    private lateinit var nearby: NearbyHosts
    private lateinit var summary: TextView
    private lateinit var list: LinearLayout
    private lateinit var status: TextView
    private lateinit var busy: LinearProgressIndicator
    private var files: List<Uri> = emptyList()
    private var working = false
    private var target: PairedHost? = null

    private val pickFiles = registerForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
        if (uris.isEmpty()) finish() else setFiles(uris)
    }
    private val chooseFolder = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { r ->
        val dir = r.data?.getStringExtra(RemoteBrowserActivity.EXTRA_PATH)
        val host = target
        if (dir == null || host == null) { working = false; status.text = ""; return@registerForActivityResult }
        getSharedPreferences("nexus_prefs", MODE_PRIVATE).edit().putString("last_dir_${host.id}", dir).apply()
        for (u in files) try { contentResolver.takePersistableUriPermission(u, Intent.FLAG_GRANT_READ_URI_PERMISSION) } catch (_: Exception) {}
        TransferService.start(this, TransferJob.Send(host.id, dir, files, isTree = false))
        startActivity(Intent(this, TransferActivity::class.java).putExtra(TransferActivity.EXTRA_HOST_ID, host.id))
        finish()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val root = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        root.addView(MaterialToolbar(this).apply {
            title = "Send to a computer"
            setNavigationIcon(R.drawable.ic_arrow_back)
            setNavigationOnClickListener { finish() }
        })
        busy = LinearProgressIndicator(this).apply { isIndeterminate = true; visibility = View.INVISIBLE }
        root.addView(busy)
        val body = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        summary = TextView(this).apply {
            textSize = 15f
            setPadding(dp(20), dp(16), dp(20), dp(8))
            setTextColor(color(com.google.android.material.R.attr.colorOnSurface))
        }
        body.addView(summary)
        body.addView(TextView(this).apply {
            text = "Choose a computer"
            textSize = 13f
            setPadding(dp(20), dp(8), dp(20), dp(4))
            setTextColor(color(com.google.android.material.R.attr.colorPrimary))
        })
        list = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        body.addView(list)
        status = TextView(this).apply {
            textSize = 15f
            gravity = Gravity.CENTER
            setPadding(dp(24), dp(24), dp(24), dp(24))
            setTextColor(color(com.google.android.material.R.attr.colorOnSurface))
        }
        body.addView(status)
        root.addView(ScrollView(this).apply { addView(body) }, LinearLayout.LayoutParams(-1, 0, 1f))
        setContentView(root)
        androidx.core.view.ViewCompat.setOnApplyWindowInsetsListener(root) { v, insets ->
            val b = insets.getInsets(androidx.core.view.WindowInsetsCompat.Type.systemBars())
            v.setPadding(b.left, b.top, b.right, b.bottom); insets
        }

        nearby = NearbyHosts(this) { show(it) }
        files = sharedUris(intent)
        if (files.isNotEmpty()) setFiles(files) else { summary.text = "Pick what to send…"; pickFiles.launch(arrayOf("*/*")) }
    }

    override fun onStart() { super.onStart(); nearby.start() }
    override fun onStop() { nearby.stop(); super.onStop() }

    @Suppress("DEPRECATION")
    private fun sharedUris(i: Intent): List<Uri> = when (i.action) {
        Intent.ACTION_SEND -> listOfNotNull(i.getParcelableExtra<Uri>(Intent.EXTRA_STREAM))
        Intent.ACTION_SEND_MULTIPLE -> i.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM).orEmpty()
        else -> emptyList()
    }

    private fun setFiles(uris: List<Uri>) {
        files = uris
        var total = 0L
        for (u in uris) contentResolver.query(u, arrayOf(OpenableColumns.SIZE), null, null, null)?.use {
            if (it.moveToFirst() && !it.isNull(0)) total += it.getLong(0)
        }
        summary.text = "${uris.size} file${if (uris.size == 1) "" else "s"}  ·  ${humanSize(total)}"
    }

    private var lastNearby: List<NearbyHost> = emptyList()

    private fun show(hosts: List<NearbyHost>) {
        lastNearby = hosts
        val paired = HostStore.loadHosts(this).map { it.hostDeviceId }.toSet()
        list.removeAllViews()
        if (hosts.isEmpty()) {
            list.addView(TextView(this).apply {
                text = "Looking for computers on this Wi-Fi…\nMake sure Nexus is running on the computer."
                setPadding(dp(20), dp(12), dp(20), dp(12))
                setTextColor(color(com.google.android.material.R.attr.colorOnSurfaceVariant))
            })
            return
        }
        for (h in hosts.sortedByDescending { it.deviceId in paired }) {
            val isPaired = h.deviceId in paired
            list.addView(actionRow(
                R.drawable.ic_screen, h.name,
                if (isPaired) "Paired — tap to send" else "First time: the computer will ask you to approve",
            ) { if (!working) go(h, isPaired) })
        }
    }

    private fun go(h: NearbyHost, isPaired: Boolean) {
        working = true
        busy.visibility = View.VISIBLE
        lifecycleScope.launch {
            try {
                val host = if (isPaired) {
                    HostStore.loadHosts(this@SendActivity).first { it.hostDeviceId == h.deviceId }
                } else {
                    PairFlow.pair(
                        this@SendActivity, h, deviceId(),
                        onStatus = { status.textSize = 15f; status.text = it },
                        onCode = {
                            status.textSize = 22f
                            status.text = "Approve on ${h.name} if it shows this code:\n\n$it\n\nNothing is sent until you do."
                        },
                    )
                }
                target = host
                status.text = ""
                val last = getSharedPreferences("nexus_prefs", MODE_PRIVATE).getString("last_dir_${host.id}", "/") ?: "/"
                chooseFolder.launch(Intent(this@SendActivity, RemoteBrowserActivity::class.java)
                    .putExtra(RemoteBrowserActivity.EXTRA_HOST_ID, host.id)
                    .putExtra(RemoteBrowserActivity.EXTRA_MODE, RemoteBrowserActivity.MODE_FOLDER)
                    .putExtra(RemoteBrowserActivity.EXTRA_START, last))
            } catch (e: kotlinx.coroutines.CancellationException) {
                throw e
            } catch (e: Exception) {
                working = false
                status.textSize = 15f
                android.util.Log.w("NexusSend", "send failed", e)
                val root = generateSequence<Throwable>(e) { it.cause }.last()
                val why = when {
                    io.grpc.Status.fromThrowable(e).code == io.grpc.Status.Code.UNAVAILABLE ->
                        "could not reach ${h.name}. Check that both are on the same Wi-Fi, then tap it again."
                    else -> e.message ?: root.message ?: e.javaClass.simpleName
                }
                status.text = "Not sent: $why"
            } finally {
                busy.visibility = View.INVISIBLE
            }
        }
    }
}
