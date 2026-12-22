package com.vectorzero.nexus.host

import java.io.FileNotFoundException

/** One child of a document tree, as the provider reports it. */
data class DocEntry(
    /** The provider's id for this document. Opaque; only passed back to the provider. */
    val id: String,
    val name: String,
    val isDir: Boolean,
    val size: Long,
    val modifiedMs: Long,
)

/**
 * The few operations the host needs from a document tree granted through the
 * Storage Access Framework. Id-based, like the framework itself; [SafIoBridge]
 * turns the Rust side's paths into ids.
 *
 * Implementations throw the usual exceptions and [SafIoBridge] maps them:
 * [FileNotFoundException] means not found, [SecurityException] means the
 * grant was lost or denied, [UnsupportedOperationException] means the provider
 * does not offer the operation (move and rename are optional), and any other
 * [java.io.IOException] is a plain I/O error.
 */
interface DocTree {
    val rootId: String

    fun children(dirId: String): List<DocEntry>

    fun createDir(parentId: String, name: String): DocEntry

    fun createFile(parentId: String, name: String): DocEntry

    /** Deletes a file, or an empty directory. */
    fun delete(id: String)

    /** Renames within the same directory. */
    fun rename(id: String, newName: String): DocEntry

    /** Moves to another directory, keeping the name. */
    fun move(id: String, fromParentId: String, toParentId: String): DocEntry

    /**
     * Opens a descriptor and detaches it, so the caller owns it and must close
     * it (the Rust side wraps it in a `File`). [mode] is a `ParcelFileDescriptor`
     * mode string: "r", or "wt" to write and truncate.
     */
    fun openFd(id: String, mode: String): Int
}
