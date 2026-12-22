package com.vectorzero.nexus.host

import android.database.Cursor
import android.database.MatrixCursor
import android.os.CancellationSignal
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract.Document
import android.provider.DocumentsContract.Root
import android.provider.DocumentsProvider
import java.io.File
import java.io.FileNotFoundException

/**
 * A real [DocumentsProvider] over a plain directory, so the instrumented test
 * goes through the actual framework (ContentResolver, DocumentsContract, binder,
 * descriptor passing) without needing a user to pick a tree.
 *
 * Debug builds only (see src/debug/AndroidManifest.xml).
 *
 * Document id = "r" for the root, "r/a/b" for a path below it.
 */
class FileBackedProvider : DocumentsProvider() {
    companion object {
        const val AUTHORITY = "com.vectorzero.nexus.testsaf"
        const val ROOT_ID = "r"
        private val DOC_COLUMNS = arrayOf(
            Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME, Document.COLUMN_MIME_TYPE,
            Document.COLUMN_SIZE, Document.COLUMN_LAST_MODIFIED, Document.COLUMN_FLAGS,
        )
        fun baseDir(context: android.content.Context) = File(context.cacheDir, "saf-test-root")
    }

    private val base get() = baseDir(context!!).also { it.mkdirs() }

    private fun file(id: String): File {
        if (id != ROOT_ID && !id.startsWith("$ROOT_ID/")) throw FileNotFoundException(id)
        val f = File(base, id.removePrefix(ROOT_ID).trimStart('/'))
        if (!f.canonicalPath.startsWith(base.canonicalPath)) throw SecurityException(id)
        return f
    }

    private fun idOf(f: File): String {
        val rel = f.canonicalFile.relativeTo(base.canonicalFile).path
        return if (rel.isEmpty()) ROOT_ID else "$ROOT_ID/$rel"
    }

    private fun row(c: MatrixCursor, f: File) {
        if (!f.exists()) throw FileNotFoundException(f.path)
        var flags = Document.FLAG_SUPPORTS_DELETE or Document.FLAG_SUPPORTS_RENAME or Document.FLAG_SUPPORTS_MOVE
        flags = flags or if (f.isDirectory) Document.FLAG_DIR_SUPPORTS_CREATE else Document.FLAG_SUPPORTS_WRITE
        c.newRow().apply {
            add(Document.COLUMN_DOCUMENT_ID, idOf(f))
            add(Document.COLUMN_DISPLAY_NAME, if (f == base) "root" else f.name)
            add(Document.COLUMN_MIME_TYPE, if (f.isDirectory) Document.MIME_TYPE_DIR else "application/octet-stream")
            add(Document.COLUMN_SIZE, if (f.isDirectory) 0L else f.length())
            add(Document.COLUMN_LAST_MODIFIED, f.lastModified())
            add(Document.COLUMN_FLAGS, flags)
        }
    }

    override fun onCreate() = true

    override fun queryRoots(projection: Array<out String>?): Cursor {
        val c = MatrixCursor(arrayOf(
            Root.COLUMN_ROOT_ID, Root.COLUMN_DOCUMENT_ID, Root.COLUMN_TITLE, Root.COLUMN_FLAGS))
        c.newRow().add(Root.COLUMN_ROOT_ID, ROOT_ID).add(Root.COLUMN_DOCUMENT_ID, ROOT_ID)
            .add(Root.COLUMN_TITLE, "test").add(Root.COLUMN_FLAGS, Root.FLAG_SUPPORTS_CREATE)
        return c
    }

    override fun queryDocument(documentId: String, projection: Array<out String>?): Cursor =
        MatrixCursor(DOC_COLUMNS).also { row(it, file(documentId)) }

    override fun queryChildDocuments(parentDocumentId: String, projection: Array<out String>?, sortOrder: String?): Cursor {
        val dir = file(parentDocumentId)
        if (!dir.isDirectory) throw FileNotFoundException(parentDocumentId)
        return MatrixCursor(DOC_COLUMNS).also { c -> dir.listFiles()?.sortedBy { it.name }?.forEach { row(c, it) } }
    }

    override fun openDocument(documentId: String, mode: String, signal: CancellationSignal?): ParcelFileDescriptor =
        ParcelFileDescriptor.open(file(documentId), ParcelFileDescriptor.parseMode(mode))

    override fun createDocument(parentDocumentId: String, mimeType: String, displayName: String): String {
        val f = File(file(parentDocumentId), displayName)
        if (mimeType == Document.MIME_TYPE_DIR) f.mkdir() else f.createNewFile()
        return idOf(f)
    }

    override fun deleteDocument(documentId: String) {
        if (!file(documentId).delete()) throw java.io.IOException("cannot delete $documentId")
    }

    override fun renameDocument(documentId: String, displayName: String): String {
        val f = file(documentId)
        val to = File(f.parentFile, displayName)
        if (!f.renameTo(to)) throw java.io.IOException("cannot rename")
        return idOf(to)
    }

    override fun moveDocument(sourceDocumentId: String, sourceParentDocumentId: String, targetParentDocumentId: String): String {
        val f = file(sourceDocumentId)
        val to = File(file(targetParentDocumentId), f.name)
        if (!f.renameTo(to)) throw java.io.IOException("cannot move")
        return idOf(to)
    }

    override fun isChildDocument(parentDocumentId: String, documentId: String) =
        documentId == parentDocumentId || documentId.startsWith("$parentDocumentId/")
}
