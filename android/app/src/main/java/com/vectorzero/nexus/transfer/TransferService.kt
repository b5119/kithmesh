package com.vectorzero.nexus.transfer

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.Uri
import android.os.IBinder
import android.provider.DocumentsContract
import android.provider.OpenableColumns
import android.util.Log
import android.webkit.MimeTypeMap
import androidx.core.app.NotificationCompat
import com.vectorzero.nexus.HostStore
import com.vectorzero.nexus.PairedHost
import com.vectorzero.nexus.R
import java.io.IOException
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

/**
 * Moves files between this phone and a paired computer, in the foreground so Android keeps it alive
 * with the screen off. Up to [PARALLEL] files go at once; they share one connection.
 */
class TransferService : Service() {

    private var worker: Thread? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_CANCEL) {
            TransferState.cancelRequested = true
            return START_NOT_STICKY
        }
        val job = TransferState.pending
        if (job == null || worker?.isAlive == true) {
            if (worker?.isAlive != true) stopSelf()
            return START_NOT_STICKY
        }
        TransferState.pending = null
        TransferState.cancelRequested = false
        startForegroundNow()
        worker = Thread({ run(job) }, "transfer").also { it.start() }
        return START_NOT_STICKY
    }

    private fun startForegroundNow() {
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL, "File transfers", NotificationManager.IMPORTANCE_LOW)
        )
        startForeground(
            NOTIF_ID, notification("Preparing transfer…", 0, 0),
            ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
        )
    }

    private fun notification(text: String, done: Long, total: Long): Notification {
        val cancel = android.app.PendingIntent.getService(
            this, 0, Intent(this, TransferService::class.java).setAction(ACTION_CANCEL),
            android.app.PendingIntent.FLAG_IMMUTABLE,
        )
        return NotificationCompat.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_sys_upload)
            .setContentTitle("Transferring files")
            .setContentText(text)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setProgress(1000, if (total > 0) (done * 1000 / total).toInt() else 0, total <= 0)
            .addAction(0, "Cancel", cancel)
            .build()
    }

    private fun run(job: TransferJob) {
        val host = HostStore.loadHosts(this).firstOrNull { it.id == job.hostId }
        if (host == null) {
            TransferState.update { it.copy(running = false, finished = true, failures = listOf("That computer is no longer paired")) }
            stopSelf()
            return
        }
        val deviceId = deviceId()
        val title = if (job is TransferJob.Send) "Sending to ${host.name}" else "Getting from ${host.name}"
        TransferState.update { TransferState.Snapshot(running = true, title = title) }
        try {
            TransferClient(host, deviceId).use { client ->
                when (job) {
                    is TransferJob.Send -> send(client, job)
                    is TransferJob.Get -> get(client, job)
                }
            }
        } catch (e: Exception) {
            Log.w(TAG, "transfer failed", e)
            TransferState.update { it.copy(failures = it.failures + "Stopped: ${e.message ?: e.javaClass.simpleName}") }
        }
        TransferState.update {
            it.copy(running = false, finished = true, cancelled = TransferState.cancelRequested, bytesPerSecond = 0)
        }
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    // ---- phone → computer -------------------------------------------------------------------

    private class Item(val uri: Uri, val remote: String, val size: Long)

    private fun send(client: TransferClient, job: TransferJob.Send) {
        val items = ArrayList<Item>()
        val dirs = ArrayList<String>()
        dirs.add(job.remoteDir)
        if (job.isTree) {
            val tree = job.sources.single()
            val rootId = DocumentsContract.getTreeDocumentId(tree)
            val rootName = displayName(DocumentsContract.buildDocumentUriUsingTree(tree, rootId)) ?: "Folder"
            walkTree(tree, rootId, join(job.remoteDir, rootName), items, dirs)
        } else {
            for (uri in job.sources) {
                val (name, size) = nameAndSize(uri)
                items.add(Item(uri, join(job.remoteDir, name), size))
            }
        }
        for (d in dirs) client.mkdirs(d)
        runPool(items.size, items.sumOf { it.size }) { i, progress ->
            val item = items[i]
            withRetries(progress) { count ->
                contentResolver.openInputStream(item.uri)?.use { input ->
                    val outcome = client.upload(item.remote, input, count)
                    if (!outcome.kept) {
                        note("${item.remote.substringAfterLast('/')}: the computer already had a newer version" +
                            if (outcome.conflictPath.isNotEmpty()) " — yours is saved as ${outcome.conflictPath}" else "")
                    }
                } ?: throw IOException("cannot open ${item.uri}")
            }
        }
    }

    private fun walkTree(tree: Uri, docId: String, remote: String, items: MutableList<Item>, dirs: MutableList<String>) {
        dirs.add(remote)
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, docId)
        val cols = arrayOf(
            DocumentsContract.Document.COLUMN_DOCUMENT_ID, DocumentsContract.Document.COLUMN_DISPLAY_NAME,
            DocumentsContract.Document.COLUMN_MIME_TYPE, DocumentsContract.Document.COLUMN_SIZE,
        )
        data class Child(val id: String, val name: String, val dir: Boolean, val size: Long)
        val found = ArrayList<Child>()
        contentResolver.query(children, cols, null, null, null)?.use { c ->
            while (c.moveToNext()) {
                found.add(Child(c.getString(0), c.getString(1) ?: continue,
                    c.getString(2) == DocumentsContract.Document.MIME_TYPE_DIR, if (c.isNull(3)) 0 else c.getLong(3)))
            }
        }
        for (ch in found) {
            if (TransferState.cancelRequested) return
            if (ch.dir) walkTree(tree, ch.id, join(remote, ch.name), items, dirs)
            else items.add(Item(DocumentsContract.buildDocumentUriUsingTree(tree, ch.id), join(remote, ch.name), ch.size))
        }
    }

    private fun nameAndSize(uri: Uri): Pair<String, Long> {
        contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE), null, null, null)?.use { c ->
            if (c.moveToFirst()) return (c.getString(0) ?: "file") to (if (c.isNull(1)) 0L else c.getLong(1))
        }
        return (uri.lastPathSegment?.substringAfterLast('/') ?: "file") to 0L
    }

    private fun displayName(uri: Uri): String? =
        contentResolver.query(uri, arrayOf(DocumentsContract.Document.COLUMN_DISPLAY_NAME), null, null, null)?.use {
            if (it.moveToFirst()) it.getString(0) else null
        }

    // ---- computer → phone -------------------------------------------------------------------

    private class Fetch(val remote: String, val size: Long, val parent: Uri, val name: String)

    private fun get(client: TransferClient, job: TransferJob.Get) {
        val treeRoot = DocumentsContract.buildDocumentUriUsingTree(job.treeUri, DocumentsContract.getTreeDocumentId(job.treeUri))
        val fetches = ArrayList<Fetch>()
        for (path in job.remotePaths) plan(client, path, treeRoot, fetches)
        runPool(fetches.size, fetches.sumOf { it.size }) { i, progress ->
            val f = fetches[i]
            val mime = MimeTypeMap.getSingleton()
                .getMimeTypeFromExtension(f.name.substringAfterLast('.', "").lowercase()) ?: "application/octet-stream"
            withRetries(progress) { count ->
                val target = DocumentsContract.createDocument(contentResolver, f.parent, mime, f.name)
                    ?: throw IOException("cannot create ${f.name} in the chosen folder")
                try {
                    contentResolver.openOutputStream(target)?.use { out ->
                        val got = client.download(f.remote, f.size, out, count)
                        if (f.size > 0 && got != f.size) throw IOException("${f.name}: expected ${f.size} bytes, got $got")
                    } ?: throw IOException("cannot write ${f.name}")
                } catch (e: Exception) {
                    // A half-written file is worse than none (a retry starts from a clean one).
                    try { DocumentsContract.deleteDocument(contentResolver, target) } catch (_: Exception) {}
                    throw e
                }
            }
        }
    }

    /** Lists [path] recursively, creating the matching folders on the phone as it goes. */
    private fun plan(client: TransferClient, path: String, parent: Uri, out: MutableList<Fetch>) {
        val name = path.trimEnd('/').substringAfterLast('/')
        val parentDir = path.trimEnd('/').substringBeforeLast('/', "").ifEmpty { "/" }
        val entry = client.list(parentDir).firstOrNull { it.name == name }
            ?: throw IOException("$path is gone from the computer")
        if (!entry.isDir) {
            out.add(Fetch(path, entry.sizeBytes, parent, name))
            return
        }
        val dir = childDirectory(parent, name)
        for (child in client.list(path)) {
            if (TransferState.cancelRequested) return
            plan(client, join(path, child.name), dir, out)
        }
    }

    private fun childDirectory(parent: Uri, name: String): Uri {
        val docId = DocumentsContract.getDocumentId(parent)
        val tree = parent
        contentResolver.query(
            DocumentsContract.buildChildDocumentsUriUsingTree(tree, docId),
            arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID, DocumentsContract.Document.COLUMN_DISPLAY_NAME,
                DocumentsContract.Document.COLUMN_MIME_TYPE), null, null, null,
        )?.use { c ->
            while (c.moveToNext()) {
                if (c.getString(1) == name && c.getString(2) == DocumentsContract.Document.MIME_TYPE_DIR) {
                    return DocumentsContract.buildDocumentUriUsingTree(tree, c.getString(0))
                }
            }
        }
        return DocumentsContract.createDocument(contentResolver, parent, DocumentsContract.Document.MIME_TYPE_DIR, name)
            ?: throw IOException("cannot create folder $name")
    }

    // ---- shared -----------------------------------------------------------------------------

    /**
     * Runs one file's transfer, retrying when the network hiccups (UNAVAILABLE / DEADLINE_EXCEEDED are what a
     * sleeping or flapping Wi-Fi radio looks like). Bytes counted by a failed attempt are taken back so the
     * progress bar never overshoots.
     */
    private fun withRetries(progress: (Long) -> Unit, attempt: ((Long) -> Unit) -> Unit) {
        var tries = 0
        while (true) {
            var counted = 0L
            try {
                attempt { n -> counted += n; progress(n) }
                return
            } catch (e: Exception) {
                val code = (e as? io.grpc.StatusRuntimeException)?.status?.code
                val transient = code == io.grpc.Status.Code.UNAVAILABLE || code == io.grpc.Status.Code.DEADLINE_EXCEEDED
                if (!transient || ++tries >= ATTEMPTS || TransferState.cancelRequested) throw e
                progress(-counted)
                Thread.sleep(1500L * tries)
            }
        }
    }

    /** Runs [count] file jobs, [PARALLEL] at a time, keeping the progress numbers current. */
    private fun runPool(count: Int, totalBytes: Long, task: (Int, (Long) -> Unit) -> Unit) {
        TransferState.update { it.copy(totalFiles = count, totalBytes = totalBytes) }
        val doneBytes = AtomicLong()
        val doneFiles = AtomicInteger()
        val started = System.nanoTime()
        var lastPublish = 0L
        val publish = {
            val now = System.nanoTime()
            val secs = (now - started) / 1e9
            val bytes = doneBytes.get()
            TransferState.update {
                it.copy(doneBytes = bytes, doneFiles = doneFiles.get(),
                    bytesPerSecond = if (secs > 0.5) (bytes / secs).toLong() else 0)
            }
            getSystemService(NotificationManager::class.java).notify(
                NOTIF_ID, notification("${doneFiles.get()} of $count files", bytes, totalBytes))
        }
        val pool: ExecutorService = Executors.newFixedThreadPool(PARALLEL)
        for (i in 0 until count) {
            pool.execute {
                if (TransferState.cancelRequested) return@execute
                try {
                    task(i) { n ->
                        val total = doneBytes.addAndGet(n)
                        val now = System.nanoTime()
                        if (now - lastPublish > 250_000_000L && total >= 0) { lastPublish = now; publish() }
                        if (TransferState.cancelRequested) throw IOException("cancelled")
                    }
                    doneFiles.incrementAndGet()
                } catch (e: Exception) {
                    if (!TransferState.cancelRequested) {
                        Log.w(TAG, "file $i failed", e)
                        TransferState.update { it.copy(failures = it.failures + (e.message ?: e.javaClass.simpleName)) }
                    }
                }
            }
        }
        pool.shutdown()
        pool.awaitTermination(24, TimeUnit.HOURS)
        publish()
    }

    private fun note(text: String) = TransferState.update { it.copy(notes = it.notes + text) }

    private fun join(dir: String, name: String) = if (dir.endsWith("/")) "$dir$name" else "$dir/$name"

    companion object {
        private const val TAG = "NexusTransfer"
        private const val CHANNEL = "transfers"
        private const val NOTIF_ID = 42
        private const val PARALLEL = 3
        private const val ATTEMPTS = 4
        const val ACTION_CANCEL = "com.vectorzero.nexus.CANCEL_TRANSFER"

        fun start(context: Context, job: TransferJob) {
            TransferState.pending = job
            context.startForegroundService(Intent(context, TransferService::class.java))
        }

        fun cancel(context: Context) {
            context.startService(Intent(context, TransferService::class.java).setAction(ACTION_CANCEL))
        }
    }
}
