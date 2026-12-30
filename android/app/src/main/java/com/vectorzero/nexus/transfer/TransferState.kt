package com.vectorzero.nexus.transfer

import android.net.Uri
import android.os.Handler
import android.os.Looper

/** What to move. Built by [TransferActivity], carried out by [TransferService]. */
sealed class TransferJob {
    abstract val hostId: String

    /** Phone to computer: [sources] are files or folders picked on the phone, put under [remoteDir]. */
    data class Send(
        override val hostId: String,
        val remoteDir: String,
        val sources: List<Uri>,
        /** True when [sources] is one folder tree from the folder picker. */
        val isTree: Boolean,
    ) : TransferJob()

    /** Computer to phone: [remotePaths] (files or folders) are saved into the phone folder [treeUri]. */
    data class Get(
        override val hostId: String,
        val remotePaths: List<String>,
        val treeUri: Uri,
    ) : TransferJob()
}

/** Progress of the running transfer, readable from any thread; listeners are called on the main thread. */
object TransferState {
    data class Snapshot(
        val running: Boolean = false,
        val title: String = "",
        val doneBytes: Long = 0,
        val totalBytes: Long = 0,
        val doneFiles: Int = 0,
        val totalFiles: Int = 0,
        val bytesPerSecond: Long = 0,
        val failures: List<String> = emptyList(),
        val notes: List<String> = emptyList(),
        val finished: Boolean = false,
        val cancelled: Boolean = false,
    )

    @Volatile var current = Snapshot()
        private set
    @Volatile var pending: TransferJob? = null
    @Volatile var cancelRequested = false

    private val main = Handler(Looper.getMainLooper())
    private val listeners = java.util.concurrent.CopyOnWriteArrayList<(Snapshot) -> Unit>()

    fun listen(l: (Snapshot) -> Unit) {
        listeners.add(l)
        l(current)
    }

    fun unlisten(l: (Snapshot) -> Unit) {
        listeners.remove(l)
    }

    fun update(f: (Snapshot) -> Snapshot) {
        synchronized(this) { current = f(current) }
        val snap = current
        main.post { listeners.forEach { it(snap) } }
    }
}
