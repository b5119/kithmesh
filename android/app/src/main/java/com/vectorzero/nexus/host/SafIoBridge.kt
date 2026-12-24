package com.vectorzero.nexus.host

import java.io.FileNotFoundException
import java.io.IOException

/**
 * The Kotlin half of the Rust `JniSafIo` (ADR 0018). Rust calls these methods
 * through JNI with slash-separated paths relative to the granted tree; the
 * empty string is the tree itself.
 *
 * Every method returns a `String[]` whose first element is a status, so no
 * exception ever crosses the boundary. The contract (kept in step with
 * `crates/android-browser/src/jni_io.rs`):
 *
 * | Method | Payload after "ok" |
 * |---|---|
 * | list | 4 strings per entry: name, "d" or "f", size, modified unix seconds |
 * | stat | nothing if absent, else the same 4 strings |
 * | openRead / openWrite | the detached file descriptor number |
 * | mkdir, delete, rename | nothing |
 *
 * Status is "ok", "notfound", "denied", "unsupported", or anything else, which
 * is an I/O error whose message is the next element.
 *
 * The method names and signatures are looked up by name from Rust, so renaming
 * them breaks the native side without a compile error. [SafIoBridgeTest]
 * pins them.
 */
class SafIoBridge(private val tree: DocTree) {

    /** path to (document id, when it was resolved); see [openRead]. */
    private val readCache = java.util.concurrent.ConcurrentHashMap<String, Pair<String, Long>>()

    fun list(path: String): Array<String> = reply {
        val dir = resolve(path) ?: throw FileNotFoundException(path)
        if (!dir.isDir) throw IOException("not a directory: $path")
        val out = arrayListOf(OK)
        for (c in tree.children(dir.id)) out += fields(c)
        out
    }

    fun stat(path: String): Array<String> = reply {
        val e = resolve(path)
        if (e == null) listOf(OK) else listOf(OK) + fields(e)
    }

    fun openRead(path: String): Array<String> = reply {
        // A large file is read as many small ranges, each one an open. Walking
        // the path lists every directory on it through the content resolver,
        // which dominated transfer time, so a resolved file is remembered for a
        // moment. If the remembered id has gone stale, resolve again.
        val now = System.nanoTime()
        val hit = readCache[path]?.takeIf { now - it.second < READ_CACHE_NANOS }?.first
        if (hit != null) {
            try {
                return@reply listOf(OK, tree.openFd(hit, "r").toString())
            } catch (_: Exception) {
                readCache.remove(path)
            }
        }
        val e = resolve(path) ?: throw FileNotFoundException(path)
        if (e.isDir) throw IOException("is a directory: $path")
        val fd = tree.openFd(e.id, "r")
        readCache[path] = e.id to now
        listOf(OK, fd.toString())
    }

    /** Creates the file if missing and truncates it if present. */
    fun openWrite(path: String): Array<String> = reply {
        readCache.clear()
        val (parentPath, name) = split(path)
        val existing = resolve(path)
        val id = when {
            existing == null -> {
                val parent = parentDir(parentPath)
                tree.createFile(parent.id, name).id
            }
            existing.isDir -> throw IOException("is a directory: $path")
            else -> existing.id
        }
        listOf(OK, tree.openFd(id, "wt").toString())
    }

    /** Fails if something is already there, like `mkdir(2)`. */
    fun mkdir(path: String): Array<String> = reply {
        readCache.clear()
        val (parentPath, name) = split(path)
        val parent = parentDir(parentPath)
        if (find(parent.id, name) != null) throw IOException("already exists: $path")
        tree.createDir(parent.id, name)
        listOf(OK)
    }

    /** Deletes a file or an empty directory. */
    fun delete(path: String): Array<String> = reply {
        readCache.clear()
        val e = resolve(path) ?: throw FileNotFoundException(path)
        if (path.isEmpty()) throw IOException("cannot delete the granted root")
        if (e.isDir && tree.children(e.id).isNotEmpty()) throw IOException("directory not empty: $path")
        tree.delete(e.id)
        listOf(OK)
    }

    /**
     * Moves and/or renames. An existing file at [newPath] is replaced, as with
     * `rename(2)`; an existing directory there is an error. The framework has
     * no atomic replace, so a failure part-way can leave the target deleted.
     */
    fun rename(oldPath: String, newPath: String): Array<String> = reply {
        readCache.clear()
        val src = resolve(oldPath) ?: throw FileNotFoundException(oldPath)
        if (oldPath.isEmpty()) throw IOException("cannot rename the granted root")
        val (oldParentPath, _) = split(oldPath)
        val (newParentPath, newName) = split(newPath)
        val oldParent = parentDir(oldParentPath)
        val newParent = parentDir(newParentPath)

        val clash = find(newParent.id, newName)
        if (clash != null && clash.id != src.id) {
            if (clash.isDir) throw IOException("target is a directory: $newPath")
            tree.delete(clash.id)
        }
        var moved = src
        if (oldParent.id != newParent.id) moved = tree.move(moved.id, oldParent.id, newParent.id)
        if (moved.name != newName) tree.rename(moved.id, newName)
        listOf(OK)
    }

    // ── path walking ────────────────────────────────────────────────────

    private fun rootEntry() = DocEntry(tree.rootId, "", true, 0, 0)

    private fun parts(path: String) = path.split('/').filter { it.isNotEmpty() }

    /** `(parent path, name)`; the root has no name, so it is refused. */
    private fun split(path: String): Pair<String, String> {
        val p = parts(path)
        if (p.isEmpty()) throw IOException("path has no file name")
        return p.dropLast(1).joinToString("/") to p.last()
    }

    private fun find(dirId: String, name: String): DocEntry? =
        tree.children(dirId).firstOrNull { it.name == name }

    /** The entry at [path], or null if any step is missing or not a directory. */
    private fun resolve(path: String): DocEntry? {
        var cur = rootEntry()
        for (name in parts(path)) {
            if (!cur.isDir) return null
            cur = find(cur.id, name) ?: return null
        }
        return cur
    }

    private fun parentDir(path: String): DocEntry {
        val e = resolve(path) ?: throw FileNotFoundException(path)
        if (!e.isDir) throw IOException("not a directory: $path")
        return e
    }

    private fun fields(e: DocEntry) =
        listOf(e.name, if (e.isDir) "d" else "f", e.size.toString(), (e.modifiedMs / 1000).toString())

    // ── status mapping ──────────────────────────────────────────────────

    private inline fun reply(block: () -> List<String>): Array<String> =
        try {
            block().toTypedArray()
        } catch (e: FileNotFoundException) {
            arrayOf(NOT_FOUND)
        } catch (e: SecurityException) {
            arrayOf(DENIED)
        } catch (e: UnsupportedOperationException) {
            arrayOf(UNSUPPORTED)
        } catch (e: Exception) {
            arrayOf(IO, e.message ?: e.javaClass.simpleName)
        }

    companion object {
        const val OK = "ok"
        const val NOT_FOUND = "notfound"
        const val DENIED = "denied"
        const val UNSUPPORTED = "unsupported"
        const val IO = "io"
        private const val READ_CACHE_NANOS = 2_000_000_000L
    }
}
