package com.vectorzero.nexus.host

import android.content.Context
import android.net.Uri

/** What the host service is doing, for the screen to show. Set by [HostService]. */
object HostState {
    sealed interface Status {
        data object Stopped : Status
        data object Starting : Status
        data class Running(val deviceId: String, val port: Int) : Status
        data class Failed(val message: String) : Status
    }

    @Volatile var status: Status = Status.Stopped
        set(value) {
            field = value
            listener?.invoke(value)
        }

    /** Called on whatever thread changed the status; the screen hops to the main thread. */
    @Volatile var listener: ((Status) -> Unit)? = null
}

/** The shared folder, remembered across restarts. */
object HostPrefs {
    const val PORT = 50051
    private const val FILE = "host"
    private const val TREE = "tree"

    fun tree(context: Context): Uri? =
        context.getSharedPreferences(FILE, Context.MODE_PRIVATE).getString(TREE, null)?.let(Uri::parse)

    fun setTree(context: Context, uri: Uri) {
        context.getSharedPreferences(FILE, Context.MODE_PRIVATE).edit().putString(TREE, uri.toString()).apply()
    }
}
