package com.vectorzero.nexus.transfer

import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.view.View
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import com.google.android.material.appbar.MaterialToolbar
import com.google.android.material.progressindicator.LinearProgressIndicator
import com.vectorzero.nexus.HostStore
import com.vectorzero.nexus.R

/**
 * Move files between this phone and a paired computer. Both directions let you choose the folder at
 * both ends: you pick on the phone with the system picker and on the computer with its folder browser.
 */
class TransferActivity : AppCompatActivity() {

    private lateinit var hostId: String
    private lateinit var status: TextView
    private lateinit var detail: TextView
    private lateinit var bar: LinearProgressIndicator
    private lateinit var cancel: Button
    private lateinit var actions: LinearLayout
    private lateinit var log: TextView

    // Steps are chained: pick on one side, then choose the other.
    private var pickedSources: List<Uri> = emptyList()
    private var pickedIsTree = false
    private var pickedRemote: List<String> = emptyList()

    private val pickFiles = registerForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
        if (uris.isNotEmpty()) { pickedSources = uris; pickedIsTree = false; chooseComputerFolder() }
    }
    private val pickFolder = registerForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        if (uri != null) { pickedSources = listOf(uri); pickedIsTree = true; chooseComputerFolder() }
    }
    private val pickDestOnComputer = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { r ->
        val dir = r.data?.getStringExtra(RemoteBrowserActivity.EXTRA_PATH) ?: return@registerForActivityResult
        keep(pickedSources)
        begin(TransferJob.Send(hostId, dir, pickedSources, pickedIsTree))
    }
    private val pickItemsOnComputer = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { r ->
        val paths = r.data?.getStringArrayExtra(RemoteBrowserActivity.EXTRA_PATHS) ?: return@registerForActivityResult
        pickedRemote = paths.toList()
        pickPhoneFolder.launch(null)
    }
    private val pickPhoneFolder = registerForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        if (uri != null) { keep(listOf(uri), write = true); begin(TransferJob.Get(hostId, pickedRemote, uri)) }
    }

    private val listener: (TransferState.Snapshot) -> Unit = { render(it) }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val host = HostStore.loadHosts(this).firstOrNull { it.id == intent.getStringExtra(EXTRA_HOST_ID) }
        if (host == null) { finish(); return }
        hostId = host.id

        val root = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        root.addView(MaterialToolbar(this).apply {
            title = "Transfer files"; subtitle = host.name
            setNavigationIcon(R.drawable.ic_arrow_back)
            setNavigationOnClickListener { finish() }
        })
        actions = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(0, dp(8), 0, dp(8)) }
        actions.addView(actionRow(R.drawable.ic_upload, "Send files to the computer", "Pick files on this phone, then choose the folder on the computer") {
            pickFiles.launch(arrayOf("*/*"))
        })
        actions.addView(actionRow(R.drawable.ic_new_folder, "Send a whole folder", "Pick a folder on this phone; its contents keep their layout") {
            pickFolder.launch(null)
        })
        actions.addView(actionRow(R.drawable.ic_download, "Get files from the computer", "Tick files or folders on the computer, then choose where on the phone") {
            pickItemsOnComputer.launch(Intent(this, RemoteBrowserActivity::class.java)
                .putExtra(RemoteBrowserActivity.EXTRA_HOST_ID, hostId)
                .putExtra(RemoteBrowserActivity.EXTRA_MODE, RemoteBrowserActivity.MODE_ITEMS))
        })
        root.addView(actions)

        val card = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(16), dp(20), dp(16))
            visibility = View.GONE
            tag = "card"
        }
        status = TextView(this).apply { textSize = 17f }
        detail = TextView(this).apply { textSize = 13f; setTextColor(color(com.google.android.material.R.attr.colorOnSurfaceVariant)) }
        bar = LinearProgressIndicator(this).apply { max = 1000; trackCornerRadius = dp(4); trackThickness = dp(8) }
        cancel = Button(this, null, com.google.android.material.R.attr.materialButtonOutlinedStyle).apply {
            text = "Cancel"; setOnClickListener { TransferService.cancel(this@TransferActivity) }
        }
        log = TextView(this).apply { textSize = 13f; setPadding(0, dp(12), 0, 0) }
        card.addView(status); card.addView(bar, LinearLayout.LayoutParams(-1, -2).apply { topMargin = dp(10); bottomMargin = dp(8) })
        card.addView(detail); card.addView(cancel, LinearLayout.LayoutParams(-2, -2).apply { topMargin = dp(12) }); card.addView(log)
        root.addView(ScrollView(this).apply { addView(card) }, LinearLayout.LayoutParams(-1, 0, 1f))
        setContentView(root)
        androidx.core.view.ViewCompat.setOnApplyWindowInsetsListener(root) { v, insets ->
            val b = insets.getInsets(androidx.core.view.WindowInsetsCompat.Type.systemBars())
            v.setPadding(b.left, b.top, b.right, b.bottom); insets
        }
        this.card = card
    }

    private lateinit var card: View

    override fun onStart() { super.onStart(); TransferState.listen(listener) }
    override fun onStop() { TransferState.unlisten(listener); super.onStop() }

    private fun chooseComputerFolder() {
        pickDestOnComputer.launch(Intent(this, RemoteBrowserActivity::class.java)
            .putExtra(RemoteBrowserActivity.EXTRA_HOST_ID, hostId)
            .putExtra(RemoteBrowserActivity.EXTRA_MODE, RemoteBrowserActivity.MODE_FOLDER))
    }

    private fun begin(job: TransferJob) {
        if (TransferState.current.running) {
            android.widget.Toast.makeText(this, "A transfer is already running", android.widget.Toast.LENGTH_SHORT).show()
            return
        }
        TransferService.start(this, job)
    }

    private fun keep(uris: List<Uri>, write: Boolean = false) {
        val flags = Intent.FLAG_GRANT_READ_URI_PERMISSION or (if (write) Intent.FLAG_GRANT_WRITE_URI_PERMISSION else 0)
        for (u in uris) try { contentResolver.takePersistableUriPermission(u, flags) } catch (_: Exception) {}
    }

    private fun render(s: TransferState.Snapshot) {
        val active = s.running || s.finished
        card.visibility = if (active) View.VISIBLE else View.GONE
        if (!active) return
        actions.alpha = if (s.running) 0.4f else 1f
        for (i in 0 until actions.childCount) actions.getChildAt(i).isEnabled = !s.running
        cancel.visibility = if (s.running) View.VISIBLE else View.GONE
        val frac = if (s.totalBytes > 0) (s.doneBytes * 1000 / s.totalBytes).toInt() else 0
        bar.setProgressCompat(if (s.finished && s.failures.isEmpty() && !s.cancelled) 1000 else frac, true)
        status.text = when {
            s.running -> s.title
            s.cancelled -> "Cancelled"
            s.failures.isNotEmpty() -> "Finished with problems"
            else -> "Done — ${s.doneFiles} file${if (s.doneFiles == 1) "" else "s"} moved"
        }
        val speed = if (s.bytesPerSecond > 0) "  ·  ${humanSize(s.bytesPerSecond)}/s" else ""
        val eta = if (s.running && s.bytesPerSecond > 0 && s.totalBytes > s.doneBytes)
            "  ·  ${humanTime((s.totalBytes - s.doneBytes) / s.bytesPerSecond)} left" else ""
        detail.text = "${humanSize(s.doneBytes)} of ${humanSize(s.totalBytes)}  ·  ${s.doneFiles} of ${s.totalFiles} files$speed$eta"
        val lines = s.failures.map { "✗ $it" } + s.notes.map { "• $it" }
        log.text = lines.takeLast(8).joinToString("\n")
        log.visibility = if (lines.isEmpty()) View.GONE else View.VISIBLE
    }

    companion object {
        const val EXTRA_HOST_ID = "host_id"
    }
}
