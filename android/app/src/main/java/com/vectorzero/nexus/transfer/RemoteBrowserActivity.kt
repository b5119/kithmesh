package com.vectorzero.nexus.transfer

import android.content.Intent
import android.os.Bundle
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.BaseAdapter
import android.widget.Button
import android.widget.CheckBox
import android.widget.EditText
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ListView
import android.widget.ProgressBar
import android.widget.TextView
import android.widget.Toast
import androidx.activity.OnBackPressedCallback
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.lifecycle.lifecycleScope
import com.google.android.material.appbar.MaterialToolbar
import com.vectorzero.nexus.HostStore
import com.vectorzero.nexus.R
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import nexus.fs.v1.FileServiceOuterClass.FileEntry

/**
 * Browse a paired computer's shared folders.
 *
 * Mode [MODE_FOLDER]: pick the folder files will be sent to (tap folders to go in, "New folder" to make one).
 * Mode [MODE_ITEMS]: tick the files and folders to fetch.
 */
class RemoteBrowserActivity : AppCompatActivity() {

    private lateinit var client: TransferClient
    private lateinit var list: ListView
    private lateinit var pathView: TextView
    private lateinit var progress: ProgressBar
    private lateinit var empty: TextView
    private lateinit var primary: Button
    private lateinit var newFolder: Button
    private val adapter = Rows()
    private var entries: List<FileEntry> = emptyList()
    private val selected = LinkedHashSet<String>()
    private var path = "/"
    private lateinit var mode: String

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        mode = intent.getStringExtra(EXTRA_MODE) ?: MODE_FOLDER
        val host = HostStore.loadHosts(this).firstOrNull { it.id == intent.getStringExtra(EXTRA_HOST_ID) }
        if (host == null) { finish(); return }
        client = TransferClient(host, deviceId())

        val root = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        val bar = MaterialToolbar(this).apply {
            title = if (mode == MODE_FOLDER) "Choose where to put them" else "Choose what to get"
            subtitle = host.name
            setNavigationIcon(R.drawable.ic_arrow_back)
            setNavigationOnClickListener { onBackPressedDispatcher.onBackPressed() }
        }
        root.addView(bar)
        pathView = TextView(this).apply {
            textSize = 13f
            setPadding(dp(20), dp(8), dp(20), dp(8))
            setTextColor(color(com.google.android.material.R.attr.colorOnSurfaceVariant))
            setBackgroundColor(color(com.google.android.material.R.attr.colorSurfaceVariant))
        }
        root.addView(pathView)
        progress = ProgressBar(this, null, android.R.attr.progressBarStyleHorizontal).apply { isIndeterminate = true; visibility = View.INVISIBLE }
        root.addView(progress, LinearLayout.LayoutParams(-1, dp(3)))
        val frame = android.widget.FrameLayout(this)
        list = ListView(this).apply { adapter = this@RemoteBrowserActivity.adapter; divider = null }
        empty = TextView(this).apply {
            text = "This folder is empty"; gravity = Gravity.CENTER; visibility = View.GONE
            setTextColor(color(com.google.android.material.R.attr.colorOnSurfaceVariant))
        }
        frame.addView(list); frame.addView(empty)
        root.addView(frame, LinearLayout.LayoutParams(-1, 0, 1f))

