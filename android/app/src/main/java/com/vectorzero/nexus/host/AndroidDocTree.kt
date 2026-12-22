package com.vectorzero.nexus.host

import android.content.ContentResolver
import android.content.Context
import android.net.Uri
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import java.io.FileNotFoundException
import java.io.IOException

/**
 * [DocTree] over a tree Uri the user granted with `ACTION_OPEN_DOCUMENT_TREE`.
 * The grant must have been persisted with `takePersistableUriPermission`, or
 * it is gone after a restart.
 */
class AndroidDocTree(
    private val resolver: ContentResolver,
    private val treeUri: Uri,
) : DocTree {

    constructor(context: Context, treeUri: Uri) : this(context.contentResolver, treeUri)

    override val rootId: String = DocumentsContract.getTreeDocumentId(treeUri)

    private fun docUri(id: String): Uri = DocumentsContract.buildDocumentUriUsingTree(treeUri, id)

    override fun children(dirId: String): List<DocEntry> {
        val uri = DocumentsContract.buildChildDocumentsUriUsingTree(treeUri, dirId)
        val cursor = resolver.query(uri, COLUMNS, null, null, null)
            ?: throw FileNotFoundException("provider returned no listing")
        cursor.use { c ->
            val out = ArrayList<DocEntry>(c.count)
            while (c.moveToNext()) out += entry(c.getString(0), c.getString(1), c.getString(2), c.getLong(3), c.getLong(4))
            return out
        }
    }

    override fun createDir(parentId: String, name: String): DocEntry =
        create(parentId, Document.MIME_TYPE_DIR, name)

    override fun createFile(parentId: String, name: String): DocEntry =
        create(parentId, "application/octet-stream", name)

    private fun create(parentId: String, mime: String, name: String): DocEntry {
        val uri = DocumentsContract.createDocument(resolver, docUri(parentId), mime, name)
            ?: throw IOException("provider refused to create $name")
        return describe(DocumentsContract.getDocumentId(uri))
    }

    override fun delete(id: String) {
        if (!DocumentsContract.deleteDocument(resolver, docUri(id))) {
            throw IOException("provider refused to delete")
        }
    }

    override fun rename(id: String, newName: String): DocEntry {
        val uri = DocumentsContract.renameDocument(resolver, docUri(id), newName)
            ?: throw UnsupportedOperationException("provider cannot rename")
        return describe(DocumentsContract.getDocumentId(uri))
    }

    override fun move(id: String, fromParentId: String, toParentId: String): DocEntry {
        val uri = DocumentsContract.moveDocument(resolver, docUri(id), docUri(fromParentId), docUri(toParentId))
            ?: throw UnsupportedOperationException("provider cannot move")
        return describe(DocumentsContract.getDocumentId(uri))
    }

    override fun openFd(id: String, mode: String): Int {
        val pfd = resolver.openFileDescriptor(docUri(id), mode)
            ?: throw FileNotFoundException("provider returned no descriptor")
        // The caller (Rust) owns and closes the descriptor from here on.
        return pfd.detachFd()
    }

    private fun describe(id: String): DocEntry {
        resolver.query(docUri(id), COLUMNS, null, null, null)?.use { c ->
            if (c.moveToFirst()) return entry(c.getString(0), c.getString(1), c.getString(2), c.getLong(3), c.getLong(4))
        }
        throw FileNotFoundException(id)
    }

    private fun entry(id: String, name: String?, mime: String?, size: Long, modified: Long) =
        DocEntry(id, name ?: id, mime == Document.MIME_TYPE_DIR, size, modified)

    private companion object {
        val COLUMNS = arrayOf(
            Document.COLUMN_DOCUMENT_ID,
            Document.COLUMN_DISPLAY_NAME,
            Document.COLUMN_MIME_TYPE,
            Document.COLUMN_SIZE,
            Document.COLUMN_LAST_MODIFIED,
        )
    }
}