        val buttons = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(16), dp(10), dp(16), dp(10))
            setBackgroundColor(color(com.google.android.material.R.attr.colorSurface))
            elevation = dp(8).toFloat()
        }
        newFolder = Button(this, null, com.google.android.material.R.attr.materialButtonOutlinedStyle).apply {
            text = "New folder"
            setOnClickListener { askNewFolder() }
            visibility = if (mode == MODE_FOLDER) View.VISIBLE else View.GONE
        }
        primary = Button(this).apply { setOnClickListener { finishPicking() } }
        buttons.addView(newFolder, LinearLayout.LayoutParams(0, -2, 1f).apply { marginEnd = dp(12) })
        buttons.addView(primary, LinearLayout.LayoutParams(0, -2, 1.4f))
        root.addView(buttons)
        setContentView(root)
        androidx.core.view.ViewCompat.setOnApplyWindowInsetsListener(root) { v, insets ->
            val b = insets.getInsets(androidx.core.view.WindowInsetsCompat.Type.systemBars())
            v.setPadding(b.left, b.top, b.right, b.bottom); insets
        }

        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                if (path != "/") open(path.trimEnd('/').substringBeforeLast('/', "").ifEmpty { "/" }) else finish()
            }
        })
        val start = intent.getStringExtra(EXTRA_START) ?: "/"
        // Open where the user last sent things, but fall back to the top if that folder is gone.
        lifecycleScope.launch {
            val ok = start == "/" || try { withContext(Dispatchers.IO) { client.list(start) }; true } catch (e: Exception) { false }
            open(if (ok) start else "/")
        }
    }

    override fun onDestroy() {
        if (::client.isInitialized) client.close()
        super.onDestroy()
    }

    private fun open(target: String) {
        progress.visibility = View.VISIBLE
        lifecycleScope.launch {
            try {
                val found = withContext(Dispatchers.IO) { client.list(target) }
                path = target
                entries = if (mode == MODE_FOLDER) found.filter { it.isDir } else found
                adapter.notifyDataSetChanged()
                empty.visibility = if (entries.isEmpty()) View.VISIBLE else View.GONE
                empty.text = if (mode == MODE_FOLDER) "No folders here — you can send files straight into this one" else "This folder is empty"
                pathView.text = "Computer  ›  " + target.trim('/').replace("/", "  ›  ").ifEmpty { "shared folder" }
                refreshButtons()
            } catch (e: Exception) {
                Toast.makeText(this@RemoteBrowserActivity, "Could not open the folder: ${e.message}", Toast.LENGTH_LONG).show()
            } finally {
                progress.visibility = View.INVISIBLE
            }
        }
    }

    private fun refreshButtons() {
        if (mode == MODE_FOLDER) {
            primary.text = "Send here"
            primary.isEnabled = true
        } else {
            primary.text = if (selected.isEmpty()) "Pick files to get" else "Get ${selected.size} selected"
            primary.isEnabled = selected.isNotEmpty()
        }
    }

    private fun finishPicking() {
        val out = Intent()
        if (mode == MODE_FOLDER) out.putExtra(EXTRA_PATH, path)
        else out.putExtra(EXTRA_PATHS, selected.toTypedArray())
        setResult(RESULT_OK, out)
        finish()
    }

    private fun askNewFolder() {
        val input = EditText(this).apply { hint = "Folder name"; setSingleLine() }
        val box = android.widget.FrameLayout(this).apply { setPadding(dp(24), dp(8), dp(24), 0); addView(input) }
        AlertDialog.Builder(this).setTitle("New folder here").setView(box)
            .setPositiveButton("Create") { _, _ ->
                val name = input.text.toString().trim().trim('/')
                if (name.isEmpty() || name == "." || name == ".." || '/' in name) {
                    Toast.makeText(this, "That name will not work", Toast.LENGTH_SHORT).show(); return@setPositiveButton
                }
                val target = if (path == "/") "/$name" else "$path/$name"
                lifecycleScope.launch {
                    try { withContext(Dispatchers.IO) { client.mkdirs(target) }; open(target) }
                    catch (e: Exception) { Toast.makeText(this@RemoteBrowserActivity, "Could not create it: ${e.message}", Toast.LENGTH_LONG).show() }
                }
            }.setNegativeButton("Cancel", null).show()
    }

    private fun child(name: String) = if (path == "/") "/$name" else "$path/$name"

    private inner class Rows : BaseAdapter() {
        override fun getCount() = entries.size
        override fun getItem(i: Int) = entries[i]
        override fun getItemId(i: Int) = i.toLong()
        override fun getView(i: Int, convert: View?, parent: ViewGroup): View {
            val e = entries[i]
            val full = child(e.name)
            val row = LinearLayout(this@RemoteBrowserActivity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding(dp(16), dp(12), dp(16), dp(12))
                val tv = android.util.TypedValue()
                theme.resolveAttribute(android.R.attr.selectableItemBackground, tv, true)
                setBackgroundResource(tv.resourceId)
            }
            if (mode == MODE_ITEMS) {
                row.addView(CheckBox(this@RemoteBrowserActivity).apply {
                    isChecked = full in selected
                    setOnClickListener { toggle(full, isChecked) }
                })
            }
            row.addView(ImageView(this@RemoteBrowserActivity).apply {
                setImageResource(if (e.isDir) R.drawable.ic_folder else R.drawable.ic_file)
                setColorFilter(color(com.google.android.material.R.attr.colorPrimary))
            }, LinearLayout.LayoutParams(dp(24), dp(24)).apply { marginStart = dp(8); marginEnd = dp(16) })
            val text = LinearLayout(this@RemoteBrowserActivity).apply { orientation = LinearLayout.VERTICAL }
            text.addView(TextView(this@RemoteBrowserActivity).apply { this.text = e.name; textSize = 16f; maxLines = 1; ellipsize = android.text.TextUtils.TruncateAt.MIDDLE })
            if (!e.isDir) text.addView(TextView(this@RemoteBrowserActivity).apply { this.text = humanSize(e.sizeBytes); textSize = 12f; setTextColor(color(com.google.android.material.R.attr.colorOnSurfaceVariant)) })
            row.addView(text, LinearLayout.LayoutParams(0, -2, 1f))
            row.setOnClickListener {
                when {
                    e.isDir -> open(full)
                    mode == MODE_ITEMS -> toggle(full, full !in selected)
                }
            }
            return row
        }
    }

    private fun toggle(full: String, on: Boolean) {
        if (on) selected.add(full) else selected.remove(full)
        adapter.notifyDataSetChanged()
        refreshButtons()
    }

    companion object {
        const val EXTRA_HOST_ID = "host_id"
        const val EXTRA_MODE = "mode"
        const val EXTRA_START = "start"
        const val EXTRA_PATH = "path"
        const val EXTRA_PATHS = "paths"
        const val MODE_FOLDER = "folder"
        const val MODE_ITEMS = "items"
    }
}
